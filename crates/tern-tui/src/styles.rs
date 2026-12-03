//! Terminal styles and the CSS-theme-aware [`Palette`].
//!
//! `tern-theme` exposes a `theme.css` as a flat map of design tokens. This
//! module resolves those tokens (hex, `rgb()`, ANSI-256, or named colors) into
//! [`ratatui::style::Color`] values and exposes a small, semantic [`Styles`]
//! bundle used by every renderer in the crate.
//!
//! The palette is deliberately quiet: only semantic tints carry color and no
//! surface is ever painted, so the terminal background stays even.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use tern_theme::LoadedTheme;

/// Base theme used when resolving a [`Palette`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeBase {
    /// Calm neutral dark palette (the default).
    #[default]
    Dark,
    /// Swiss-paper light palette.
    Light,
}

impl ThemeBase {
    /// Parses `dark`/`light`, falling back to [`ThemeBase::Dark`].
    pub fn parse(value: &str) -> Self {
        if value.trim().eq_ignore_ascii_case("light") {
            Self::Light
        } else {
            Self::Dark
        }
    }

    /// The wire name of the base theme.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    /// The opposite base theme.
    pub fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }
}

/// Semantic foreground colors resolved for one base theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// Primary highlight / crisp neutral ink.
    pub accent: Color,
    /// Secondary neutral accent (info, links, slash commands).
    pub teal: Color,
    /// Success, additions, active prompt.
    pub sage: Color,
    /// Warnings, active tools, approvals.
    pub amber: Color,
    /// Errors, deletions, YOLO alert.
    pub coral: Color,
    /// Collapsed/expanded thinking rail.
    pub slate: Color,
    /// Primary text.
    pub text: Color,
    /// Secondary text.
    pub muted: Color,
    /// Dim metadata and timestamps.
    pub subtle: Color,
    /// Hairline borders and dividers.
    pub border: Color,
}

impl Default for Palette {
    fn default() -> Self {
        Self::dark()
    }
}

impl Palette {
    /// The calm neutral dark palette.
    pub fn dark() -> Self {
        Self {
            accent: Color::Rgb(0xE6, 0xEA, 0xF0),
            teal: Color::Rgb(0xB8, 0xC0, 0xCC),
            sage: Color::Rgb(0x8F, 0xBC, 0x8F),
            amber: Color::Rgb(0xD8, 0xB4, 0x6A),
            coral: Color::Rgb(0xD4, 0x7A, 0x84),
            slate: Color::Rgb(0x8E, 0x96, 0xA4),
            text: Color::Rgb(0xE2, 0xE6, 0xEC),
            muted: Color::Rgb(0xA0, 0xA8, 0xB5),
            subtle: Color::Rgb(0x6D, 0x76, 0x85),
            border: Color::Rgb(0x43, 0x4B, 0x59),
        }
    }

    /// The Swiss-paper light palette: dense ink on paper.
    pub fn light() -> Self {
        Self {
            accent: Color::Rgb(0x16, 0x15, 0x0F),
            teal: Color::Rgb(0x4C, 0x49, 0x40),
            sage: Color::Rgb(0x2D, 0x6A, 0x4F),
            amber: Color::Rgb(0x9A, 0x67, 0x00),
            coral: Color::Rgb(0xB4, 0x23, 0x18),
            slate: Color::Rgb(0x4C, 0x49, 0x40),
            text: Color::Rgb(0x16, 0x15, 0x0F),
            muted: Color::Rgb(0x4C, 0x49, 0x40),
            subtle: Color::Rgb(0x76, 0x70, 0x63),
            border: Color::Rgb(0xB8, 0xB2, 0xA6),
        }
    }

    /// Returns the palette for `base`.
    pub fn for_base(base: ThemeBase) -> Self {
        match base {
            ThemeBase::Dark => Self::dark(),
            ThemeBase::Light => Self::light(),
        }
    }

    /// Layers the valid color tokens of a loaded `theme.css` on top of this
    /// palette. Invalid or missing tokens keep the built-in value.
    pub fn apply_theme(&mut self, theme: &LoadedTheme) {
        if !theme.has_custom() {
            return;
        }
        self.accent = theme_color(theme, "--accent", self.accent);
        self.teal = theme_color(theme, "--blue", self.teal);
        self.sage = theme_color(theme, "--sage", self.sage);
        self.amber = theme_color(theme, "--amber", self.amber);
        self.coral = theme_color(theme, "--red", self.coral);
        self.slate = theme_color(theme, "--reasoning", self.slate);
        self.text = theme_color(theme, "--text", self.text);
        self.muted = theme_color(theme, "--muted", self.muted);
        self.subtle = theme_color(theme, "--dim", self.subtle);
        self.border = theme_color(theme, "--border", self.border);
    }

