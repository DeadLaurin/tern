//! Installing and removing skills from local paths, git repositories, and
//! (via a caller-supplied fetcher) HTTP sources.
//!
//! The Go implementation owns an `http.Client`. Because `tern-context` stays
//! network-agnostic, remote downloads go through the [`SkillFetcher`] trait:
//! callers pass any HTTP client, tests pass a closure.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use regex::Regex;
use tern_safepath::{clean_path, resolve_workspace_path};

use crate::error::ContextError;
use crate::frontmatter::split_front_matter;
use crate::skills::SkillMeta;

/// Name of the markdown file that defines a skill folder.
const SKILL_FILE_NAME: &str = "SKILL.md";

/// Maximum number of bytes accepted from a remote skill source.
const MAX_REMOTE_SKILL_BYTES: usize = 2 << 20;

/// Downloader used for remote skill sources.
pub trait SkillFetcher {
    /// Fetches `url` and returns its body.
    fn fetch(&self, url: &str) -> Result<Vec<u8>, ContextError>;
}

impl<F> SkillFetcher for F
where
    F: Fn(&str) -> Result<Vec<u8>, ContextError>,
{
    fn fetch(&self, url: &str) -> Result<Vec<u8>, ContextError> {
        self(url)
    }
}

/// A GitHub repository source resolved from a URL or `owner/repo[/subdir]`
/// shorthand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubSource {
    /// HTTPS clone URL of the repository.
    pub repo_url: String,
    /// Explicit branch/tag, empty when the default branch should be used.
    pub branch: String,
    /// Subdirectory inside the repository, empty for the whole repository.
    pub subdir: String,
}

/// Installs one or more skills from a local file or directory, a GitHub
/// repository or blob URL, an `owner/repo[/subdir]` shorthand, or a plain
/// HTTP(S) URL pointing at a markdown file.
///
/// Remote sources require a fetcher; use [`install_skills_with_fetcher`] for
/// those. Git sources are cloned with the `git` CLI.
///
/// Returned metadata carries [`Scope::Global`](crate::agents::Scope::Global) as
/// a placeholder: the install target is not scanned for scope, and the next
/// [`list_skills`](crate::skills::list_skills) call reports the real one.
pub fn install_skills(
    target_root: impl AsRef<Path>,
    source: &str,
    name_override: Option<&str>,
) -> Result<Vec<SkillMeta>, ContextError> {
    run_install(target_root.as_ref(), source, name_override, None)
}

/// Like [`install_skills`], but resolves HTTP(S) sources through `fetcher`.
pub fn install_skills_with_fetcher(
    target_root: impl AsRef<Path>,
    source: &str,
    name_override: Option<&str>,
    fetcher: &dyn SkillFetcher,
) -> Result<Vec<SkillMeta>, ContextError> {
    run_install(target_root.as_ref(), source, name_override, Some(fetcher))
}

