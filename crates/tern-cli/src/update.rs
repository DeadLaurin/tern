//! `tern update` and `tern version` — self-update with checksum verification.

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::Env;
use crate::cli::{UpdateArgs, VersionArgs};

/// Default GitHub repository that publishes tern releases.
pub const DEFAULT_UPDATE_REPO: &str = "DeadLaurin/tern";
/// Default GitHub API base.
pub const GITHUB_API_BASE: &str = "https://api.github.com";
/// Default GitHub download base.
pub const GITHUB_DOWNLOAD_BASE: &str = "https://github.com";
/// Maximum size of the decompressed binary.
pub const MAX_UPDATE_BINARY_SIZE: u64 = 256 * 1024 * 1024;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Minimal HTTP abstraction so update logic can be tested without a network.
pub trait Transport: Send + Sync {
    /// Performs a GET and returns the response body.
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>>;
}

/// Real HTTP transport used by the CLI.
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    /// Builds a transport with a 60 second request timeout.
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
        }
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport for ReqwestTransport {
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let response = self
                .client
                .get(url)
                .header("User-Agent", "tern-updater")
                .send()
                .await
                .map_err(|error| error.to_string())?;
            if !response.status().is_success() {
                return Err(format!("GET {url}: HTTP {}", response.status()));
            }
            response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .map_err(|error| error.to_string())
        })
    }
}

/// A published release.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct Release {
    /// Release tag (`v1.2.3` or `exp-v0.8.1`).
    #[serde(default)]
    pub tag_name: String,
    /// Free-form release notes.
    #[serde(default)]
    pub body: String,
    /// Whether this release is marked as a GitHub pre-release.
    #[serde(default)]
    pub prerelease: bool,
    /// Whether this release is still a draft.
    #[serde(default)]
    pub draft: bool,
}

/// Options controlling an update.
pub struct UpdateOptions {
    /// GitHub `owner/repo`.
    pub repo: String,
    /// Version currently running.
    pub current_version: String,
    /// Target OS (normalized to Go/release names: `darwin`, `linux`, `windows`).
    pub os: String,
    /// Target architecture (normalized to Go/release names: `arm64`, `amd64`).
    pub arch: String,
    /// GitHub API base.
    pub api_base: String,
    /// GitHub download base.
    pub download_base: String,
    /// Binary to replace; defaults to the running executable.
    pub target_path: Option<PathBuf>,
    /// Reinstall even when already up to date.
    pub force: bool,
    /// Fetch the latest experimental Rust pre-release instead of stable.
    pub experimental: bool,
    /// HTTP transport.
    pub transport: Arc<dyn Transport>,
}

/// Maps Rust `std::env::consts::OS` to tern's release asset OS name.
pub fn normalize_release_os(os: &str) -> String {
    match os.trim().to_ascii_lowercase().as_str() {
        "macos" => "darwin".to_string(),
        other => other.to_string(),
    }
}

/// Maps Rust `std::env::consts::ARCH` to tern's release asset arch name.
pub fn normalize_release_arch(arch: &str) -> String {
    match arch.trim().to_ascii_lowercase().as_str() {
        "aarch64" => "arm64".to_string(),
        "x86_64" => "amd64".to_string(),
        other => other.to_string(),
    }
}

/// Reports whether a tag or version string belongs to the experimental channel.
pub fn is_experimental_version(tag: &str) -> bool {
    let lower = tag.trim().to_ascii_lowercase();
    lower.starts_with("exp-")
        || lower.starts_with("experimental-")
        || lower.contains("-exp")
        || lower.contains("experimental")
}

impl UpdateOptions {
    /// Builds options with the process platform and the real HTTP client.
    pub fn new(current_version: impl Into<String>) -> Self {
        Self {
            repo: std::env::var("TERN_UPDATE_REPO")
                .ok()
                .map(|repo| repo.trim().to_string())
                .filter(|repo| !repo.is_empty())
                .unwrap_or_else(|| DEFAULT_UPDATE_REPO.to_string()),
            current_version: current_version.into(),
            os: normalize_release_os(std::env::consts::OS),
            arch: normalize_release_arch(std::env::consts::ARCH),
            api_base: GITHUB_API_BASE.to_string(),
            download_base: GITHUB_DOWNLOAD_BASE.to_string(),
            target_path: None,
            force: false,
            experimental: false,
            transport: Arc::new(ReqwestTransport::new()),
        }
    }
}