    /// Resolves one CSS/ANSI color string into a ratatui [`Color`].
    ///
    /// Supported forms: `#rgb`, `#rrggbb`, `#rrggbbaa` (alpha is dropped),
    /// `rgb(r, g, b)`, `ansi:N`, a bare index `0..=255`, and the common CSS
    /// color names.
    pub fn parse_color(value: &str) -> Option<Color> {
        let value = value.trim();
        if value.is_empty() {
            return None;
        }
        let lower = value.to_ascii_lowercase();
        if let Some(hex) = lower.strip_prefix('#') {
            return parse_hex(hex);
        }
        if let Some(rest) = lower.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            if parts.len() == 3
                && let (Ok(r), Ok(g), Ok(b)) = (
                    parts[0].parse::<u8>(),
                    parts[1].parse::<u8>(),
                    parts[2].parse::<u8>(),
                )
            {
                return Some(Color::Rgb(r, g, b));
            }
            return None;
        }
        if let Some(idx) = lower
            .strip_prefix("ansi:")
            .and_then(|s| s.trim().parse::<u8>().ok())
        {
            return Some(Color::Indexed(idx));
        }
        if let Ok(index) = lower.parse::<u16>() {
            return u8::try_from(index).ok().map(Color::Indexed);
        }
        Some(match lower.as_str() {
            "reset" | "default" | "inherit" | "transparent" => Color::Reset,
            "black" => Color::Black,
            "red" => Color::Red,
            "green" => Color::Green,
            "yellow" => Color::Yellow,
            "blue" => Color::Blue,
            "magenta" => Color::Magenta,
            "cyan" => Color::Cyan,
            "gray" | "grey" => Color::Gray,
            "darkgray" | "darkgrey" => Color::DarkGray,
            "lightred" => Color::LightRed,
            "lightgreen" => Color::LightGreen,
            "lightyellow" => Color::LightYellow,
            "lightblue" => Color::LightBlue,
            "lightmagenta" => Color::LightMagenta,
            "lightcyan" => Color::LightCyan,
            "white" => Color::White,
            _ => return None,
        })
    }
}

fn parse_hex(hex: &str) -> Option<Color> {
    let digit = |c: char| c.to_digit(16);
    let chars: Vec<char> = hex.chars().collect();
    match chars.len() {
        3 => {
            let r = digit(chars[0])? as u8;
            let g = digit(chars[1])? as u8;
            let b = digit(chars[2])? as u8;
            Some(Color::Rgb(r * 17, g * 17, b * 17))
        }
        6 | 8 => {
            let byte = |i: usize| -> Option<u8> {
                let hi = digit(chars[i])?;
                let lo = digit(chars[i + 1])?;
                Some((hi * 16 + lo) as u8)
            };
            Some(Color::Rgb(byte(0)?, byte(2)?, byte(4)?))
        }
        _ => None,
    }
}

fn theme_color(theme: &LoadedTheme, token: &str, fallback: Color) -> Color {
    let raw = theme
        .tokens
        .get(token)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    match raw {
        Some(value) => Palette::parse_color(value).unwrap_or(fallback),
        None => fallback,
    }
}

/// Every style used by the TUI for one base theme.
///
/// When [`Styles::plain`] is true every helper returns
/// [`Style::default`], which keeps redirected output and `NO_COLOR` sessions
/// free of ANSI escape sequences.
#[derive(Debug, Clone)]
pub struct Styles {
    /// Base theme used to build the palette.
    pub base: ThemeBase,
    /// Resolved semantic colors.
    pub palette: Palette,
    /// Disables every color and modifier.
    pub plain: bool,
}

impl Default for Styles {
    fn default() -> Self {
        Self::dark()
    }
}

impl Styles {
    /// Plain, unstyled output.
    pub fn plain() -> Self {
        Self {
            base: ThemeBase::Dark,
            palette: Palette::dark(),
            plain: true,
        }
    }

    /// The calm neutral dark theme.
    pub fn dark() -> Self {
        Self {
            base: ThemeBase::Dark,
            palette: Palette::dark(),
            plain: false,
        }
    }

