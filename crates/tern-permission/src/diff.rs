//! Unified diff generation for approval previews.
//!
//! Ported from `internal/permission/diff.go`. The Go implementation hand-rolled
//! an LCS edit script; this port uses the [`similar`] crate's Myers diff and
//! keeps the exact output format Tern's previews expect (`--- a/<path>`,
//! `+++ b/<path>`, hunks with three lines of context and always-explicit ranges
//! such as `@@ -1,1 +0,0 @@`).

use similar::{DiffOp, TextDiff};

/// Number of unchanged lines shown around each change.
const CONTEXT: usize = 3;

/// Renders a unified diff between `old_content` and `new_content` for `path`.
///
/// The output uses `a/<path>` and `b/<path>` headers and three lines of
/// context, e.g.
///
/// ```text
/// --- a/main.go
/// +++ b/main.go
/// @@ -1,3 +1,3 @@
///  package main
/// -var version = "1"
/// +var version = "2"
/// ```
///
/// An empty string is returned when the contents are identical.
pub fn unified_diff(path: &str, old_content: &str, new_content: &str) -> String {
    if old_content == new_content {
        return String::new();
    }

    let old_lines = split_diff_lines(old_content);
    let new_lines = split_diff_lines(new_content);

    let name = clean_diff_path(path);
    let mut out = String::new();
    out.push_str(&format!("--- a/{name}\n"));
    out.push_str(&format!("+++ b/{name}\n"));

    let diff = TextDiff::from_slices(&old_lines, &new_lines);
    for hunk in diff.grouped_ops(CONTEXT) {
        let mut old_start = usize::MAX;
        let mut new_start = usize::MAX;
        let mut old_len = 0;
        let mut new_len = 0;
        for op in &hunk {
            let (_, old_range, new_range) = op.as_tag_tuple();
            old_start = old_start.min(old_range.start);
            new_start = new_start.min(new_range.start);
            old_len += old_range.end - old_range.start;
            new_len += new_range.end - new_range.start;
        }
        // A zero-length range is anchored on the line before the hunk.
        let old_display = if old_len == 0 {
            old_start
        } else {
            old_start + 1
        };
        let new_display = if new_len == 0 {
            new_start
        } else {
            new_start + 1
        };
        out.push_str(&format!(
            "@@ -{old_display},{old_len} +{new_display},{new_len} @@\n"
        ));

        for op in &hunk {
            match *op {
                DiffOp::Equal { old_index, len, .. } => {
                    for offset in 0..len {
                        push_line(&mut out, ' ', old_lines[old_index + offset]);
                    }
                }
                DiffOp::Delete {
                    old_index, old_len, ..
                } => {
                    for offset in 0..old_len {
                        push_line(&mut out, '-', old_lines[old_index + offset]);
                    }
                }
                DiffOp::Insert {
                    new_index, new_len, ..
                } => {
                    for offset in 0..new_len {
                        push_line(&mut out, '+', new_lines[new_index + offset]);
                    }
                }
                DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    for offset in 0..old_len {
                        push_line(&mut out, '-', old_lines[old_index + offset]);
                    }
                    for offset in 0..new_len {
                        push_line(&mut out, '+', new_lines[new_index + offset]);
                    }
                }
            }
        }
    }
    out
}

fn push_line(out: &mut String, prefix: char, line: &str) {
    out.push(prefix);
    out.push_str(line);
    out.push('\n');
}

/// Strips a single `./` prefix, then a single leading `/`, so previews always
/// show workspace-relative names.
fn clean_diff_path(path: &str) -> String {
    let name = path.trim();
    let name = if name.is_empty() { "file" } else { name };
    let name = name.strip_prefix("./").unwrap_or(name);
    let name = name.strip_prefix('/').unwrap_or(name);
    name.to_string()
}

