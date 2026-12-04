//! Skills: discovery, loading, and the built-in model skills.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tern_safepath::{SafePathError, read_regular_file_capped, read_workspace_file_capped};

use crate::agents::Scope;
use crate::error::{ContextError, is_ignorable_read_error};
use crate::frontmatter::split_front_matter;
use crate::util::{is_path_inside, resolve_dir};

/// Maximum number of bytes read from a single skill file.
pub const MAX_SKILL_FILE_BYTES: u64 = 512 * 1024;

/// Name of tern's built-in skill for DeepSeek Flash.
///
/// It is not stored on disk and is deliberately excluded from [`list_skills`],
/// so directory discovery results are unchanged; [`load_skill`] falls back to it
/// only when no user skill overrides the name.
pub const BUILTIN_DEEPSEEK_FLASH_SKILL: &str = "deepseek-flash-fast";

const BUILTIN_DEEPSEEK_FLASH_BODY: &str = r#"# DeepSeek Flash fast execution

Use this when running on DeepSeek Flash (deepseek-flash). It targets the patterns Flash is
slowest at: one-tool-per-turn loops, shelling out for file inspection, and re-running full
verification after every edit.

## Rules

1. Batch independent work. Issue every independent read/grep/glob call in one turn. Several
   reads, several greps, or several globs together, never one call per round-trip.
2. Skip the shell for file work. Do not run bash with cat, head, tail, find, grep, rg, or sed.
   Use the native read, grep, glob, edit, and multi_edit tools.
3. Edit once. Collect all changes to a file and apply them with multi_edit, then re-read only
   the region you changed if needed.
4. Verify cheaply. While iterating, run the focused package test only, for example
   "go test ./internal/agent/". At the end run one chained command covering everything, for
   example "go vet ./... && go test ./...".
5. Stop exploring early. Once you have enough context to make the edit, make it. Do not
   re-read files you already understand or survey directories you do not need.
6. Delegate breadth. For wide multi-directory exploration or independent parallel tasks, hand
   work to task sub-agents instead of serializing many sequential reads yourself.
"#;

/// Lightweight skill metadata, used to build a system-prompt index without
/// reading every skill body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMeta {
    /// Skill name; defaults to the file or directory name.
    pub name: String,
    /// One-line description from frontmatter, if any.
    pub description: String,
    /// Free-form tags from frontmatter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Absolute path of the markdown file.
    pub path: PathBuf,
    /// Origin of the skill.
    pub scope: Scope,
}

/// A fully loaded skill, including its markdown body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    /// Metadata for the skill.
    pub meta: SkillMeta,
    /// Markdown following any frontmatter.
    pub body: String,
}

/// Returns the built-in skill that matches `model`, or `None` when the model
/// has no built-in skill. User skills with the same name always take
/// precedence at load time.
pub fn builtin_model_skill(model: &str) -> Option<Skill> {
    let mut name = model.trim().to_lowercase();
    if let Some(index) = name.rfind(['/', ':']) {
        name = name[index + 1..].trim().to_string();
    }
    let rest = name.strip_prefix("deepseek-flash")?;
    if !rest.is_empty()
        && !rest.starts_with('-')
        && !rest.starts_with('.')
        && !rest.starts_with('@')
    {
        return None;
    }
    builtin_skill(BUILTIN_DEEPSEEK_FLASH_SKILL)
}

/// Returns a copy of a built-in skill so callers cannot mutate shared state.
pub fn builtin_skill(name: &str) -> Option<Skill> {
    if name != BUILTIN_DEEPSEEK_FLASH_SKILL {
        return None;
    }
    Some(Skill {
        meta: SkillMeta {
            name: BUILTIN_DEEPSEEK_FLASH_SKILL.to_string(),
            description:
                "Fast execution playbook for DeepSeek Flash: batch reads, skip the shell, verify once."
                    .to_string(),
            tags: ["deepseek", "deepseek-flash", "performance", "workflow"]
                .iter()
                .map(|tag| (*tag).to_string())
                .collect(),
            path: PathBuf::new(),
            scope: Scope::Global,
        },
        body: BUILTIN_DEEPSEEK_FLASH_BODY.to_string(),
    })
}