/// Runs `tern update` (or `tern update experimental` / `tern experimental update`).
pub async fn run(args: UpdateArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut experimental = args.experimental;
    if let Some(channel) = args.channel.as_deref() {
        match channel.trim().to_ascii_lowercase().as_str() {
            "experimental" | "exp" | "rust" => experimental = true,
            "stable" => experimental = false,
            other => {
                let _ = writeln!(
                    err,
                    "tern update: unknown channel {other:?} (expected \"experimental\" or \"stable\")"
                );
                return 2;
            }
        }
    }

    let mut options = UpdateOptions::new(env.version.clone());
    options.force = args.force;
    options.experimental = experimental;
    if let Err(error) = validate_update_repo(&options.repo) {
        let _ = writeln!(err, "tern update: {error}");
        return 1;
    }

    let channel_label = if experimental {
        "experimental"
    } else {
        "stable"
    };

    if args.check {
        match check_for_update(&options).await {
            Ok((release, available)) => {
                if available {
                    let _ = writeln!(
                        out,
                        "Update available ({channel_label}): {} (current {})",
                        release.tag_name, options.current_version
                    );
                    print_release_notes(out, &release.tag_name, &release.body);
                } else {
                    let _ = writeln!(
                        out,
                        "tern is already up to date on {channel_label} ({})",
                        release.tag_name
                    );
                }
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern update: {error}");
                1
            }
        }
    } else {
        let _ = writeln!(
            out,
            "Checking for tern {channel_label} updates from {}...",
            options.repo
        );
        match perform_update(&options).await {
            Ok((tag, updated)) => {
                if updated {
                    let _ = writeln!(out, "Updated tern to {tag}. Run tern to see what's new.");
                    mark_pending_changelog(env, &tag);
                } else {
                    let _ = writeln!(out, "tern is already up to date ({tag})");
                }
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern update: {error}");
                1
            }
        }
    }
}

/// Runs `tern version [--no-check]`.
pub async fn version(
    args: VersionArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let _ = writeln!(out, "tern {}", env.version);
    if args.no_check {
        return 0;
    }
    let mut options = UpdateOptions::new(env.version.clone());
    options.transport = Arc::new(ReqwestTransport::new());
    match check_for_update(&options).await {
        Ok((release, true)) => {
            let _ = writeln!(out, "Update available: {}", release.tag_name);
            print_release_notes(out, &release.tag_name, &release.body);
        }
        Ok((release, false)) => {
            let _ = writeln!(out, "Up to date ({})", release.tag_name);
        }
        Err(error) => {
            let _ = writeln!(err, "tern version: update check failed: {error}");
        }
    }
    0
}

/// Fetches the latest release (stable or experimental) and reports whether an update is available.
pub async fn check_for_update(options: &UpdateOptions) -> Result<(Release, bool), String> {
    let release = resolve_target_release(options).await?;
    let available = is_update_available(&release.tag_name, &options.current_version, options.experimental);
    Ok((release, available))
}

/// Reports whether installing `candidate` over `current` should proceed.
///
/// Cross-channel switches (stable ↔ experimental) are always treated as updates
/// whenever the normalized tags differ. Within the same channel, semantic
/// versions prevent silent downgrades.
pub fn is_update_available(candidate: &str, current: &str, experimental: bool) -> bool {
    let norm = |v: &str| v.trim().trim_start_matches('v').to_string();
    let cand_norm = norm(candidate);
    let curr_norm = norm(current);
    if cand_norm == curr_norm {
        return false;
    }
    let current_is_exp = is_experimental_version(current);
    if experimental != current_is_exp {
        return true;
    }
    if experimental {
        return true;
    }
    if parse_version(current).is_some() {
        is_newer_version(candidate, current)
    } else {
        true
    }
}

/// Fetches the target release for `options` (latest stable or latest experimental prerelease).
pub async fn resolve_target_release(options: &UpdateOptions) -> Result<Release, String> {
    if options.experimental {
        latest_experimental_release(options).await
    } else {
        latest_release(options).await
    }
}