fn run_install(
    target_root: &Path,
    source: &str,
    name_override: Option<&str>,
    fetcher: Option<&dyn SkillFetcher>,
) -> Result<Vec<SkillMeta>, ContextError> {
    let source = source.trim();
    if source.is_empty() {
        return Err(ContextError::Invalid("skill source is required".into()));
    }
    if target_root.as_os_str().is_empty() {
        return Err(ContextError::Invalid(
            "skill target directory is required".into(),
        ));
    }
    fs::create_dir_all(target_root).map_err(|err| ContextError::io("create skills dir", err))?;

    let is_remote = source.starts_with("http://")
        || source.starts_with("https://")
        || source.starts_with("git@");

    // 1. Local file or directory.
    if !is_remote && let Ok(info) = fs::metadata(source) {
        let source = PathBuf::from(source);
        if info.is_dir() {
            return install_from_dir(target_root, &source, name_override);
        }
        return install_from_single_file(target_root, &source, name_override);
    }

    // 2. GitHub blob URL -> raw markdown download.
    let mut name_override = name_override.map(str::to_string);
    if let Some((raw_url, inferred_name)) = github_blob_to_raw(source) {
        if name_override.is_none() {
            name_override = Some(inferred_name);
        }
        return install_remote(target_root, &raw_url, name_override.as_deref(), fetcher);
    }

    // 3. GitHub repo / tree URL or owner/repo shorthand -> shallow clone.
    if let Some(repo) = parse_github_repo_source(source) {
        return install_from_git(
            target_root,
            &repo.repo_url,
            &repo.branch,
            &repo.subdir,
            name_override.as_deref(),
        );
    }

    // 4. Direct HTTP(S) URL to a SKILL.md / markdown file.
    if source.starts_with("http://") || source.starts_with("https://") {
        if source.to_ascii_lowercase().ends_with(".git") {
            return install_from_git(target_root, source, "", "", name_override.as_deref());
        }
        return install_remote(target_root, source, name_override.as_deref(), fetcher);
    }

    // 5. SSH git URL.
    if source.starts_with("git@") {
        return install_from_git(target_root, source, "", "", name_override.as_deref());
    }

    Err(ContextError::Invalid(format!(
        "unrecognized skill source {source:?} (expected a URL, GitHub owner/repo, or local path)"
    )))
}

fn install_remote(
    target_root: &Path,
    raw_url: &str,
    name_override: Option<&str>,
    fetcher: Option<&dyn SkillFetcher>,
) -> Result<Vec<SkillMeta>, ContextError> {
    let Some(fetcher) = fetcher else {
        return Err(ContextError::Invalid(format!(
            "remote skill source {raw_url:?} requires an HTTP fetcher"
        )));
    };
    let body = fetcher.fetch(raw_url)?;
    install_from_url_contents(target_root, raw_url, &body, name_override)
}

/// Writes an already-fetched markdown body as `<target_root>/<name>/SKILL.md`.
///
/// The skill name comes from `name_override`, then frontmatter, then the URL
/// path, and is always passed through [`sanitize_skill_name`].
pub fn install_from_url_contents(
    target_root: impl AsRef<Path>,
    raw_url: &str,
    body: &[u8],
    name_override: Option<&str>,
) -> Result<Vec<SkillMeta>, ContextError> {
    let target_root = target_root.as_ref();
    if body.len() > MAX_REMOTE_SKILL_BYTES {
        return Err(ContextError::Invalid(format!(
            "skill at {raw_url} exceeds {MAX_REMOTE_SKILL_BYTES} bytes"
        )));
    }
    if String::from_utf8_lossy(body).trim().is_empty() {
        return Err(ContextError::Invalid(format!(
            "skill at {raw_url} is empty"
        )));
    }

    let (front, _body) = split_front_matter(&String::from_utf8_lossy(body));
    let mut name = name_override.map(str::trim).unwrap_or_default().to_string();
    if name.is_empty() {
        name = front.name.as_deref().unwrap_or_default().trim().to_string();
    }
    if name.is_empty() {
        name = skill_name_from_url(raw_url);
    }
    let name = sanitize_skill_name(&name);
    if name.is_empty() {
        return Err(ContextError::Invalid(
            "could not determine skill name; pass --name <name>".into(),
        ));
    }

    let dest_dir = target_root.join(&name);
    fs::create_dir_all(&dest_dir).map_err(|err| ContextError::io("create skill dir", err))?;
    let dest_file = dest_dir.join(SKILL_FILE_NAME);
    fs::write(&dest_file, body).map_err(|err| ContextError::io("write skill", err))?;

    Ok(vec![SkillMeta {
        name,
        description: front.description.unwrap_or_default(),
        tags: front.tags,
        path: dest_file,
        scope: crate::agents::Scope::Global,
    }])
}

fn skill_name_from_url(raw_url: &str) -> String {
    let Some((_host, path)) = split_url(raw_url) else {
        return String::new();
    };
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let Some(last) = parts.last().copied() else {
        return String::new();
    };
    if last.eq_ignore_ascii_case(SKILL_FILE_NAME) && parts.len() >= 2 {
        return parts[parts.len() - 2].to_string();
    }
    file_stem(last)
}