struct SkillCandidate {
    meta: SkillMeta,
    /// Higher wins when two files in one root resolve to the same name.
    priority: u8,
}

/// Discovers skills in the global and project skill directories, including
/// automatic detection of Claude (`.claude/skills`) and Agent Skills
/// (`.agents/skills`) directories.
///
/// Both `<dir>/<name>.md` and `<dir>/<name>/SKILL.md` layouts (including
/// symlinked skill folders) are supported. Project skills override global
/// skills with the same name, and tern-specific directories take precedence
/// over Claude/Agent directories within the same scope. The result is sorted by
/// name.
pub fn list_skills(
    work_dir: impl AsRef<Path>,
    global_config_dir: Option<&Path>,
) -> Result<Vec<SkillMeta>, ContextError> {
    let work_dir = resolve_dir(work_dir)?;
    let mut merged: Vec<SkillCandidate> = Vec::new();

    if let Some(global_config_dir) = global_config_dir
        && let Ok(global_dir) = resolve_dir(global_config_dir)
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if let Some(home) = home.as_deref()
            && is_path_inside(&global_dir, home)
        {
            merge_skills(
                &mut merged,
                &home.join(".agents/skills"),
                None,
                Scope::Global,
            )?;
            merge_skills(
                &mut merged,
                &home.join(".claude/skills"),
                None,
                Scope::Global,
            )?;
        }
        merge_skills(&mut merged, &global_dir.join("skills"), None, Scope::Global)?;
    }

    for relative in [".agents/skills", ".claude/skills", ".tern/skills"] {
        merge_skills(
            &mut merged,
            &work_dir.join(relative),
            Some(&work_dir),
            Scope::Project,
        )?;
    }

    merged.sort_by(|left, right| {
        left.meta
            .name
            .cmp(&right.meta.name)
            .then_with(|| left.meta.path.cmp(&right.meta.path))
    });
    Ok(merged.into_iter().map(|candidate| candidate.meta).collect())
}

/// Finds a skill by name and reads its complete markdown body.
pub fn load_skill(
    work_dir: impl AsRef<Path>,
    global_config_dir: Option<&Path>,
    name: &str,
) -> Result<Skill, ContextError> {
    let work_dir = resolve_dir(&work_dir)?;
    let name = name.trim();
    let metas = list_skills(&work_dir, global_config_dir)?;

    for mut meta in metas {
        if meta.name != name {
            continue;
        }
        let root = skill_root(&work_dir, meta.scope);
        let data = read_skill_candidate(root, &meta.path).map_err(|err| {
            ContextError::safepath(format!("read skill {}", meta.path.display()), err)
        })?;
        let (front, body) = split_front_matter(&String::from_utf8_lossy(&data));
        if let Some(declared) = front.name {
            meta.name = declared;
        }
        if let Some(description) = front.description {
            meta.description = description;
        }
        if !front.tags.is_empty() {
            meta.tags = front.tags;
        }
        return Ok(Skill {
            meta,
            body: body.trim().to_string(),
        });
    }

    // User skills win; built-ins are only a fallback.
    if let Some(skill) = builtin_skill(name) {
        return Ok(skill);
    }

    Err(ContextError::SkillNotFound(name.to_string()))
}

fn merge_skills(
    merged: &mut Vec<SkillCandidate>,
    dir: &Path,
    root: Option<&Path>,
    scope: Scope,
) -> Result<(), ContextError> {
    for (name, mut candidate) in discover_skills(dir, root)? {
        candidate.meta.scope = scope;
        match merged.iter_mut().find(|entry| entry.meta.name == name) {
            Some(existing) => *existing = candidate,
            None => merged.push(candidate),
        }
    }
    Ok(())
}