/// Fetches the latest stable release metadata.
pub async fn latest_release(options: &UpdateOptions) -> Result<Release, String> {
    validate_update_repo(&options.repo)?;
    let url = format!(
        "{}/repos/{}/releases/latest",
        options.api_base.trim_end_matches('/'),
        options.repo
    );
    let body = options.transport.get(&url).await?;
    let release: Release =
        serde_json::from_slice(&body).map_err(|error| format!("decode release: {error}"))?;
    if release.tag_name.trim().is_empty() {
        return Err("release has no tag_name".to_string());
    }
    validate_release_tag(&release.tag_name)?;
    Ok(release)
}

/// Fetches the latest published experimental pre-release from GitHub Releases.
pub async fn latest_experimental_release(options: &UpdateOptions) -> Result<Release, String> {
    validate_update_repo(&options.repo)?;
    let url = format!(
        "{}/repos/{}/releases?per_page=30",
        options.api_base.trim_end_matches('/'),
        options.repo
    );
    let body = options.transport.get(&url).await?;
    let releases: Vec<Release> =
        serde_json::from_slice(&body).map_err(|error| format!("decode releases: {error}"))?;
    let chosen = releases
        .iter()
        .find(|rel| {
            !rel.draft
                && !rel.tag_name.trim().is_empty()
                && (rel.prerelease || is_experimental_version(&rel.tag_name))
                && is_experimental_version(&rel.tag_name)
        })
        .or_else(|| {
            releases
                .iter()
                .find(|rel| !rel.draft && rel.prerelease && !rel.tag_name.trim().is_empty())
        })
        .cloned()
        .ok_or_else(|| {
            format!(
                "no experimental release published yet for {}",
                options.repo
            )
        })?;
    validate_release_tag(&chosen.tag_name)?;
    Ok(chosen)
}

/// Downloads, verifies and installs a release.
///
/// Returns the tag and whether the binary was replaced.
pub async fn perform_update(options: &UpdateOptions) -> Result<(String, bool), String> {
    let release = resolve_target_release(options).await?;
    let tag = release.tag_name.clone();
    if !options.force && !is_update_available(&tag, &options.current_version, options.experimental) {
        return Ok((tag, false));
    }

    let asset = asset_name(&tag, &options.os, &options.arch);
    let base = format!(
        "{}/{}/releases/download/{tag}",
        options.download_base.trim_end_matches('/'),
        options.repo
    );
    let checksum_url = format!("{base}/checksums.txt");
    let checksums = options.transport.get(&checksum_url).await?;
    let expected = checksum_for_asset(&String::from_utf8_lossy(&checksums), &asset)?;
    let archive_url = format!("{base}/{asset}");
    let archive = options.transport.get(&archive_url).await?;

    let actual = hex::encode(Sha256::digest(&archive));
    if !actual.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "checksum verification failed for {asset}: expected {expected}, got {actual}"
        ));
    }

    let binary = extract_binary(&archive, &asset, binary_name())?;
    if binary.len() as u64 > MAX_UPDATE_BINARY_SIZE {
        return Err(format!(
            "refusing to install binary larger than {MAX_UPDATE_BINARY_SIZE} bytes"
        ));
    }

    let target = match &options.target_path {
        Some(path) => path.clone(),
        None => std::env::current_exe()
            .map_err(|error| format!("locate current executable: {error}"))?,
    };
    install_binary(&target, &binary)?;
    Ok((tag, true))
}

/// Installs `binary` at `target`, preserving symlinks and using an atomic rename.
pub fn install_binary(target: &Path, binary: &[u8]) -> Result<(), String> {
    let final_path = std::fs::symlink_metadata(target)
        .map(|metadata| {
            if metadata.file_type().is_symlink() {
                std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf())
            } else {
                target.to_path_buf()
            }
        })
        .unwrap_or_else(|_| target.to_path_buf());

    let dir = final_path
        .parent()
        .ok_or_else(|| format!("no parent directory for {}", final_path.display()))?;
    std::fs::create_dir_all(dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    let temporary = dir.join(format!(
        ".{}.new-{}",
        final_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "tern".to_string()),
        std::process::id()
    ));
    std::fs::write(&temporary, binary)
        .map_err(|error| format!("write {}: {error}", temporary.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&temporary, permissions)
            .map_err(|error| format!("chmod {}: {error}", temporary.display()))?;
    }
    std::fs::rename(&temporary, &final_path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("install {}: {error}", final_path.display())
    })
}

