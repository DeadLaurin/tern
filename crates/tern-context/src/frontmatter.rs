//! Frontmatter parser for skills and slash commands.
//!
//! Skills and commands are markdown files with an optional leading metadata
//! block. Two fences are supported:
//!
//! * `---` … `---` (or `...`): a small YAML subset with `key: value` pairs,
//!   inline lists (`tags: [a, b]`), comma separated lists (`tags: a, b`), and
//!   block lists (`- item`). Unknown keys are ignored, matching the Go
//!   implementation.
//! * `+++` … `+++`: a TOML table, parsed with the `toml` crate.
//!
//! A missing or unterminated block is not an error: the whole input is treated
//! as the body.

use serde::{Deserialize, Serialize};

/// Metadata understood in a frontmatter block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontMatter {
    /// Declared name; falls back to the file or directory name when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Short one-line description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Free-form tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// TOML representation of [`FrontMatter`]; `tags` accepts both a single string
/// and a list of strings.
#[derive(Debug, Deserialize)]
struct TomlFrontMatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    tags: Option<TomlTags>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum TomlTags {
    Many(Vec<String>),
    One(String),
}

/// Splits an optional leading frontmatter block from the markdown body.
///
/// The returned body excludes the fence lines. When no (or an unterminated)
/// block is present, the metadata is empty and the body is the input with a
/// leading BOM and `\r\n` line endings normalized away.
pub fn split_front_matter(content: &str) -> (FrontMatter, String) {
    let normalized = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n");

    let lines: Vec<&str> = normalized.split('\n').collect();
    let Some(first) = lines.first() else {
        return (FrontMatter::default(), normalized);
    };

    // The fence marker decides how the block is parsed.
    let (closing, is_toml) = match first.trim() {
        "---" => ("---", false),
        "+++" => ("+++", true),
        _ => return (FrontMatter::default(), normalized),
    };

    let end = lines.iter().skip(1).position(|line| {
        let trimmed = line.trim();
        trimmed == closing || (!is_toml && trimmed == "...")
    });
    let Some(end) = end.map(|index| index + 1) else {
        return (FrontMatter::default(), normalized);
    };

    let block = &lines[1..end];
    let meta = if is_toml {
        parse_toml_front_matter(block)
    } else {
        parse_front_matter_lines(block)
    };
    (meta, lines[end + 1..].join("\n"))
}

/// Parses the `---` delimited key-value subset used by AGENTS-style markdown.
pub fn parse_front_matter_lines(lines: &[&str]) -> FrontMatter {
    let mut meta = FrontMatter::default();
    let mut reading_tag_list = false;

    for raw in lines {
        let line = raw.trim_end_matches([' ', '\t']);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if reading_tag_list && let Some(rest) = trimmed.strip_prefix('-') {
            let item = clean_scalar(rest);
            if !item.is_empty() {
                meta.tags.push(item);
            }
            continue;
        }

        let Some((key, value)) = trimmed.split_once(':') else {
            reading_tag_list = false;
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        reading_tag_list = false;

        match key.as_str() {
            "name" => meta.name = non_empty(clean_scalar(value)),
            "description" => meta.description = non_empty(clean_scalar(value)),
            "tags" => {
                if value.is_empty() {
                    // YAML block list follows on indented "- item" lines.
                    reading_tag_list = true;
                    continue;
                }
                meta.tags.extend(parse_tag_list(value));
            }
            _ => {}
        }
    }

    meta
}

fn parse_toml_front_matter(lines: &[&str]) -> FrontMatter {
    let Ok(parsed) = toml::from_str::<TomlFrontMatter>(&lines.join("\n")) else {
        return FrontMatter::default();
    };
    let tags = match parsed.tags {
        Some(TomlTags::Many(list)) => list
            .iter()
            .map(|tag| clean_scalar(tag))
            .filter(|tag| !tag.is_empty())
            .collect(),
        Some(TomlTags::One(text)) => parse_tag_list(&text),
        None => Vec::new(),
    };
    FrontMatter {
        name: parsed.name.and_then(|name| non_empty(clean_scalar(&name))),
        description: parsed
            .description
            .and_then(|text| non_empty(clean_scalar(&text))),
        tags,
    }
}

/// Accepts either a YAML inline list (`[a, b]`) or a plain comma separated
/// string (`a, b`).
pub fn parse_tag_list(value: &str) -> Vec<String> {
    let mut value = value.trim();
    if value.is_empty() {
        return Vec::new();
    }
    if value.starts_with('[') && value.ends_with(']') {
        value = value[1..value.len() - 1].trim();
    }
    if value.is_empty() {
        return Vec::new();
    }

    value
        .split(',')
        .filter_map(|part| non_empty(clean_scalar(part)))
        .collect()
}

/// Trims whitespace and removes one layer of matching quotes.
///
/// The quote check happens on the string itself rather than on byte offsets so
/// that unquoted non-ASCII scalars (`Résumé`, `日`, ...) are returned unchanged
/// instead of panicking on a non-char-boundary slice.
pub fn clean_scalar(value: &str) -> String {
    let value = value.trim();
    if let Some(inner) = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return inner
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
            .trim()
            .to_string();
    }
    if let Some(inner) = value
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        return inner.replace("''", "'").trim().to_string();
    }
    value.to_string()
}