/// Shallow-clones `repo_url` and installs the skills found under `subdir`.
///
/// The repository URL and branch are validated before `git` runs, and `--` is
/// always used to terminate options so a crafted source cannot inject flags.
/// `subdir` must be a relative path without `..` segments that also resolves
/// inside the clone, so symlinks cannot escape it.
pub fn install_from_git(
    target_root: impl AsRef<Path>,
    repo_url: &str,
    branch: &str,
    subdir: &str,
    name_override: Option<&str>,
) -> Result<Vec<SkillMeta>, ContextError> {
    let target_root = target_root.as_ref();
    let repo_url = repo_url.trim();
    if repo_url.is_empty() {
        return Err(ContextError::Invalid("repository URL is required".into()));
    }
    if repo_url.starts_with('-') {
        return Err(ContextError::Invalid(
            "refusing repository URL starting with '-'".into(),
        ));
    }
    if repo_url.contains(['\0', '\r', '\n']) {
        return Err(ContextError::Invalid(
            "repository URL contains control characters".into(),
        ));
    }
    if branch.trim().starts_with('-') {
        return Err(ContextError::Invalid(
            "refusing branch name starting with '-'".into(),
        ));
    }

    let temp = TempDirGuard::create()?;

    let mut args: Vec<String> = vec!["clone".into(), "--depth".into(), "1".into()];
    if !branch.is_empty() {
        args.push("--branch".into());
        args.push(branch.to_string());
    }
    args.push("--".into());
    args.push(repo_url.to_string());
    args.push(temp.path().display().to_string());

    let output = Command::new("git")
        .args(&args)
        .output()
        .map_err(|err| ContextError::io("run git clone", err))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ContextError::Invalid(format!(
            "git clone {repo_url}: {} ({stderr})",
            output.status
        )));
    }

    let mut src_dir = temp.path().to_path_buf();
    if !subdir.is_empty() {
        // Reject any explicit `..` traversal, then verify with symlink-aware
        // containment that the resolved path really stays inside the clone.
        if has_dotdot_segment(subdir) {
            return Err(ContextError::Invalid(format!(
                "refusing subdir with '..' traversal: {subdir:?}"
            )));
        }
        let resolved = resolve_workspace_path(temp.path(), subdir).map_err(|err| {
            ContextError::Invalid(format!(
                "path {subdir:?} is not inside the cloned repository: {err}"
            ))
        })?;
        let info = fs::metadata(&resolved).map_err(|_| {
            ContextError::Invalid(format!("path {subdir:?} not found in {repo_url}"))
        })?;
        if !info.is_file() && !info.is_dir() {
            return Err(ContextError::Invalid(format!(
                "path {subdir:?} is not a regular file or directory"
            )));
        }
        if !info.is_dir() {
            return install_from_single_file(target_root, &resolved, name_override);
        }
        src_dir = resolved;
    }

    install_from_dir(target_root, &src_dir, name_override)
}