/// Scans a skills directory. A missing directory is not an error.
///
/// When `root` is set, every skill file must stay inside it and symlinks
/// escaping it are skipped. Files are read with regular-file and size checks so
/// FIFOs and devices cannot block discovery.
fn discover_skills(
    dir: &Path,
    root: Option<&Path>,
) -> Result<Vec<(String, SkillCandidate)>, ContextError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(ContextError::io(
                format!("read skills directory {}", dir.display()),
                err,
            ));
        }
    };

    let mut found: Vec<(String, SkillCandidate)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            ContextError::io(format!("read skills directory {}", dir.display()), err)
        })?;

        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if entry_name.starts_with('.') {
            continue;
        }

        let file_type = entry.file_type().map_err(|err| {
            ContextError::io(format!("stat skill entry {}", entry.path().display()), err)
        })?;
        let mut is_dir_entry = file_type.is_dir();
        if file_type.is_symlink() {
            // A symlinked skill folder is followed; the containment check below
            // still rejects targets outside the workspace.
            is_dir_entry = fs::metadata(entry.path())
                .map(|meta| meta.is_dir())
                .unwrap_or(false);
        }

        let (path, priority) = if is_dir_entry {
            (entry.path().join("SKILL.md"), 1u8)
        } else {
            if !has_markdown_extension(&entry_name) {
                continue;
            }
            (entry.path(), 0u8)
        };

        let data = match read_skill_candidate(root, &path) {
            Ok(data) => data,
            Err(err) if is_ignorable_read_error(&err) => continue,
            Err(err) => {
                return Err(ContextError::safepath(
                    format!("read skill {}", path.display()),
                    err,
                ));
            }
        };

        let (front, _body) = split_front_matter(&String::from_utf8_lossy(&data));
        let declared = front.name.as_deref().unwrap_or_default().trim();
        let name = if declared.is_empty() {
            if is_dir_entry {
                entry_name.clone()
            } else {
                file_stem(&entry_name)
            }
        } else {
            declared.to_string()
        };
        if name.is_empty() {
            continue;
        }

        let candidate = SkillCandidate {
            meta: SkillMeta {
                name: name.clone(),
                description: front.description.unwrap_or_default(),
                tags: front.tags,
                path,
                scope: Scope::Global,
            },
            priority,
        };

        match found.iter_mut().find(|(existing, _)| *existing == name) {
            // Prefer `<name>/SKILL.md` over `<name>.md`. For equally specific
            // layouts, prefer the lexicographically smaller path.
            Some((_, existing)) => {
                if candidate.priority < existing.priority {
                    continue;
                }
                if candidate.priority == existing.priority
                    && candidate.meta.path > existing.meta.path
                {
                    continue;
                }
                *existing = candidate;
            }
            None => found.push((name, candidate)),
        }
    }

    Ok(found)
}

fn read_skill_candidate(root: Option<&Path>, path: &Path) -> Result<Vec<u8>, SafePathError> {
    match root {
        Some(root) => read_workspace_file_capped(root, path, MAX_SKILL_FILE_BYTES, false, false)
            .map(|(data, _truncated)| data),
        None => read_regular_file_capped(path, MAX_SKILL_FILE_BYTES, false)
            .map(|(data, _truncated)| data),
    }
}

fn skill_root(work_dir: &Path, scope: Scope) -> Option<&Path> {
    match scope {
        Scope::Project => Some(work_dir),
        Scope::Global => None,
    }
}

fn has_markdown_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .map(|ext| ext.eq_ignore_ascii_case("md"))
        .unwrap_or(false)
}

