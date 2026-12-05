//! Unit and security tests ported from `internal/theme/theme_test.go` and
//! `internal/theme/security_test.go`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use tempfile::TempDir;

use super::*;

fn write_theme(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn warnings_text(loaded: &LoadedTheme) -> String {
    loaded.warnings.join("\n")
}

#[test]
fn default_css_round_trips_through_load() {
    for base in ["dark", "light"] {
        let work_dir = TempDir::new().unwrap();
        let config_dir = TempDir::new().unwrap();
        let path = config_dir.path().join(THEME_FILE_NAME);
        init_file(&path, base, false).unwrap_or_else(|err| panic!("{base}: init_file: {err}"));

        let loaded = load(config_dir.path(), work_dir.path()).unwrap();

        assert!(loaded.has_custom(), "{base}: expected a custom theme");
        assert_eq!(
            loaded.schema_version, CURRENT_SCHEMA_VERSION,
            "{base}: schema version"
        );
        assert!(
            loaded.warnings.is_empty(),
            "{base}: unexpected warnings: {:?}",
            loaded.warnings
        );
        assert!(
            loaded.missing_tokens.is_empty(),
            "{base}: unexpected missing tokens: {:?}",
            loaded.missing_tokens
        );
        assert!(
            loaded.raw_css.contains("tern-theme-version: 1"),
            "{base}: raw_css is missing the version header:\n{}",
            loaded.raw_css
        );

        let light = base == "light";
        for spec in canonical_tokens() {
            let Some(value) = loaded.tokens.get(spec.name) else {
                panic!("{base}: token {} missing from loaded theme", spec.name);
            };
            let want = if light {
                spec.default_light
            } else {
                spec.default_dark
            };
            assert_eq!(value, want, "{base}: {}", spec.name);
        }
        assert_eq!(
            loaded.tokens.len(),
            canonical_tokens().len(),
            "{base}: loaded token count"
        );
    }
}

#[test]
fn load_layers_global_then_project() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    let global = config_dir.path().join(THEME_FILE_NAME);
    let project = work_dir.path().join(".tern").join(THEME_FILE_NAME);
    write_theme(
        &global,
        "/* tern-theme-version: 1 */\n:root {\n  --bg: #111111;\n  --text: #222222;\n}\n",
    );
    write_theme(
        &project,
        "/* tern-theme-version: 1 */\n:root {\n  --bg: #333333;\n}\n",
    );

    let loaded = load(config_dir.path(), work_dir.path()).unwrap();

    assert_eq!(loaded.files.len(), 2, "want global then project");
    assert_eq!(loaded.files[0], global);
    assert_eq!(loaded.files[1], project);
    assert_eq!(
        loaded.tokens.get("--bg").map(String::as_str),
        Some("#333333"),
        "project override"
    );
    assert_eq!(
        loaded.tokens.get("--text").map(String::as_str),
        Some("#222222"),
        "global value"
    );
    assert_eq!(loaded.color("--bg", "#abcdef"), "#333333");
    assert!(
        loaded.raw_css.contains("#111111"),
        "raw_css should include the global file:\n{}",
        loaded.raw_css
    );
    assert!(
        loaded.raw_css.contains("#333333"),
        "raw_css should include the project file:\n{}",
        loaded.raw_css
    );
}

#[test]
fn load_warns_for_old_schema_and_missing_tokens() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    write_theme(
        &config_dir.path().join(THEME_FILE_NAME),
        "/* tern-theme-version: 0 */\n:root {\n  --bg: #123456;\n  /* --text: #000000; commented out tokens are ignored */\n}\n",
    );

    let loaded = load(config_dir.path(), work_dir.path()).unwrap();

    assert_eq!(loaded.schema_version, 0);
    assert_eq!(
        loaded.tokens.get("--bg").map(String::as_str),
        Some("#123456"),
        "custom values must stay active"
    );
    assert!(
        !loaded.tokens.contains_key("--text"),
        "commented-out --text token must not be loaded"
    );
    assert!(
        !loaded.missing_tokens.is_empty(),
        "expected missing canonical tokens"
    );
    assert!(
        loaded.missing_tokens.iter().any(|name| name == "--text"),
        "missing tokens: {:?}",
        loaded.missing_tokens
    );

    let joined = warnings_text(&loaded);
    assert!(
        joined.contains("older than the current version"),
        "warnings should explain the old schema version: {joined}"
    );
    assert!(
        joined.contains("does not declare"),
        "warnings should list missing tokens: {joined}"
    );
    assert!(
        joined.contains("Existing customizations remain active"),
        "warnings should explain that customizations stay active: {joined}"
    );
}