/// Installs a single markdown file as `<target_root>/<name>/SKILL.md`.
pub fn install_from_single_file(
    target_root: impl AsRef<Path>,
    src_file: impl AsRef<Path>,
    name_override: Option<&str>,
) -> Result<Vec<SkillMeta>, ContextError> {
    let target_root = target_root.as_ref();
    let src_file = src_file.as_ref();

    let data = fs::read(src_file)
        .map_err(|err| ContextError::io(format!("read {}", src_file.display()), err))?;
    let (front, _body) = split_front_matter(&String::from_utf8_lossy(&data));

    let mut name = name_override.map(str::trim).unwrap_or_default().to_string();
    if name.is_empty() {
        name = front.name.as_deref().unwrap_or_default().trim().to_string();
    }
    if name.is_empty() {
        let base = src_file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if base.eq_ignore_ascii_case(SKILL_FILE_NAME) {
            name = src_file
                .parent()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
        } else {
            name = file_stem(&base);
        }
    }
    let name = sanitize_skill_name(&name);
    if name.is_empty() {
        return Err(ContextError::Invalid(
            "could not determine skill name; pass --name <name>".into(),
        ));
    }

    let dest_dir = target_root.join(&name);
    fs::create_dir_all(&dest_dir).map_err(|err| ContextError::io("create skill dir", err))?;
    let dest_file = dest_dir.join(SKILL_FILE_NAME);
    fs::write(&dest_file, &data).map_err(|err| ContextError::io("write skill", err))?;

    Ok(vec![SkillMeta {
        name,
        description: front.description.unwrap_or_default(),
        tags: front.tags,
        path: dest_file,
        scope: crate::agents::Scope::Global,
    }])
}

/// Installs every skill folder found under `src_dir`.
///
/// When `src_dir` is itself a skill folder (it contains `SKILL.md`) it is
/// installed directly. Otherwise the directory is scanned for `SKILL.md` files,
/// skipping `.git`, `node_modules`, and `vendor`.
pub fn install_from_dir(
    target_root: impl AsRef<Path>,
    src_dir: impl AsRef<Path>,
    name_override: Option<&str>,
) -> Result<Vec<SkillMeta>, ContextError> {
    let target_root = target_root.as_ref();
    let src_dir = src_dir.as_ref();

    if fs::metadata(src_dir.join(SKILL_FILE_NAME))
        .map(|meta| !meta.is_dir())
        .unwrap_or(false)
    {
        return install_skill_folder(target_root, src_dir, name_override);
    }

    let mut skill_dirs: Vec<PathBuf> = Vec::new();
    collect_skill_dirs(src_dir, &mut skill_dirs);
    if skill_dirs.is_empty() {
        return Err(ContextError::Invalid(format!(
            "no {SKILL_FILE_NAME} found in {}",
            src_dir.display()
        )));
    }

    skill_dirs.sort();
    skill_dirs.dedup();
    if name_override.is_some() && skill_dirs.len() > 1 {
        return Err(ContextError::Invalid(format!(
            "--name can only be used when installing a single skill (found {} skills)",
            skill_dirs.len()
        )));
    }

    let mut installed = Vec::new();
    for dir in &skill_dirs {
        let override_name = if skill_dirs.len() == 1 {
            name_override
        } else {
            None
        };
        let metas = install_skill_folder(target_root, dir, override_name)?;
        installed.extend(metas);
    }
    Ok(installed)
}

fn collect_skill_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            if matches!(
                entry.file_name().to_str(),
                Some(".git" | "node_modules" | "vendor")
            ) {
                continue;
            }
            collect_skill_dirs(&path, out);
        } else if entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case(SKILL_FILE_NAME)
            && let Some(parent) = path.parent()
        {
            out.push(parent.to_path_buf());
        }
    }
}

