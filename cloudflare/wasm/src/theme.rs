//! Default CSS tokens for the browser-edition engine.
//!
//! This is intentionally self-contained so the Cloudflare/WASM crate does not
//! depend on the native TUI/GUI workspace (`tern-theme`). The web UI layers its
//! Coastal-Tern tokens above this base via `@layer tern-tokens`.

use std::fmt::Write as _;

/// Stable schema version emitted at the top of the generated stylesheet.
const THEME_SCHEMA_VERSION: i64 = 1;

struct TokenSpec {
    name: &'static str,
    default_dark: &'static str,
    default_light: &'static str,
    description: &'static str,
}

const TOKENS: &[TokenSpec] = &[
    TokenSpec {
        name: "--bg",
        default_dark: "#14171c",
        default_light: "#faf9f5",
        description: "canvas background (web UI; TUI inherits terminal bg unless set)",
    },
    TokenSpec {
        name: "--surface",
        default_dark: "#1b1f27",
        default_light: "#f0eee6",
        description: "subtle card/code surface",
    },
    TokenSpec {
        name: "--border",
        default_dark: "#2e3440",
        default_light: "#b8b2a6",
        description: "hairline borders & dividers",
    },
    TokenSpec {
        name: "--text",
        default_dark: "#e6eaf0",
        default_light: "#16150f",
        description: "primary text",
    },
    TokenSpec {
        name: "--muted",
        default_dark: "#9aa3b2",
        default_light: "#4c4940",
        description: "secondary text",
    },
    TokenSpec {
        name: "--dim",
        default_dark: "#6c7586",
        default_light: "#767063",
        description: "dim metadata & timestamps",
    },
    TokenSpec {
        name: "--accent",
        default_dark: "#e6eaf0",
        default_light: "#16150f",
        description: "primary highlight",
    },
    TokenSpec {
        name: "--sage",
        default_dark: "#8fbc8f",
        default_light: "#2d6a4f",
        description: "success, additions, active prompt",
    },
    TokenSpec {
        name: "--amber",
        default_dark: "#d8b46a",
        default_light: "#9a6700",
        description: "warnings, active tools, approvals",
    },
    TokenSpec {
        name: "--blue",
        default_dark: "#88a9d3",
        default_light: "#2c5d8a",
        description: "info, links, slash commands",
    },
    TokenSpec {
        name: "--red",
        default_dark: "#d97a7a",
        default_light: "#b42318",
        description: "errors, deletions, YOLO alert",
    },
    TokenSpec {
        name: "--reasoning",
        default_dark: "#8e96a4",
        default_light: "#4c4940",
        description: "collapsed/expanded thinking rail",
    },
    TokenSpec {
        name: "--radius",
        default_dark: "8px",
        default_light: "8px",
        description: "corner radius (web UI)",
    },
    TokenSpec {
        name: "--font-mono",
        default_dark: r#"ui-monospace, "SF Mono", Menlo, Monaco, Consolas, "Liberation Mono", monospace"#,
        default_light: r#"ui-monospace, "SF Mono", Menlo, Monaco, Consolas, "Liberation Mono", monospace"#,
        description: "monospace font stack (web UI)",
    },
];

/// Returns the browser edition's canonical CSS custom properties for `base`
/// (`"light"` or anything else for dark).
pub fn default_css(base: &str) -> String {
    let light = base.trim().eq_ignore_ascii_case("light");
    let base_name = if light { "light" } else { "dark" };

    let mut out = String::new();
    let _ = writeln!(out, "/* tern-theme-version: {THEME_SCHEMA_VERSION} */");
    let _ = writeln!(
        out,
        "/* tern {base_name} theme. Edit any value below; your file is never overwritten"
    );
    out.push_str("   by updates. Run `tern theme check` after upgrading to see new tokens. */\n");
    out.push_str(":root {\n");
    for spec in TOKENS {
        let value = if light {
            spec.default_light
        } else {
            spec.default_dark
        };
        let _ = writeln!(out, "  /* {} */", spec.description);
        let _ = writeln!(out, "  {}: {};", spec.name, value);
    }
    out.push_str("}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_dark_and_light_tokens() {
        let dark = default_css("dark");
        let light = default_css("light");
        assert!(dark.contains("--bg: #14171c;"));
        assert!(light.contains("--bg: #faf9f5;"));
        assert!(dark.contains("--accent: #e6eaf0;"));
        assert!(light.contains("--accent: #16150f;"));
    }
}