/// The release asset name for a platform.
pub fn asset_name(tag: &str, os: &str, arch: &str) -> String {
    let version = tag.trim_start_matches('v');
    let os = normalize_release_os(os);
    let arch = normalize_release_arch(arch);
    match os.as_str() {
        "windows" => format!("tern_{version}_{os}_{arch}.zip"),
        _ => format!("tern_{version}_{os}_{arch}.tar.gz"),
    }
}

/// The binary file name for the current platform.
pub fn binary_name() -> &'static str {
    if cfg!(windows) { "tern.exe" } else { "tern" }
}

/// Extracts `binary_name` from a `.tar.gz` or `.zip` archive.
pub fn extract_binary(archive: &[u8], asset: &str, binary: &str) -> Result<Vec<u8>, String> {
    let temp = std::env::temp_dir().join(format!("tern-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).map_err(|error| format!("create temp dir: {error}"))?;
    let archive_path = temp.join(asset);
    std::fs::write(&archive_path, archive).map_err(|error| format!("write archive: {error}"))?;

    let result = if asset.ends_with(".zip") {
        extract_zip(&archive_path, binary)
    } else {
        extract_tar(&archive_path, &temp, binary)
    };
    let _ = std::fs::remove_dir_all(&temp);
    result
}

fn extract_zip(path: &Path, binary: &str) -> Result<Vec<u8>, String> {
    let output = std::process::Command::new("unzip")
        .arg("-p")
        .arg(path)
        .arg(binary)
        .output()
        .map_err(|error| format!("unzip is required to install this release: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "unzip failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if output.stdout.len() as u64 > MAX_UPDATE_BINARY_SIZE {
        return Err("binary in archive is too large".to_string());
    }
    Ok(output.stdout)
}

fn extract_tar(path: &Path, dir: &Path, binary: &str) -> Result<Vec<u8>, String> {
    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(path)
        .arg("-C")
        .arg(dir)
        .arg(binary)
        .status()
        .map_err(|error| format!("tar is required to install this release: {error}"))?;
    if !status.success() {
        return Err("tar extraction failed".to_string());
    }
    let extracted = dir.join(binary);
    let metadata =
        std::fs::metadata(&extracted).map_err(|error| format!("read extracted binary: {error}"))?;
    if metadata.len() > MAX_UPDATE_BINARY_SIZE {
        return Err("binary in archive is too large".to_string());
    }
    std::fs::read(&extracted).map_err(|error| format!("read extracted binary: {error}"))
}

/// Parses `checksums.txt` and returns the digest for `asset`.
pub fn checksum_for_asset(checksums: &str, asset: &str) -> Result<String, String> {
    for line in checksums.lines() {
        let mut parts = line.split_whitespace();
        let Some(digest) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let name = name.trim_start_matches('*');
        if name == asset && digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(digest.to_ascii_lowercase());
        }
    }
    Err(format!("checksums.txt has no entry for {asset}"))
}

/// Validates a GitHub `owner/repo` string.
pub fn validate_update_repo(repo: &str) -> Result<(), String> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err("update repository is empty".to_string());
    }
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!(
            "invalid update repository {repo:?} (want owner/repo)"
        ));
    };
    let valid = |value: &str| {
        !value.is_empty()
            && value
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
    };
    if !valid(owner) || !valid(name) {
        return Err(format!("invalid update repository {repo:?}"));
    }
    Ok(())
}

/// Validates a release tag.
pub fn validate_release_tag(tag: &str) -> Result<(), String> {
    let tag = tag.trim();
    if tag.is_empty() {
        return Err("release tag is empty".to_string());
    }
    if !tag
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '+' | '-'))
    {
        return Err(format!("invalid release tag {tag:?}"));
    }
    Ok(())
}

/// Reports whether `candidate` is a newer semantic version than `current`.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let Some(candidate) = parse_version(candidate) else {
        return false;
    };
    let Some(current) = parse_version(current) else {
        return false;
    };
    candidate > current
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.prerelease, &other.prerelease) {
                // A final release outranks any prerelease of the same core.
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_version(raw: &str) -> Option<Version> {
    let raw = raw.trim().trim_start_matches('v');
    if raw.is_empty() || raw.eq_ignore_ascii_case("dev") {
        return None;
    }
    let (core, prerelease) = match raw.split_once('-') {
        Some((core, pre)) => (core, Some(pre.to_string())),
        None => (raw, None),
    };
    let core = core.split('+').next().unwrap_or(core);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version {
        major,
        minor,
        patch,
        prerelease,
    })
}