/// Copies one skill folder into `<target_root>/<name>`, replacing any existing
/// skill with the same name. `.git` directories and symlinks are not copied.
pub fn install_skill_folder(
    target_root: impl AsRef<Path>,
    skill_dir: impl AsRef<Path>,
    name_override: Option<&str>,
) -> Result<Vec<SkillMeta>, ContextError> {
    let target_root = target_root.as_ref();
    let skill_dir = skill_dir.as_ref();

    let skill_path = skill_dir.join(SKILL_FILE_NAME);
    let data = fs::read(&skill_path)
        .map_err(|err| ContextError::io(format!("read {}", skill_path.display()), err))?;
    let (front, _body) = split_front_matter(&String::from_utf8_lossy(&data));

    let mut name = name_override.map(str::trim).unwrap_or_default().to_string();
    if name.is_empty() {
        name = front.name.as_deref().unwrap_or_default().trim().to_string();
    }
    if name.is_empty() {
        name = skill_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    let name = sanitize_skill_name(&name);
    if name.is_empty() {
        return Err(ContextError::Invalid(
            "could not determine skill name".into(),
        ));
    }

    let dest_dir = target_root.join(&name);
    if let Ok(info) = fs::symlink_metadata(&dest_dir) {
        if info.is_dir() {
            fs::remove_dir_all(&dest_dir)
                .map_err(|err| ContextError::io(format!("replace existing skill {name:?}"), err))?;
        } else {
            fs::remove_file(&dest_dir)
                .map_err(|err| ContextError::io(format!("replace existing skill {name:?}"), err))?;
        }
    }
    copy_dir_excluding_git(skill_dir, &dest_dir)
        .map_err(|err| ContextError::io(format!("copy skill {name:?}"), err))?;

    Ok(vec![SkillMeta {
        name,
        description: front.description.unwrap_or_default(),
        tags: front.tags,
        path: dest_dir.join(SKILL_FILE_NAME),
        scope: crate::agents::Scope::Global,
    }])
}

fn copy_dir_excluding_git(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = dst.join(entry.file_name());

        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if entry.file_name() == OsStr::new(".git") {
                continue;
            }
            copy_dir_excluding_git(&entry.path(), &target)?;
            continue;
        }
        fs::copy(entry.path(), &target)?;
        let permissions = entry.metadata()?.permissions();
        let _ = fs::set_permissions(&target, permissions);
    }
    Ok(())
}

/// Deletes an installed skill from `target_root`, either a `<name>/` directory
/// or a `<name>.md` file.
pub fn remove_skill(target_root: impl AsRef<Path>, name: &str) -> Result<(), ContextError> {
    let target_root = target_root.as_ref();
    let name = sanitize_skill_name(name);
    if name.is_empty() {
        return Err(ContextError::Invalid("invalid skill name".into()));
    }

    let dir_path = target_root.join(&name);
    let file_path = target_root.join(format!("{name}.md"));
    let mut removed = false;

    if fs::symlink_metadata(&dir_path).is_ok() {
        fs::remove_dir_all(&dir_path)
            .map_err(|err| ContextError::io(format!("remove skill {name:?}"), err))?;
        removed = true;
    }
    if fs::symlink_metadata(&file_path).is_ok() {
        fs::remove_file(&file_path)
            .map_err(|err| ContextError::io(format!("remove skill {name:?}"), err))?;
        removed = true;
    }
    if !removed {
        return Err(ContextError::SkillNotFound(name));
    }
    Ok(())
}

/// Normalizes a skill name into a safe directory name.
///
/// Lowercased; only `a-z`, `0-9`, `-`, and `_` survive; spaces and dots become
/// dashes; leading and trailing dashes/underscores are trimmed. Any path
/// separator, `..` segment, or other punctuation is therefore dropped instead of
/// becoming a traversal.
pub fn sanitize_skill_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.trim().to_lowercase().chars() {
        match ch {
            'a'..='z' | '0'..='9' | '-' | '_' => out.push(ch),
            ' ' | '.' => out.push('-'),
            _ => {}
        }
    }
    let trimmed = out.trim_matches(['-', '_']).to_string();
    if trimmed == "." || trimmed == ".." {
        return String::new();
    }
    trimmed
}

/// Reports whether a slash- or backslash-separated path contains a `..`
/// segment.
pub fn has_dotdot_segment(path: &str) -> bool {
    path.replace('\\', "/")
        .split('/')
        .any(|segment| segment == "..")
}

/// Converts a `github.com/<owner>/<repo>/blob/<branch>/<path>` URL into a raw
/// download URL plus the inferred skill name.
pub fn github_blob_to_raw(raw: &str) -> Option<(String, String)> {
    let (host, path) = split_url(raw)?;
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    // /owner/repo/blob/<branch>/<path...>
    if parts.len() < 5 || parts[2] != "blob" {
        return None;
    }
    let (owner, repo, branch) = (parts[0], parts[1], parts[3]);
    let file_parts = &parts[4..];
    let raw_url = format!(
        "https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{}",
        file_parts.join("/")
    );
    let last = *file_parts.last()?;
    let inferred = if last.eq_ignore_ascii_case(SKILL_FILE_NAME) && file_parts.len() >= 2 {
        file_parts[file_parts.len() - 2].to_string()
    } else {
        file_stem(last)
    };
    Some((raw_url, inferred))
}