    /// The Swiss-paper light theme.
    pub fn light() -> Self {
        Self {
            base: ThemeBase::Light,
            palette: Palette::light(),
            plain: false,
        }
    }

    /// Builds the style bundle for `base`, layering an optional `theme.css`.
    pub fn new(base: ThemeBase, theme: Option<&LoadedTheme>, plain: bool) -> Self {
        let palette = Palette::for_base(base);
        let palette = match theme {
            Some(theme) => {
                let mut palette = palette;
                palette.apply_theme(theme);
                palette
            }
            None => palette,
        };
        Self {
            base,
            palette,
            plain,
        }
    }

    /// Whether styling is disabled.
    pub fn is_plain(&self) -> bool {
        self.plain
    }

    fn fg(&self, color: Color) -> Style {
        if self.plain {
            Style::default()
        } else {
            Style::default().fg(color)
        }
    }

    fn modded(&self, color: Color, modifier: Modifier) -> Style {
        if self.plain {
            Style::default()
        } else {
            Style::default().fg(color).add_modifier(modifier)
        }
    }

    /// Primary text.
    pub fn text(&self) -> Style {
        self.fg(self.palette.text)
    }

    /// Secondary text.
    pub fn muted(&self) -> Style {
        self.fg(self.palette.muted)
    }

    /// Dim metadata.
    pub fn dim(&self) -> Style {
        self.fg(self.palette.subtle)
    }

    /// Accent ink.
    pub fn accent(&self) -> Style {
        self.fg(self.palette.accent)
    }

    /// Secondary accent.
    pub fn teal(&self) -> Style {
        self.fg(self.palette.teal)
    }

    /// Success / additions.
    pub fn sage(&self) -> Style {
        self.fg(self.palette.sage)
    }

    /// Warning / active tool.
    pub fn amber(&self) -> Style {
        self.fg(self.palette.amber)
    }

    /// Error / deletion.
    pub fn coral(&self) -> Style {
        self.fg(self.palette.coral)
    }

    /// Thinking rail.
    pub fn reasoning(&self) -> Style {
        self.modded(self.palette.slate, Modifier::ITALIC)
    }

    /// Bold primary text.
    pub fn bold(&self) -> Style {
        self.modded(self.palette.text, Modifier::BOLD)
    }

    /// Italic text.
    pub fn italic(&self) -> Style {
        self.modded(self.palette.text, Modifier::ITALIC)
    }

    /// Heading text.
    pub fn heading(&self) -> Style {
        self.modded(self.palette.accent, Modifier::BOLD)
    }

    /// Blockquote text.
    pub fn quote(&self) -> Style {
        self.fg(self.palette.muted)
    }

    /// List marker.
    pub fn list(&self) -> Style {
        self.fg(self.palette.teal)
    }

    /// Inline code.
    pub fn inline_code(&self) -> Style {
        self.fg(self.palette.amber)
    }

    /// Fenced code body.
    pub fn code_block(&self) -> Style {
        self.fg(self.palette.muted)
    }

    /// Code keyword.
    pub fn keyword(&self) -> Style {
        self.modded(self.palette.accent, Modifier::BOLD)
    }

    /// Code string literal.
    pub fn string(&self) -> Style {
        self.fg(self.palette.sage)
    }

    /// Code comment.
    pub fn comment(&self) -> Style {
        self.modded(self.palette.subtle, Modifier::ITALIC)
    }

    /// Code number.
    pub fn number(&self) -> Style {
        self.fg(self.palette.amber)
    }

    /// Error text.
    pub fn error(&self) -> Style {
        self.fg(self.palette.coral)
    }

    /// Success text.
    pub fn success(&self) -> Style {
        self.fg(self.palette.sage)
    }

    /// Warning text.
    pub fn warn(&self) -> Style {
        self.fg(self.palette.amber)
    }

    /// Informational text.
    pub fn info(&self) -> Style {
        self.fg(self.palette.teal)
    }

    /// Status-bar label.
    pub fn status_key(&self) -> Style {
        self.fg(self.palette.subtle)
    }

    /// Status-bar value.
    pub fn status_value(&self) -> Style {
        self.fg(self.palette.muted)
    }

    /// Status-bar emphasis.
    pub fn status_accent(&self) -> Style {
        self.modded(self.palette.accent, Modifier::BOLD)
    }

    /// Status-bar alert (YOLO).
    pub fn status_alert(&self) -> Style {
        self.modded(self.palette.coral, Modifier::BOLD)
    }