/// Formats release notes, capped at `max_lines` (`0` means no cap).
pub fn format_release_notes(body: &str, max_lines: usize) -> String {
    let body = body.replace("\r\n", "\n").replace('\r', "\n");
    let mut cleaned: Vec<String> = Vec::new();
    let mut blank = false;
    for line in body.split('\n') {
        let line = line.trim_end();
        if line.trim().is_empty() {
            if cleaned.is_empty() || blank {
                continue;
            }
            blank = true;
            cleaned.push(String::new());
            continue;
        }
        blank = false;
        cleaned.push(line.to_string());
    }
    while cleaned.last().is_some_and(|line| line.is_empty()) {
        cleaned.pop();
    }
    let mut truncated = false;
    if max_lines > 0 && cleaned.len() > max_lines {
        cleaned.truncate(max_lines);
        while cleaned.last().is_some_and(|line| line.is_empty()) {
            cleaned.pop();
        }
        truncated = true;
    }
    if cleaned.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for line in &cleaned {
        if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
        }
    }
    if truncated {
        out.push_str("  ...\n");
    }
    out.trim_end_matches('\n').to_string()
}

fn print_release_notes(out: &mut dyn Write, tag: &str, body: &str) {
    let notes = format_release_notes(body, 16);
    if notes.is_empty() {
        return;
    }
    let _ = writeln!(out, "What's new in {tag}:\n{notes}");
}