/// Resolves a GitHub repository or tree URL, or an `owner/repo[/subdir]`
/// shorthand, into a clone source.
pub fn parse_github_repo_source(raw: &str) -> Option<GitHubSource> {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        let (host, path) = split_url(raw)?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        if parts.len() < 2 {
            return None;
        }
        let owner = parts[0];
        let repo = parts[1].strip_suffix(".git").unwrap_or(parts[1]);
        let mut source = GitHubSource {
            repo_url: format!("https://github.com/{owner}/{repo}.git"),
            branch: String::new(),
            subdir: String::new(),
        };
        if parts.len() >= 4 && parts[2] == "tree" {
            source.branch = parts[3].to_string();
            if parts.len() > 4 {
                source.subdir = parts[4..].join("/");
            }
        } else if parts.len() > 2 {
            source.subdir = parts[2..].join("/");
        }
        return Some(source);
    }

    if !github_shorthand().is_match(raw) {
        return None;
    }
    let parts: Vec<&str> = raw.trim_matches('/').split('/').collect();
    let owner = parts[0];
    let repo = parts[1].strip_suffix(".git").unwrap_or(parts[1]);
    let subdir = if parts.len() > 2 {
        parts[2..].join("/")
    } else {
        String::new()
    };
    Some(GitHubSource {
        repo_url: format!("https://github.com/{owner}/{repo}.git"),
        branch: String::new(),
        subdir,
    })
}

fn github_shorthand() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/.*)?$").expect("valid shorthand regex")
    })
}

/// Splits an absolute URL into a lowercase host and its path (query and
/// fragment stripped).
fn split_url(raw: &str) -> Option<(String, String)> {
    let rest = raw.split_once("://")?.1;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, path),
        None => (rest, ""),
    };
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_string();
    Some((host.to_ascii_lowercase(), path))
}