/// Splits text into lines, discarding a single trailing newline.
fn split_diff_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let content = content.strip_suffix('\n').unwrap_or(content);
    content.split('\n').collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_content_produces_no_diff() {
        assert_eq!(unified_diff("main.go", "a\nb\n", "a\nb\n"), "");
        assert_eq!(unified_diff("main.go", "", ""), "");
    }

    #[test]
    fn single_line_change() {
        let want = "--- a/main.go\n\
                    +++ b/main.go\n\
                    @@ -1,3 +1,3 @@\n\
                    \x20line1\n\
                    -line2\n\
                    +LINE2\n\
                    \x20line3\n";
        assert_eq!(
            unified_diff("main.go", "line1\nline2\nline3\n", "line1\nLINE2\nline3\n"),
            want
        );
    }

    #[test]
    fn insertion() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "a\nb\nc\nINSERTED\nd\ne\nf\ng\nh\n";
        let got = unified_diff("pkg/x.go", old, new);
        assert!(got.starts_with("--- a/pkg/x.go\n+++ b/pkg/x.go\n"));
        assert!(got.contains("+INSERTED\n"));
        assert!(!got.contains("-c\n"));
        assert!(!got.contains("-d\n"));
    }

    #[test]
    fn deletion() {
        let got = unified_diff("x.txt", "a\nb\ngone\nc\nd\n", "a\nb\nc\nd\n");
        assert!(got.contains("-gone\n"));
        for line in got.trim_end().split('\n') {
            if line.starts_with('+') {
                assert_eq!(line, "+++ b/x.txt");
            }
        }
    }

    #[test]
    fn empty_files() {
        assert_eq!(
            unified_diff("new.txt", "", "hello\n"),
            "--- a/new.txt\n+++ b/new.txt\n@@ -0,0 +1,1 @@\n+hello\n"
        );
        assert_eq!(
            unified_diff("old.txt", "hello\n", ""),
            "--- a/old.txt\n+++ b/old.txt\n@@ -1,1 +0,0 @@\n-hello\n"
        );
    }

    #[test]
    fn separate_hunks() {
        let mut old_lines = Vec::new();
        let mut new_lines = Vec::new();
        for index in 1..=30 {
            old_lines.push(format!("line{index}"));
            let line = match index {
                2 => "changed2".to_string(),
                28 => "changed28".to_string(),
                _ => format!("line{index}"),
            };
            new_lines.push(line);
        }
        let old = format!("{}\n", old_lines.join("\n"));
        let new = format!("{}\n", new_lines.join("\n"));
        let got = unified_diff("long.txt", &old, &new);
        assert_eq!(got.matches("@@ -").count(), 2, "unexpected hunks:\n{got}");
        assert!(got.contains("-line2\n+changed2\n"));
        assert!(got.contains("-line28\n+changed28\n"));
    }

    #[test]
    fn missing_trailing_newline() {
        assert_eq!(
            unified_diff("x.txt", "a\nb", "a\nc"),
            "--- a/x.txt\n+++ b/x.txt\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n"
        );
    }

    #[test]
    fn path_cleaning() {
        assert!(
            unified_diff("./internal/x.go", "a\n", "b\n")
                .starts_with("--- a/internal/x.go\n+++ b/internal/x.go\n")
        );
        assert!(unified_diff("", "a\n", "b\n").starts_with("--- a/file\n+++ b/file\n"));
        assert!(unified_diff("/abs/x.go", "a\n", "b\n").starts_with("--- a/abs/x.go\n"));
    }

    #[test]
    fn large_content_is_well_formed() {
        let mut old = String::new();
        let mut new = String::new();
        for _ in 0..3000 {
            old.push_str("old line\n");
            new.push_str("new line\n");
        }
        let got = unified_diff("big.txt", &old, &new);
        assert!(got.starts_with("--- a/big.txt\n+++ b/big.txt\n@@ "));
        assert!(got.contains("-old line\n+new line\n"));
    }
}