    /// Prompt marker.
    pub fn prompt(&self) -> Style {
        self.modded(self.palette.accent, Modifier::BOLD)
    }

    /// Placeholder text.
    pub fn placeholder(&self) -> Style {
        self.fg(self.palette.subtle)
    }

    /// Border / rule.
    pub fn border(&self) -> Style {
        self.fg(self.palette.border)
    }

    /// Selected row.
    pub fn selected(&self) -> Style {
        self.modded(self.palette.accent, Modifier::BOLD)
    }

    /// Selected row background (used for pickers).
    pub fn selection_bar(&self) -> Style {
        if self.plain {
            Style::default()
        } else {
            Style::default()
                .fg(self.palette.accent)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
        }
    }

    /// Insertion diff line.
    pub fn diff_add(&self) -> Style {
        self.fg(self.palette.sage)
    }

    /// Deletion diff line.
    pub fn diff_del(&self) -> Style {
        self.fg(self.palette.coral)
    }

    /// Diff hunk header.
    pub fn diff_hunk(&self) -> Style {
        self.fg(self.palette.teal)
    }

    /// Text cursor.
    pub fn cursor(&self) -> Style {
        if self.plain {
            Style::default()
        } else {
            Style::default().add_modifier(Modifier::REVERSED)
        }
    }

    /// Active editor selection.
    pub fn selection(&self) -> Style {
        if self.plain {
            Style::default()
        } else {
            Style::default().add_modifier(Modifier::REVERSED)
        }
    }

    /// Paints `text` with `style` as a span.
    pub fn span(&self, style: Style, text: impl Into<String>) -> Span<'static> {
        Span::styled(text.into(), style)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn parses_hex_and_shorthand() {
        assert_eq!(
            Palette::parse_color("#8fbc8f"),
            Some(Color::Rgb(0x8f, 0xbc, 0x8f))
        );
        assert_eq!(Palette::parse_color("#abc"), Some(Color::Rgb(170, 187, 204)));
        assert_eq!(
            Palette::parse_color("#112233ff"),
            Some(Color::Rgb(0x11, 0x22, 0x33))
        );
        assert_eq!(Palette::parse_color("#zzz"), None);
        assert_eq!(Palette::parse_color("#12345"), None);
    }

    #[test]
    fn parses_ansi_and_named_colors() {
        assert_eq!(Palette::parse_color("42"), Some(Color::Indexed(42)));
        assert_eq!(Palette::parse_color("ansi:200"), Some(Color::Indexed(200)));
        assert_eq!(Palette::parse_color("300"), None);
        assert_eq!(Palette::parse_color("red"), Some(Color::Red));
        assert_eq!(
            Palette::parse_color("rgb(1, 2, 3)"),
            Some(Color::Rgb(1, 2, 3))
        );
        assert_eq!(Palette::parse_color("default"), Some(Color::Reset));
        assert_eq!(Palette::parse_color("nope"), None);
        assert_eq!(Palette::parse_color("  "), None);
    }

    #[test]
    fn theme_tokens_override_palette() {
        let mut tokens = BTreeMap::new();
        tokens.insert("--accent".to_string(), "#010203".to_string());
        tokens.insert("--red".to_string(), "brightred".to_string());
        tokens.insert("--border".to_string(), "not-a-color".to_string());
        let theme = LoadedTheme {
            files: vec!["theme.css".into()],
            tokens,
            ..LoadedTheme::default()
        };
        let styles = Styles::new(ThemeBase::Dark, Some(&theme), false);
        assert_eq!(styles.palette.accent, Color::Rgb(1, 2, 3));
        // Unknown names keep the fallback.
        assert_eq!(styles.palette.coral, Palette::dark().coral);
        assert_eq!(styles.palette.border, Palette::dark().border);
    }

    #[test]
    fn plain_styles_emit_no_modifiers() {
        let styles = Styles::plain();
        assert_eq!(styles.heading(), Style::default());
        assert_eq!(styles.cursor(), Style::default());
        assert_eq!(styles.error(), Style::default());
        assert!(styles.is_plain());
    }

    #[test]
    fn base_theme_toggles() {
        assert_eq!(ThemeBase::parse("LIGHT"), ThemeBase::Light);
        assert_eq!(ThemeBase::parse(""), ThemeBase::Dark);
        assert_eq!(ThemeBase::Dark.toggle(), ThemeBase::Light);
        assert_eq!(ThemeBase::Light.as_str(), "light");
        assert_eq!(Palette::for_base(ThemeBase::Light), Palette::light());
    }
}
