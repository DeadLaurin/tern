//! `tern-context` — experimental Rust port of `internal/context`.
//!
//! Loads the contextual material injected into a tern session:
//!
//! * [`agents`]: hierarchical `AGENTS.md` / `TERN.md` / `CLAUDE.md` instruction
//!   files.
//! * [`skills`]: on-demand skills, including built-in model skills.
//! * [`commands`]: custom slash commands with `$ARGUMENTS` / `$1` expansion.
//! * [`skill_install`]: installing and removing skills from URLs, git
//!   repositories, and local paths.
//! * [`env`]: the small, volatile environment block for the first user message.
//! * [`repomap`]: a cheap, `.gitignore`-aware repository map.
//!
//! Instruction files and the volatile environment block are intentionally kept
//! separate. The system prompt must remain byte-stable so prefix caching keeps
//! working across turns; volatile data such as the date, the git branch, or
//! command output belongs in the first user message instead.

pub mod agents;
pub mod commands;
pub mod env;
pub mod frontmatter;
pub mod memory;
pub mod repomap;
pub mod skill_install;
pub mod skills;

mod error;
#[cfg(test)]
mod testutil;
mod util;

pub use agents::{
    INSTRUCTION_FILE_NAMES, InstructionFile, MAX_INSTRUCTION_BYTES, Scope, ancestor_dirs,
    format_instructions, load_project_instructions,
};
pub use commands::{SlashCommand, load_command, load_commands, split_args};
pub use env::{
    ENVIRONMENT_TAG, GIT_TIMEOUT, build_initial_context, git_branch, inside_git_repo,
    working_directory,
};
pub use error::ContextError;
pub use frontmatter::{
    FrontMatter, clean_scalar, parse_front_matter_lines, parse_tag_list, split_front_matter,
};
pub use memory::{
    MAX_MEMORY_BYTES, MAX_TOTAL_MEMORY_BYTES, MEMORY_DIR_NAME, MemoryEntry, delete_memory,
    format_memories, list_memories, load_memory, sanitize_memory_name, save_memory,
};
pub use repomap::{
    DEFAULT_MAX_DEPTH, DEFAULT_MAX_ENTRIES, FileSymbols, IndexOptions, MAX_SYMBOL_FILE_BYTES,
    MAX_SYMBOLS_PER_FILE, RepoIndex, Symbol, extract_symbols, index_repo, index_repo_with,
};
pub use skill_install::{
    GitHubSource, SkillFetcher, github_blob_to_raw, has_dotdot_segment, install_from_dir,
    install_from_git, install_from_single_file, install_from_url_contents, install_skill_folder,
    install_skills, install_skills_with_fetcher, parse_github_repo_source, remove_skill,
    sanitize_skill_name,
};
pub use skills::{
    BUILTIN_DEEPSEEK_FLASH_SKILL, MAX_SKILL_FILE_BYTES, Skill, SkillMeta, builtin_model_skill,
    builtin_skill, list_skills, load_skill,
};

/// Serializes a context value (skills, commands, an index) to compact JSON, for
/// CLI and UI consumers that need a machine-readable view.
pub fn to_json<T: serde::Serialize>(value: &T) -> Result<String, ContextError> {
    serde_json::to_string(value).map_err(|err| ContextError::json("serialize context value", err))
}

/// Serializes a context value to pretty-printed JSON.
pub fn to_pretty_json<T: serde::Serialize>(value: &T) -> Result<String, ContextError> {
    serde_json::to_string_pretty(value)
        .map_err(|err| ContextError::json("serialize context value", err))
}

/// Deserializes a value from JSON, the inverse of [`to_json`].
pub fn from_json<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, ContextError> {
    serde_json::from_str(json).map_err(|err| ContextError::json("deserialize context value", err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trips_metadata() {
        let skill = SkillMeta {
            name: "foo".into(),
            description: "Foo skill".into(),
            tags: vec!["a".into(), "b".into()],
            path: "/tmp/foo.md".into(),
            scope: Scope::Project,
        };

        let json = to_json(&skill).unwrap();
        assert!(json.contains("\"scope\":\"project\""), "{json}");
        let parsed: SkillMeta = from_json(&json).unwrap();
        assert_eq!(parsed, skill);

        let pretty = to_pretty_json(&skill).unwrap();
        assert!(pretty.contains('\n'));
        assert_eq!(from_json::<SkillMeta>(&pretty).unwrap(), skill);
    }

    #[test]
    fn json_reports_errors() {
        assert!(matches!(
            from_json::<SkillMeta>("{"),
            Err(ContextError::Json { .. })
        ));

        // JSON object keys must be strings, so a tuple-keyed map fails.
        let mut map = std::collections::BTreeMap::new();
        map.insert((1u8, 2u8), 3u8);
        assert!(matches!(to_json(&map), Err(ContextError::Json { .. })));
    }

    #[test]
    fn instruction_names_are_stable() {
        assert_eq!(INSTRUCTION_FILE_NAMES[0], "AGENTS.md");
        assert!(INSTRUCTION_FILE_NAMES.contains(&"TERN.md"));
        assert!(INSTRUCTION_FILE_NAMES.contains(&"CLAUDE.md"));
    }
}