fn file_stem(name: &str) -> String {
    Path::new(name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::write_test_file;
    use tempfile::TempDir;

    #[test]
    fn lists_and_loads_skills_with_overrides() {
        let global = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();

        write_test_file(
            &global.path().join("skills/foo.md"),
            "---\nname: foo\ndescription: Foo skill\ntags: alpha, beta\n---\n# Foo\n\nFoo body.\n",
        );
        write_test_file(
            &global.path().join("skills/bar/SKILL.md"),
            "---\ndescription: Bar skill\ntags:\n  - yaml\n  - list\n---\nBar body\n",
        );
        write_test_file(
            &global.path().join("skills/override.md"),
            "---\nname: override\ndescription: global override\ntags: [global, shared]\n---\nGlobal body\n",
        );
        write_test_file(
            &work_dir.path().join(".tern/skills/override.md"),
            "---\nname: override\ndescription: project override\ntags: [project]\n---\nProject body\n",
        );
        write_test_file(
            &work_dir.path().join(".tern/skills/plain.md"),
            "No frontmatter here.\n",
        );

        let metas: Vec<_> = list_skills(work_dir.path(), Some(global.path()))
            .unwrap()
            .into_iter()
            .filter(|meta| {
                meta.path.starts_with(work_dir.path()) || meta.path.starts_with(global.path())
            })
            .collect();
        assert_eq!(metas.len(), 4, "{metas:#?}");
        let names: Vec<&str> = metas.iter().map(|meta| meta.name.as_str()).collect();
        assert_eq!(names, ["bar", "foo", "override", "plain"]);

        assert_eq!(metas[0].description, "Bar skill");
        assert_eq!(metas[0].tags, ["yaml", "list"]);
        assert_eq!(metas[0].scope, Scope::Global);
        assert!(metas[0].path.ends_with("bar/SKILL.md"));

        assert_eq!(metas[1].description, "Foo skill");
        assert_eq!(metas[1].tags, ["alpha", "beta"]);

        assert_eq!(metas[2].description, "project override");
        assert_eq!(metas[2].scope, Scope::Project);
        assert_eq!(metas[2].tags, ["project"]);
        assert_eq!(
            metas[2].path,
            work_dir.path().join(".tern/skills/override.md")
        );

        assert_eq!(metas[3].description, "");
        assert!(metas[3].tags.is_empty());

        let foo = load_skill(work_dir.path(), Some(global.path()), "foo").unwrap();
        assert_eq!(foo.meta.name, "foo");
        assert_eq!(foo.meta.description, "Foo skill");
        assert_eq!(foo.body, "# Foo\n\nFoo body.");

        let bar = load_skill(work_dir.path(), Some(global.path()), "bar").unwrap();
        assert_eq!(bar.body, "Bar body");

        let over = load_skill(work_dir.path(), Some(global.path()), "override").unwrap();
        assert_eq!(over.body, "Project body");
        assert_eq!(over.meta.description, "project override");

        let err = load_skill(work_dir.path(), Some(global.path()), "missing").unwrap_err();
        assert!(matches!(err, ContextError::SkillNotFound(name) if name == "missing"));
    }

    #[test]
    fn directory_layout_wins_over_flat_file() {
        let global = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();

        write_test_file(
            &global.path().join("skills/dup.md"),
            "---\nname: dup\ndescription: flat\n---\nflat body\n",
        );
        write_test_file(
            &global.path().join("skills/dup/SKILL.md"),
            "---\nname: dup\ndescription: directory\n---\ndirectory body\n",
        );

        let skill = load_skill(work_dir.path(), Some(global.path()), "dup").unwrap();
        assert_eq!(skill.meta.description, "directory");
        assert_eq!(skill.body, "directory body");
    }

    #[cfg(unix)]
    #[test]
    fn auto_detects_claude_agents_and_symlinked_skills() {
        use std::os::unix::fs::symlink;

        let work_dir = TempDir::new().unwrap();
        let global = TempDir::new().unwrap();

        fn write_skill(root: &Path, name: &str, description: &str) {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {description}\n---\n# {name}\n"),
            )
            .unwrap();
        }

        write_skill(
            &work_dir.path().join(".agents/skills"),
            "shared",
            "from-agents",
        );
        write_skill(
            &work_dir.path().join(".claude/skills"),
            "claude-only",
            "from-claude",
        );
        write_skill(
            &work_dir.path().join(".claude/skills"),
            "shared",
            "from-claude",
        );
        write_skill(
            &work_dir.path().join(".tern/skills"),
            "tern-only",
            "from-tern",
        );

        let target = work_dir.path().join("local-skill-target");
        write_skill(&target, "linked-skill", "via-symlink");
        if symlink(
            target.join("linked-skill"),
            work_dir.path().join(".claude/skills/linked-skill"),
        )
        .is_err()
        {
            return;
        }

        let metas = list_skills(work_dir.path(), Some(global.path())).unwrap();
        let find = |name: &str| metas.iter().find(|meta| meta.name == name);

        assert_eq!(
            find("shared").unwrap().description,
            "from-claude",
            ".claude must override .agents"
        );
        assert!(find("claude-only").is_some(), "{metas:#?}");
        assert!(find("tern-only").is_some(), "{metas:#?}");
        assert!(find("linked-skill").is_some(), "{metas:#?}");
    }

    #[cfg(unix)]
    #[test]
    fn skips_unsafe_workspace_entries() {
        use std::os::unix::fs::symlink;

        let work_dir = TempDir::new().unwrap();
        let global = TempDir::new().unwrap();
        let skills_dir = work_dir.path().join(".tern/skills");
        fs::create_dir_all(&skills_dir).unwrap();

        let outside = TempDir::new().unwrap().path().join("evil.md");
        write_test_file(
            &outside,
            "---\nname: evil\ndescription: escaped\n---\nsecret\n",
        );
        if symlink(&outside, skills_dir.join("evil.md")).is_err() {
            return;
        }

        let outside_dir = TempDir::new().unwrap();
        write_test_file(
            &outside_dir.path().join("SKILL.md"),
            "---\nname: escaped-dir\n---\nbody\n",
        );
        if symlink(outside_dir.path(), skills_dir.join("escaped-dir")).is_err() {
            return;
        }

        let fifo_created = std::process::Command::new("mkfifo")
            .arg(skills_dir.join("pipe.md"))
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        write_test_file(
            &skills_dir.join("huge.md"),
            &"x".repeat(MAX_SKILL_FILE_BYTES as usize + 1),
        );
        write_test_file(&skills_dir.join("good.md"), "---\nname: good\n---\nbody\n");

        let metas = list_skills(work_dir.path(), Some(global.path())).unwrap();
        let names: Vec<&str> = metas.iter().map(|meta| meta.name.as_str()).collect();
        assert!(names.contains(&"good"), "{metas:#?}");
        for unsafe_name in ["evil", "escaped-dir", "pipe", "huge"] {
            assert!(
                !names.contains(&unsafe_name),
                "{unsafe_name} was loaded: {names:?}"
            );
        }
        if !fifo_created {
            assert_eq!(names.len(), 1);
        }

        let err = load_skill(work_dir.path(), Some(global.path()), "evil").unwrap_err();
        assert!(matches!(err, ContextError::SkillNotFound(_)), "{err:?}");
    }

    #[test]
    fn builtin_skill_matches_flash_models() {
        for model in [
            "deepseek-flash",
            "deepseek-flash-fast",
            "deepseek/deepseek-flash",
            "provider:deepseek-flash@latest",
            " DeepSeek-Flash ",
        ] {
            let skill = builtin_model_skill(model).expect(model);
            assert_eq!(skill.meta.name, BUILTIN_DEEPSEEK_FLASH_SKILL);
            assert!(!skill.body.is_empty());
            assert_eq!(skill.meta.scope, Scope::Global);
        }

        for model in ["deepseek-chat", "deepseek-flashx", "", "gpt-4o"] {
            assert!(builtin_model_skill(model).is_none(), "{model}");
        }

        assert!(builtin_skill("nope").is_none());
        // Built-ins are only a fallback, and never appear in listings.
        let work_dir = TempDir::new().unwrap();
        let loaded = load_skill(work_dir.path(), None, BUILTIN_DEEPSEEK_FLASH_SKILL).unwrap();
        assert_eq!(loaded.meta.name, BUILTIN_DEEPSEEK_FLASH_SKILL);
        assert!(list_skills(work_dir.path(), None).unwrap().is_empty());
    }

    #[test]
    fn user_skill_overrides_builtin() {
        let work_dir = TempDir::new().unwrap();
        write_test_file(
            &work_dir
                .path()
                .join(".tern/skills")
                .join(BUILTIN_DEEPSEEK_FLASH_SKILL)
                .join("SKILL.md"),
            "---\nname: deepseek-flash-fast\ndescription: local\n---\nlocal body\n",
        );

        let skill = load_skill(work_dir.path(), None, BUILTIN_DEEPSEEK_FLASH_SKILL).unwrap();
        assert_eq!(skill.body, "local body");
        assert_eq!(skill.meta.description, "local");
    }
}