fn non_empty(value: String) -> Option<String> {
    if value.is_empty() { None } else { Some(value) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(meta: &FrontMatter) -> (Option<&str>, Option<&str>) {
        (meta.name.as_deref(), meta.description.as_deref())
    }

    #[test]
    fn parses_inline_and_block_tag_lists() {
        let (meta, body) = split_front_matter(
            "---\nname: foo\ndescription: Foo skill\ntags: alpha, beta\n---\n# Foo\n\nFoo body.\n",
        );
        assert_eq!(names(&meta), (Some("foo"), Some("Foo skill")));
        assert_eq!(meta.tags, ["alpha", "beta"]);
        assert_eq!(body, "# Foo\n\nFoo body.\n");

        let (meta, body) = split_front_matter(
            "---\ndescription: Bar skill\ntags:\n  - yaml\n  - list\n---\nBar body",
        );
        assert_eq!(names(&meta), (None, Some("Bar skill")));
        assert_eq!(meta.tags, ["yaml", "list"]);
        assert_eq!(body, "Bar body");

        let (meta, _) = split_front_matter("---\ntags: [global, shared]\n---\nbody\n");
        assert_eq!(meta.tags, ["global", "shared"]);
    }

    #[test]
    fn handles_bom_crlf_and_dot_terminator() {
        let (meta, body) = split_front_matter("\u{feff}---\r\nname: win\r\n---\r\nbody\r\n");
        assert_eq!(meta.name.as_deref(), Some("win"));
        assert_eq!(body, "body\n");

        let (meta, body) = split_front_matter("---\nname: dotted\n...\nbody\n");
        assert_eq!(meta.name.as_deref(), Some("dotted"));
        assert_eq!(body, "body\n");
    }

    #[test]
    fn missing_and_unterminated_blocks_are_body() {
        for input in ["No frontmatter here.\n", "---\nname: open\nbody\n"] {
            let (meta, body) = split_front_matter(input);
            assert_eq!(meta, FrontMatter::default());
            assert!(!body.is_empty());
        }
        let (meta, body) = split_front_matter("");
        assert_eq!(meta, FrontMatter::default());
        assert_eq!(body, "");
    }

    #[test]
    fn strips_one_layer_of_quotes_and_ignores_unknown_keys() {
        let (meta, _) = split_front_matter(
            "---\nname: \"quoted \\\"name\\\"\"\ndescription: 'it''s here'\nmodel: ignored\n# comment\n---\nbody\n",
        );
        assert_eq!(meta.name.as_deref(), Some("quoted \"name\""));
        assert_eq!(meta.description.as_deref(), Some("it's here"));
    }

    #[test]
    fn parses_toml_frontmatter() {
        let (meta, body) =
            split_front_matter("+++\nname = \"info\"\ntags = [\"a\", \"b\"]\n+++\nbody\n");
        assert_eq!(meta.name.as_deref(), Some("info"));
        assert_eq!(meta.tags, ["a", "b"]);
        assert_eq!(body, "body\n");

        let (meta, _) = split_front_matter("+++\ntags = \"solo\"\n+++\nbody\n");
        assert_eq!(meta.tags, ["solo"]);

        // Broken TOML degrades to empty metadata instead of failing.
        let (meta, body) = split_front_matter("+++\nname = [\n+++\nbody\n");
        assert_eq!(meta, FrontMatter::default());
        assert_eq!(body, "body\n");
    }

    #[test]
    fn clean_scalar_trims_and_unquotes() {
        assert_eq!(clean_scalar("  plain  "), "plain");
        assert_eq!(clean_scalar("'single'"), "single");
        assert_eq!(clean_scalar("\"doubled\""), "doubled");
        assert_eq!(clean_scalar("a"), "a");
        assert_eq!(clean_scalar("\"\""), "");
        assert_eq!(clean_scalar("unbalanced\""), "unbalanced\"");
    }

    #[test]
    fn clean_scalar_keeps_unquoted_non_ascii_intact() {
        for value in ["Résumé", "Über uns", "café", "日"] {
            assert_eq!(clean_scalar(value), value);
            assert_eq!(clean_scalar(&format!("  {value}  ")), value);
        }
        assert_eq!(clean_scalar("\"café\""), "café");
        assert_eq!(clean_scalar("'Über uns'"), "Über uns");
    }

    #[test]
    fn frontmatter_handles_non_ascii_scalars_without_panicking() {
        let (meta, body) =
            split_front_matter("---\nname: Résumé\ndescription: Über uns\n---\nbody\n");
        assert_eq!(meta.name.as_deref(), Some("Résumé"));
        assert_eq!(meta.description.as_deref(), Some("Über uns"));
        assert_eq!(body, "body\n");

        let (meta, _) = split_front_matter("---\nname: \"café\"\ntags: [日, café]\n---\n");
        assert_eq!(meta.name.as_deref(), Some("café"));
        assert_eq!(meta.tags, ["日", "café"]);
    }
}