fn mark_pending_changelog(env: &Env, tag: &str) {
    let _ = std::fs::create_dir_all(&env.config_dir);
    let _ = std::fs::write(
        env.config_dir.join("pending_changelog"),
        format!("{}\n", tag.trim()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeTransport {
        responses: std::collections::BTreeMap<String, Vec<u8>>,
    }

    impl Transport for FakeTransport {
        fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
            let response = self.responses.get(url).cloned();
            Box::pin(async move { response.ok_or_else(|| format!("no fake response for {url}")) })
        }
    }

    fn fake(responses: &[(&str, &str)]) -> Arc<dyn Transport> {
        Arc::new(FakeTransport {
            responses: responses
                .iter()
                .map(|(url, body)| ((*url).to_string(), body.as_bytes().to_vec()))
                .collect(),
        })
    }

    #[test]
    fn repository_and_tag_validation_reject_traversal() {
        for bad in [
            "",
            "owner",
            "owner/repo/extra",
            "../owner/repo",
            "owner/repo?x",
        ] {
            assert!(validate_update_repo(bad).is_err(), "{bad}");
        }
        for good in ["owner/repo", "DeadLaurin/tern", "a_b.c-d/e_f.g"] {
            assert!(validate_update_repo(good).is_ok(), "{good}");
        }
        for bad in ["../v1", "v1/../../x", "v1?x=1", "v1 tag"] {
            assert!(validate_release_tag(bad).is_err(), "{bad}");
        }
        for good in ["v1.2.3", "v1.2.3-rc.1", "1.2.3+build"] {
            assert!(validate_release_tag(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn semver_comparison_handles_prereleases_and_dev() {
        assert!(is_newer_version("v0.4.0", "v0.3.1"));
        assert!(!is_newer_version("v0.3.1", "v0.3.1"));
        assert!(!is_newer_version("v0.3.0", "v0.3.1"));
        assert!(!is_newer_version("v0.4.0", "dev"));
        assert!(is_newer_version("v1.0.0", "v1.0.0-rc.1"));
        assert!(!is_newer_version("v1.0.0-rc.1", "v1.0.0"));
    }

    #[test]
    fn release_notes_are_collapsed_and_capped() {
        let notes = format_release_notes("one\n\n\n\ntwo\nthree\nfour", 2);
        assert_eq!(notes, "  one\n  ...");
        assert_eq!(format_release_notes("\n \n", 16), "");
        assert_eq!(
            format_release_notes("single\r\nline", 16),
            "  single\n  line"
        );
    }

    #[test]
    fn checksum_lookup_parses_gnu_and_bsd_formats() {
        let digest = "a".repeat(64);
        let checksums = format!("{digest}  tern_1.2.3_linux_amd64.tar.gz\n{digest} *other\n");
        assert_eq!(
            checksum_for_asset(&checksums, "tern_1.2.3_linux_amd64.tar.gz").unwrap(),
            digest
        );
        assert!(checksum_for_asset(&checksums, "missing").is_err());
    }

    #[test]
    fn asset_names_use_the_release_layout() {
        assert_eq!(
            asset_name("v1.2.3", "linux", "amd64"),
            "tern_1.2.3_linux_amd64.tar.gz"
        );
        assert_eq!(
            asset_name("v1.2.3", "windows", "amd64"),
            "tern_1.2.3_windows_amd64.zip"
        );
    }

    #[tokio::test]
    async fn checksum_mismatch_leaves_the_target_untouched() {
        let root = tempfile::TempDir::new().unwrap();
        let target = root.path().join("tern");
        std::fs::write(&target, "old").unwrap();
        let api = "https://example.test/api";
        let download = "https://example.test/dl";
        let asset = asset_name("v1.2.3", "linux", "amd64");
        let checksums = format!("{}  {asset}\n", "0".repeat(64));
        let asset_url = format!("https://example.test/dl/o/r/releases/download/v1.2.3/{asset}");
        let transport = fake(&[
            (
                "https://example.test/api/repos/o/r/releases/latest",
                r#"{"tag_name":"v1.2.3","body":"notes"}"#,
            ),
            (
                "https://example.test/dl/o/r/releases/download/v1.2.3/checksums.txt",
                &checksums,
            ),
            (&asset_url, "not-the-binary"),
        ]);
        let options = UpdateOptions {
            repo: "o/r".into(),
            current_version: "v1.0.0".into(),
            os: "linux".into(),
            arch: "amd64".into(),
            api_base: api.into(),
            download_base: download.into(),
            target_path: Some(target.clone()),
            force: false,
            experimental: false,
            transport,
        };
        let error = perform_update(&options).await.unwrap_err();
        assert!(error.contains("checksum verification failed"), "{error}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    }

    #[tokio::test]
    async fn already_up_to_date_does_not_download() {
        let transport = fake(&[(
            "https://example.test/api/repos/o/r/releases/latest",
            r#"{"tag_name":"v1.0.0"}"#,
        )]);
        let options = UpdateOptions {
            repo: "o/r".into(),
            current_version: "v1.0.0".into(),
            os: "linux".into(),
            arch: "amd64".into(),
            api_base: "https://example.test/api".into(),
            download_base: "https://example.test/dl".into(),
            target_path: None,
            force: false,
            experimental: false,
            transport,
        };
        let (tag, updated) = perform_update(&options).await.unwrap();
        assert_eq!(tag, "v1.0.0");
        assert!(!updated);
    }

    #[tokio::test]
    async fn experimental_channel_selects_latest_exp_prerelease_and_normalizes_platform() {
        assert_eq!(
            asset_name("exp-v0.8.1", "macos", "aarch64"),
            "tern_exp-v0.8.1_darwin_arm64.tar.gz"
        );
        assert_eq!(
            asset_name("exp-v0.8.1", "linux", "x86_64"),
            "tern_exp-v0.8.1_linux_amd64.tar.gz"
        );

        let transport = fake(&[(
            "https://example.test/api/repos/o/r/releases?per_page=30",
            r#"[
                {"tag_name":"v0.8.1","prerelease":false,"draft":false,"body":"stable"},
                {"tag_name":"exp-v0.8.1","prerelease":true,"draft":false,"body":"rust experimental"}
            ]"#,
        )]);
        let options = UpdateOptions {
            repo: "o/r".into(),
            current_version: "v0.8.1".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            api_base: "https://example.test/api".into(),
            download_base: "https://example.test/dl".into(),
            target_path: None,
            force: false,
            experimental: true,
            transport,
        };
        let (release, available) = check_for_update(&options).await.unwrap();
        assert_eq!(release.tag_name, "exp-v0.8.1");
        assert!(available);
        // Switching back from experimental to stable is also offered without --force.
        assert!(is_update_available("v0.8.1", "exp-v0.8.1", false));
        assert!(!is_update_available("exp-v0.8.1", "exp-v0.8.1", true));
    }
}