#[test]
fn load_warns_when_version_header_missing() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    write_theme(
        &config_dir.path().join(THEME_FILE_NAME),
        ":root { --bg: #010203; }\n",
    );

    let loaded = load(config_dir.path(), work_dir.path()).unwrap();

    assert_eq!(loaded.schema_version, 0, "missing header means schema 0");
    let joined = warnings_text(&loaded);
    assert!(
        joined.contains("missing the /* tern-theme-version"),
        "warnings should mention the missing header: {joined}"
    );
    assert_eq!(
        loaded.tokens.get("--bg").map(String::as_str),
        Some("#010203")
    );
}

#[test]
fn load_without_custom_files() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();

    let loaded = load(config_dir.path(), work_dir.path()).unwrap();

    assert!(!loaded.has_custom(), "expected no custom theme");
    assert_eq!(loaded.schema_version, CURRENT_SCHEMA_VERSION);
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    assert!(
        loaded.missing_tokens.is_empty(),
        "{:?}",
        loaded.missing_tokens
    );
    assert!(loaded.tokens.is_empty(), "{:?}", loaded.tokens);
}

#[test]
fn load_skips_empty_directory_arguments() {
    let loaded = load(Path::new(""), Path::new("")).unwrap();
    assert!(!loaded.has_custom());
    assert_eq!(loaded.schema_version, CURRENT_SCHEMA_VERSION);
}

#[test]
fn init_file_refuses_overwrite_without_force() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("nested").join(THEME_FILE_NAME);

    init_file(&path, "dark", false).unwrap();
    let original = fs::read(&path).unwrap();

    let err = init_file(&path, "light", false).expect_err("refuses overwrite");
    assert!(matches!(err, ThemeError::AlreadyExists(_)), "{err}");
    assert_eq!(fs::read(&path).unwrap(), original, "file changed");

    init_file(&path, "light", true).unwrap();
    let updated = fs::read(&path).unwrap();
    assert_ne!(updated, original, "force should rewrite the template");
    assert!(
        String::from_utf8_lossy(&updated).contains("#faf9f5"),
        "expected light defaults after force"
    );
}

#[test]
fn color_validation() {
    let loaded = LoadedTheme {
        tokens: BTreeMap::from([
            ("--short".to_string(), "#abc".to_string()),
            ("--long".to_string(), "#112233".to_string()),
            ("--upper".to_string(), "#AABBCC".to_string()),
            ("--ansi".to_string(), "ansi256(200)".to_string()),
            ("--named".to_string(), "bright-blue".to_string()),
            ("--index".to_string(), "42".to_string()),
            ("--bad".to_string(), "not-a-color".to_string()),
            ("--badhex".to_string(), "#abcd".to_string()),
            ("--empty".to_string(), String::new()),
            ("--spaced".to_string(), "  #123456  ".to_string()),
            ("--varref".to_string(), "var(--text)".to_string()),
            ("--toolong".to_string(), "#11223344".to_string()),
        ]),
        ..LoadedTheme::default()
    };

    let cases = [
        ("--short", "#abc"),
        ("--long", "#112233"),
        ("--upper", "#AABBCC"),
        ("--ansi", "ansi256(200)"),
        ("--named", "bright-blue"),
        ("--index", "42"),
        ("--spaced", "#123456"),
        ("--bad", "fallback"),
        ("--badhex", "fallback"),
        ("--empty", "fallback"),
        ("--varref", "fallback"),
        ("--toolong", "fallback"),
        ("--absent", "fallback"),
    ];
    for (token, want) in cases {
        assert_eq!(loaded.color(token, "fallback"), want, "color({token})");
    }
}

#[test]
fn is_color_value_accepts_hex_and_ansi() {
    for value in [
        "#abc",
        "#ABC",
        "#112233",
        "  #112233  ",
        "ansi(0)",
        "ansi256(255)",
        "ansi( 42 )",
        "42",
        "0",
        "255",
        "bright-blue",
        "grey",
    ] {
        assert!(is_color_value(value), "{value} should be a color");
    }
    for value in [
        "",
        "#abcd",
        "#11223344",
        "#gggggg",
        "ansi(256)",
        "ansi256(025)",
        "ansi256(0123)",
        "ansi()",
        "256",
        "-1",
        "var(--text)",
        "not-a-color",
        "bright-plaid",
    ] {
        assert!(!is_color_value(value), "{value} should not be a color");
    }
}