fn file_stem(name: &str) -> String {
    Path::new(name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Temporary clone directory that removes itself, including on error paths.
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create() -> Result<Self, ContextError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let unique = format!(
                "tern-skill-{}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or_default()
            );
            let path = clean_path(&base.join(unique));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(ContextError::io("create temp dir", err)),
            }
        }
        Err(ContextError::Invalid(
            "could not create a temporary directory for the clone".into(),
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{run_git_test, write_test_file};
    use tempfile::TempDir;

    #[test]
    fn installs_from_url_contents_and_removes() {
        let target = TempDir::new().unwrap();
        let body =
            b"---\nname: web-review\ndescription: Pulls from web\n---\nAlways check edge cases.\n";

        let installed = install_from_url_contents(
            target.path(),
            "https://example.com/skills/web-review/SKILL.md",
            body,
            None,
        )
        .unwrap();
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].name, "web-review");
        assert_eq!(installed[0].description, "Pulls from web");
        assert!(target.path().join("web-review/SKILL.md").is_file());

        remove_skill(target.path(), "web-review").unwrap();
        assert!(!target.path().join("web-review").exists());
        let err = remove_skill(target.path(), "web-review").unwrap_err();
        assert!(matches!(err, ContextError::SkillNotFound(_)), "{err:?}");

        // The fetcher path resolves the URL and delegates to the same writer.
        let fetched = install_skills_with_fetcher(
            target.path(),
            "https://example.com/skills/web-review/SKILL.md",
            None,
            &|url: &str| {
                assert_eq!(url, "https://example.com/skills/web-review/SKILL.md");
                Ok(body.to_vec())
            },
        )
        .unwrap();
        assert_eq!(fetched[0].name, "web-review");

        // Without a fetcher, remote sources are rejected rather than fetched.
        let err =
            install_skills(target.path(), "https://example.com/x/SKILL.md", None).unwrap_err();
        assert!(matches!(err, ContextError::Invalid(_)), "{err:?}");
    }

    #[test]
    fn installs_multiple_skills_from_a_local_directory() {
        let target = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        for name in ["alpha", "beta"] {
            write_test_file(
                &repo.path().join("skills").join(name).join("SKILL.md"),
                &format!("---\nname: {name}\ndescription: {name} skill\n---\nbody\n"),
            );
        }

        let installed = install_skills(target.path(), repo.path().to_str().unwrap(), None).unwrap();
        assert_eq!(installed.len(), 2, "{installed:#?}");
        let mut names: Vec<&str> = installed.iter().map(|meta| meta.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["alpha", "beta"]);

        // A single skill folder can be renamed; multiple skills cannot.
        let single = install_skills(
            target.path(),
            repo.path().join("skills/alpha").to_str().unwrap(),
            Some("renamed"),
        )
        .unwrap();
        assert_eq!(single[0].name, "renamed");

        let err =
            install_skills(target.path(), repo.path().to_str().unwrap(), Some("nope")).unwrap_err();
        assert!(matches!(err, ContextError::Invalid(_)), "{err:?}");

        let empty = TempDir::new().unwrap();
        assert!(install_skills(target.path(), empty.path().to_str().unwrap(), None).is_err());
    }

    #[test]
    fn installs_single_markdown_file() {
        let target = TempDir::new().unwrap();
        let src = TempDir::new().unwrap();
        let file = src.path().join("My Skill.md");
        write_test_file(&file, "---\ndescription: From a file\n---\nfile body\n");

        let installed = install_skills(target.path(), file.to_str().unwrap(), None).unwrap();
        assert_eq!(installed[0].name, "my-skill");
        assert_eq!(installed[0].description, "From a file");
        assert_eq!(
            fs::read_to_string(target.path().join("my-skill/SKILL.md")).unwrap(),
            "---\ndescription: From a file\n---\nfile body\n"
        );

        let unnamed = src.path().join("dir/SKILL.md");
        write_test_file(&unnamed, "plain body\n");
        let installed = install_skills(target.path(), unnamed.to_str().unwrap(), None).unwrap();
        assert_eq!(installed[0].name, "dir");

        assert!(install_skills(target.path(), "/definitely/missing", None).is_err());
        assert!(install_skills(target.path(), "  ", None).is_err());
    }

    #[test]
    fn parses_github_sources() {
        let (raw_url, inferred) = github_blob_to_raw(
            "https://github.com/anthropics/skills/blob/main/skills/pdf/SKILL.md",
        )
        .unwrap();
        assert_eq!(
            raw_url,
            "https://raw.githubusercontent.com/anthropics/skills/main/skills/pdf/SKILL.md"
        );
        assert_eq!(inferred, "pdf");
        assert!(github_blob_to_raw("https://github.com/owner/repo").is_none());
        assert!(github_blob_to_raw("https://gitlab.com/o/r/blob/main/SKILL.md").is_none());

        let source =
            parse_github_repo_source("https://github.com/anthropics/skills/tree/main/skills/pdf")
                .unwrap();
        assert_eq!(source.repo_url, "https://github.com/anthropics/skills.git");
        assert_eq!(source.branch, "main");
        assert_eq!(source.subdir, "skills/pdf");

        let source = parse_github_repo_source("anthropics/skills/skills/pdf").unwrap();
        assert_eq!(source.repo_url, "https://github.com/anthropics/skills.git");
        assert_eq!(source.branch, "");
        assert_eq!(source.subdir, "skills/pdf");

        let source = parse_github_repo_source("owner/repo.git").unwrap();
        assert_eq!(source.repo_url, "https://github.com/owner/repo.git");
        assert!(source.subdir.is_empty());

        assert!(parse_github_repo_source("not a repo").is_none());
        assert!(parse_github_repo_source("https://example.com/owner/repo").is_none());
    }

    #[test]
    fn sanitizes_skill_names_against_traversal() {
        assert_eq!(sanitize_skill_name("  Web Review "), "web-review");
        assert_eq!(sanitize_skill_name("../../etc/passwd"), "etcpasswd");
        assert_eq!(sanitize_skill_name("a/../b"), "a--b");
        assert_eq!(sanitize_skill_name(".."), "");
        assert_eq!(sanitize_skill_name("--__--"), "");
        assert_eq!(sanitize_skill_name("Ünïcode σκιll"), "ncode-ll");
        assert_eq!(sanitize_skill_name(""), "");

        // Removal is confined to the target root.
        let target = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        write_test_file(&outside.path().join("keep.md"), "keep\n");
        assert!(remove_skill(target.path(), "../../etc").is_err());
        assert!(outside.path().join("keep.md").exists());
    }

    #[test]
    fn detects_dotdot_segments() {
        for input in ["..", "../x", "a/../b", r"a\..\b", "a/.."] {
            assert!(has_dotdot_segment(input), "{input}");
        }
        for input in ["", "a", "a/b", "a..b", "...", ".hidden"] {
            assert!(!has_dotdot_segment(input), "{input}");
        }
    }

    #[test]
    fn rejects_git_option_injection() {
        let target = TempDir::new().unwrap();
        for repo in ["--upload-pack=/tmp/evil", "-c", "-"] {
            let err = install_from_git(target.path(), repo, "", "", None).unwrap_err();
            assert!(matches!(err, ContextError::Invalid(_)), "{repo}: {err:?}");
        }
        let err = install_from_git(
            target.path(),
            "https://example.com/repo.git",
            "-branch",
            "",
            None,
        )
        .unwrap_err();
        assert!(matches!(err, ContextError::Invalid(_)), "{err:?}");

        let err = install_from_git(
            target.path(),
            "https://example.com/repo.git\n",
            "",
            "",
            None,
        )
        .unwrap_err();
        assert!(matches!(err, ContextError::Invalid(_)), "{err:?}");
        assert!(install_from_git(target.path(), "  ", "", "", None).is_err());
    }

    #[test]
    fn git_subdir_containment() {
        let repo = TempDir::new().unwrap();
        if run_git_test(repo.path(), &["init"]).is_err() {
            return;
        }
        let _ = run_git_test(repo.path(), &["config", "user.email", "test@example.com"]);
        let _ = run_git_test(repo.path(), &["config", "user.name", "Test"]);
        let _ = run_git_test(repo.path(), &["checkout", "-B", "main"]);
        write_test_file(
            &repo.path().join("skills/foo/SKILL.md"),
            "---\nname: foo\ndescription: foo skill\n---\nbody\n",
        );

        let outside = TempDir::new().unwrap();
        write_test_file(
            &outside.path().join("SKILL.md"),
            "---\nname: escaped\n---\nsecret\n",
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let _ = symlink(outside.path(), repo.path().join("escape"));
        }

        let _ = run_git_test(repo.path(), &["add", "."]);
        if run_git_test(repo.path(), &["commit", "-m", "initial"]).is_err() {
            return;
        }

        let target = TempDir::new().unwrap();
        let repo_path = repo.path().display().to_string();

        for subdir in ["../escape", "escape", "/etc", "skills/../../escape"] {
            let err = install_from_git(target.path(), &repo_path, "", subdir, None).unwrap_err();
            assert!(matches!(err, ContextError::Invalid(_)), "{subdir}: {err:?}");
        }

        let installed =
            install_from_git(target.path(), &repo_path, "", "skills/foo", None).unwrap();
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].name, "foo");
        assert!(target.path().join("foo/SKILL.md").is_file());
        assert!(!target.path().join("escaped").exists());
    }
}