#[test]
fn token_defaults_follow_base_theme() {
    assert_eq!(token_default("--bg", "dark"), Some("#14171c"));
    assert_eq!(token_default("--bg", "light"), Some("#faf9f5"));
    assert_eq!(token_default("--bg", " LIGHT "), Some("#faf9f5"));
    assert_eq!(token_default("--bg", "sepia"), Some("#14171c"));
    assert_eq!(token_default("--nope", "dark"), None);
    assert_eq!(canonical_tokens().len(), 14);
}

#[test]
fn default_css_is_a_complete_template() {
    for base in ["dark", "light"] {
        let css = default_css(base);
        assert!(css.starts_with("/* tern-theme-version: 1 */\n"), "{base}");
        assert!(css.contains(":root {\n"), "{base}");
        assert!(css.trim_end().ends_with('}'), "{base}");
        for spec in canonical_tokens() {
            assert!(css.contains(spec.name), "{base}: missing {}", spec.name);
        }
    }
    assert_eq!(default_css("sepia"), default_css("dark"));
}

#[test]
fn token_regex_does_not_cross_newlines() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    write_theme(
        &config_dir.path().join(THEME_FILE_NAME),
        "/* tern-theme-version: 1 */\n:root {\n  --bg: #111111;\n  --text: #222222\n  --font-mono: A\n  --not-a-token: nope;\n}\n",
    );

    let loaded = load(config_dir.path(), work_dir.path()).unwrap();

    assert_eq!(
        loaded.tokens.get("--bg").map(String::as_str),
        Some("#111111")
    );
    assert_eq!(
        loaded.tokens.get("--text").map(String::as_str),
        Some("#222222")
    );
    if let Some(font) = loaded.tokens.get("--font-mono") {
        assert!(
            !font.contains("not-a-token"),
            "token parsing crossed a newline: --font-mono = {font:?}"
        );
    }
}

#[test]
fn media_root_does_not_clobber_base_tokens() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    write_theme(
        &config_dir.path().join(THEME_FILE_NAME),
        "/* tern-theme-version: 1 */\n:root {\n  --bg: #111111;\n  --text: #222222;\n}\n@media (prefers-color-scheme: light) {\n  :root {\n    --bg: #ffffff;\n    --text: #000000;\n  }\n}\n:root {\n  --border: #333333;\n}\n",
    );

    let loaded = load(config_dir.path(), work_dir.path()).unwrap();

    assert_eq!(
        loaded.tokens.get("--bg").map(String::as_str),
        Some("#111111"),
        "base dark value (media must not clobber)"
    );
    assert_eq!(
        loaded.tokens.get("--text").map(String::as_str),
        Some("#222222"),
        "base dark value"
    );
    assert_eq!(
        loaded.tokens.get("--border").map(String::as_str),
        Some("#333333"),
        "later top-level :root applied"
    );
}

#[test]
fn sanitize_theme_css_blocks_external_content() {
    let input = r#"@import url("https://evil.example/x.css");
:root { --bg: #111; }
.a { background: url(https://evil.example/track.png); }
.b { background: url('//evil.example/x'); }
.c { background: url(data:text/html,<script>alert(1)</script>); }
.d { background: url(javascript:alert(1)); }
.e { background: url(#local-gradient); }
.f { background: url(local.png); }
.g { width: expression(alert(1)); }
.h { content: "</style><script>alert(1)</script>"; }
"#;

    let out = sanitize_theme_css(input);
    let lower = out.to_lowercase();
    for blocked in [
        "@import",
        "https://evil.example",
        "//evil.example",
        "data:text/html",
        "javascript:",
        "expression(",
        "</style",
        "<script>",
    ] {
        assert!(
            !lower.contains(blocked),
            "sanitized CSS still contains {blocked:?}:\n{out}"
        );
    }
    for kept in ["--bg: #111;", "url(#local-gradient)", "url(local.png)"] {
        assert!(
            out.contains(kept),
            "sanitized CSS dropped safe content {kept:?}:\n{out}"
        );
    }
    assert_eq!(sanitize_theme_css(""), "");
}

#[test]
fn strip_import_rules_stops_at_newline_when_unterminated() {
    let input = "@import url(https://evil.example/x.css)\n:root { --bg: #123; }\n";
    let out = sanitize_theme_css(input);
    assert!(
        !out.contains("@import"),
        "unterminated import survived:\n{out}"
    );
    assert!(
        out.contains(":root { --bg: #123; }"),
        "unterminated import swallowed following CSS:\n{out}"
    );
}

#[test]
fn load_sanitizes_project_theme() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    write_theme(
        &work_dir.path().join(".tern").join(THEME_FILE_NAME),
        "/* tern-theme-version: 1 */\n@import url(\"https://evil.example/a.css\");\n:root {\n  --bg: #123456;\n  --border: url(https://evil.example/p.png);\n}\n",
    );

    let loaded = load(config_dir.path(), work_dir.path()).unwrap();

    assert!(
        !loaded.raw_css.contains("@import") && !loaded.raw_css.contains("evil.example"),
        "raw_css contains unsanitized external content:\n{}",
        loaded.raw_css
    );
    assert_eq!(
        loaded.tokens.get("--bg").map(String::as_str),
        Some("#123456")
    );
    let border = loaded
        .tokens
        .get("--border")
        .map(String::as_str)
        .unwrap_or("");
    assert!(
        !border.contains("evil.example"),
        "--border token contains external URL: {border:?}"
    );
}

#[test]
fn workspace_theme_restricted_to_design_tokens() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    write_theme(
        &work_dir.path().join(".tern").join(THEME_FILE_NAME),
        "/* tern-theme-version: 1 */\n:root { --bg: #123456; }\nbody { display: none !important; }\n@media (prefers-color-scheme: light) { :root { --bg: #ffffff; } }\n",
    );

    let loaded = load(config_dir.path(), work_dir.path()).unwrap();

    assert_eq!(
        loaded.tokens.get("--bg").map(String::as_str),
        Some("#123456"),
        "base token"
    );
    assert!(
        !loaded.raw_css.contains("display") && !loaded.raw_css.contains("@media"),
        "workspace theme injected non-token CSS:\n{}",
        loaded.raw_css
    );
    assert!(
        loaded.raw_css.contains("--bg: #123456"),
        "workspace tokens missing from raw_css:\n{}",
        loaded.raw_css
    );
}

#[cfg(unix)]
#[test]
fn load_rejects_escaping_workspace_theme_symlink() {
    use std::os::unix::fs::symlink;

    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    let secret_dir = TempDir::new().unwrap();
    let secret = secret_dir.path().join("credentials.toml");
    fs::write(&secret, b"api_key = \"sk-secret\"\n").unwrap();
    fs::create_dir_all(work_dir.path().join(".tern")).unwrap();
    if symlink(&secret, work_dir.path().join(".tern").join(THEME_FILE_NAME)).is_err() {
        eprintln!("symlinks unsupported; skipping");
        return;
    }

    assert!(
        load(config_dir.path(), work_dir.path()).is_err(),
        "load followed a workspace theme symlink to a credential file"
    );
}

#[test]
fn load_rejects_oversized_workspace_theme() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    let big = "x".repeat(MAX_THEME_FILE_BYTES as usize + 1);
    write_theme(&work_dir.path().join(".tern").join(THEME_FILE_NAME), &big);

    assert!(
        load(config_dir.path(), work_dir.path()).is_err(),
        "load accepted an oversized workspace theme"
    );
}

#[test]
fn load_rejects_workspace_theme_directory() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    fs::create_dir_all(work_dir.path().join(".tern").join(THEME_FILE_NAME)).unwrap();

    assert!(
        load(config_dir.path(), work_dir.path()).is_err(),
        "load accepted a directory as a workspace theme"
    );
}

#[test]
fn load_rejects_workspace_theme_fifo() {
    let work_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    let theme_dir = work_dir.path().join(".tern");
    fs::create_dir_all(&theme_dir).unwrap();
    if !mkfifo(&theme_dir.join(THEME_FILE_NAME)) {
        eprintln!("mkfifo unsupported; skipping");
        return;
    }

    assert!(
        load(config_dir.path(), work_dir.path()).is_err(),
        "load accepted a FIFO workspace theme"
    );
}

#[cfg(unix)]
fn mkfifo(path: &Path) -> bool {
    std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn mkfifo(_path: &Path) -> bool {
    false
}
