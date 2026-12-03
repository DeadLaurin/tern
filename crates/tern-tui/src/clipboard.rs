//! Clipboard support: native helpers plus the OSC 52 terminal escape.
//!
//! The native helper list is platform specific (`pbcopy` on macOS, `clip` on
//! Windows, and `wl-copy`/`xclip`/`xsel` on Linux). When no helper exists — or
//! every helper fails — the copy falls back to OSC 52, which works over SSH as
//! long as the terminal emulator supports it.
//!
//! Ported from Go's `internal/tui/clipboard.go`.

use std::io::Write;
use std::process::{Command, Stdio};

use base64::Engine as _;

/// Maximum UTF-8 payload sent through OSC 52. Terminals commonly cap escape
/// sequences; larger payloads are truncated instead of dropped.
pub const OSC52_MAX_BYTES: usize = 74_994;

/// How a copy was delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardMethod {
    /// Terminal OSC 52 escape sequence.
    Osc52,
    /// macOS `pbcopy`.
    Pbcopy,
    /// Wayland `wl-copy`.
    WlCopy,
    /// X11 `xclip`.
    Xclip,
    /// X11 `xsel`.
    Xsel,
    /// Windows `clip`.
    Clip,
}

impl ClipboardMethod {
    /// A short human-readable label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Osc52 => "OSC 52",
            Self::Pbcopy => "pbcopy",
            Self::WlCopy => "wl-copy",
            Self::Xclip => "xclip",
            Self::Xsel => "xsel",
            Self::Clip => "clip",
        }
    }
}

/// Host platform used to pick clipboard helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// macOS.
    Macos,
    /// Windows.
    Windows,
    /// Linux / BSD.
    Linux,
}

impl Platform {
    /// Detects the host platform.
    pub fn detect() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    /// Parses a `std::env::consts::OS` style string.
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "macos" | "darwin" => Self::Macos,
            "windows" => Self::Windows,
            _ => Self::Linux,
        }
    }
}

/// One clipboard helper command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformCommand {
    /// Method reported on success.
    pub method: ClipboardMethod,
    /// Program to execute.
    pub program: &'static str,
    /// Program arguments.
    pub args: &'static [&'static str],
}

static MACOS_COMMANDS: [PlatformCommand; 1] = [PlatformCommand {
    method: ClipboardMethod::Pbcopy,
    program: "pbcopy",
    args: &[],
}];

static WINDOWS_COMMANDS: [PlatformCommand; 1] = [PlatformCommand {
    method: ClipboardMethod::Clip,
    program: "clip",
    args: &[],
}];

static LINUX_COMMANDS: [PlatformCommand; 3] = [
    PlatformCommand {
        method: ClipboardMethod::WlCopy,
        program: "wl-copy",
        args: &[],
    },
    PlatformCommand {
        method: ClipboardMethod::Xclip,
        program: "xclip",
        args: &["-selection", "clipboard"],
    },
    PlatformCommand {
        method: ClipboardMethod::Xsel,
        program: "xsel",
        args: &["--clipboard", "--input"],
    },
];

/// Clipboard helpers for `platform`, in preference order.
pub fn platform_commands(platform: Platform) -> &'static [PlatformCommand] {
    match platform {
        Platform::Macos => &MACOS_COMMANDS,
        Platform::Windows => &WINDOWS_COMMANDS,
        Platform::Linux => &LINUX_COMMANDS,
    }
}

/// Builds the OSC 52 sequence that copies `text` to the system clipboard.
pub fn osc52_sequence(text: &str) -> String {
    let truncated = truncate_utf8(text, OSC52_MAX_BYTES);
    let encoded = base64::engine::general_purpose::STANDARD.encode(truncated.as_bytes());
    format!("\x1b]52;c;{encoded}\x07")
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Controls how [`copy_with`] delivers the payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardOptions {
    /// Host platform.
    pub platform: Platform,
    /// Try native helpers.
    pub allow_platform: bool,
    /// Fall back to OSC 52.
    pub allow_osc52: bool,
}

impl Default for ClipboardOptions {
    fn default() -> Self {
        Self {
            platform: Platform::detect(),
            allow_platform: true,
            allow_osc52: true,
        }
    }
}

impl ClipboardOptions {
    /// Options for `platform` with both transports enabled.
    pub fn for_platform(platform: Platform) -> Self {
        Self {
            platform,
            ..Self::default()
        }
    }
}

/// Clipboard failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClipboardError {
    /// No transport was enabled.
    #[error("clipboard: no transport enabled")]
    NoTransport,
    /// Every enabled transport failed.
    #[error("clipboard: {0}")]
    Failed(String),
}

/// Copies `text` using the host clipboard, falling back to OSC 52.
pub fn copy(text: &str) -> Result<ClipboardMethod, ClipboardError> {
    let mut stdout = std::io::stdout();
    copy_with(
        text,
        ClipboardOptions::default(),
        &mut |command, payload| run_helper(command, payload),
        &mut stdout,
    )
}

/// Copies `text` with injectable transports. `run` executes one helper and
/// returns whether it succeeded; `out` receives the OSC 52 escape sequence.
pub fn copy_with<R, W>(
    text: &str,
    options: ClipboardOptions,
    run: &mut R,
    out: &mut W,
) -> Result<ClipboardMethod, ClipboardError>
where
    R: FnMut(&PlatformCommand, &str) -> Result<(), String>,
    W: Write,
{
    if !options.allow_platform && !options.allow_osc52 {
        return Err(ClipboardError::NoTransport);
    }
    let mut failures: Vec<String> = Vec::new();
    if options.allow_platform {
        for command in platform_commands(options.platform) {
            match run(command, text) {
                Ok(()) => return Ok(command.method),
                Err(error) => failures.push(format!("{}: {error}", command.program)),
            }
        }
    }
    if options.allow_osc52 {
        let sequence = osc52_sequence(text);
        match out.write_all(sequence.as_bytes()).and_then(|_| out.flush()) {
            Ok(()) => return Ok(ClipboardMethod::Osc52),
            Err(error) => failures.push(format!("osc52: {error}")),
        }
    }
    if failures.is_empty() {
        Err(ClipboardError::NoTransport)
    } else {
        Err(ClipboardError::Failed(failures.join("; ")))
    }
}

fn run_helper(command: &PlatformCommand, payload: &str) -> Result<(), String> {
    let mut child = Command::new(command.program)
        .args(command.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    if let Some(mut stdin) = child.stdin.take()
        && let Err(error) = stdin.write_all(payload.as_bytes())
    {
        let _ = child.wait();
        return Err(error.to_string());
    }
    let status = child.wait().map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("exit status {status}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_sequence_is_base64_with_bel() {
        let sequence = osc52_sequence("hello");
        assert_eq!(sequence, "\x1b]52;c;aGVsbG8=\x07");
        assert!(sequence.ends_with('\x07'));
    }

    #[test]
    fn osc52_handles_utf8_and_truncation() {
        let sequence = osc52_sequence("héllo");
        let encoded = sequence
            .trim_start_matches("\x1b]52;c;")
            .trim_end_matches('\x07');
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "héllo");

        let long = "a".repeat(OSC52_MAX_BYTES + 100);
        let sequence = osc52_sequence(&long);
        let encoded = sequence
            .trim_start_matches("\x1b]52;c;")
            .trim_end_matches('\x07');
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(decoded.len(), OSC52_MAX_BYTES);
    }

    #[test]
    fn platform_helpers_match_conventions() {
        let mac = platform_commands(Platform::Macos);
        assert_eq!(mac[0].program, "pbcopy");
        let windows = platform_commands(Platform::Windows);
        assert_eq!(windows[0].program, "clip");
        let linux = platform_commands(Platform::Linux);
        assert_eq!(linux[0].program, "wl-copy");
        assert_eq!(linux[1].program, "xclip");
        assert_eq!(linux[1].args, ["-selection", "clipboard"]);
        assert_eq!(linux[2].program, "xsel");
        assert_eq!(Platform::parse("darwin"), Platform::Macos);
        assert_eq!(Platform::parse("linux"), Platform::Linux);
        assert_eq!(ClipboardMethod::WlCopy.label(), "wl-copy");
    }

    #[test]
    fn copy_prefers_the_first_working_helper() {
        let mut out: Vec<u8> = Vec::new();
        let mut calls = 0;
        let method = copy_with(
            "abc",
            ClipboardOptions::for_platform(Platform::Linux),
            &mut |command, payload| {
                calls += 1;
                assert_eq!(payload, "abc");
                if command.program == "wl-copy" {
                    Err("missing".to_string())
                } else {
                    Ok(())
                }
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(method, ClipboardMethod::Xclip);
        assert_eq!(calls, 2);
        assert!(out.is_empty());
    }

    #[test]
    fn copy_falls_back_to_osc52() {
        let mut out: Vec<u8> = Vec::new();
        let method = copy_with(
            "abc",
            ClipboardOptions::for_platform(Platform::Macos),
            &mut |_, _| Err("no helper".to_string()),
            &mut out,
        )
        .unwrap();
        assert_eq!(method, ClipboardMethod::Osc52);
        assert!(String::from_utf8(out).unwrap().starts_with("\x1b]52;c;"));
    }

    #[test]
    fn copy_reports_errors_and_disabled_transports() {
        let mut out: Vec<u8> = Vec::new();
        let error = copy_with(
            "abc",
            ClipboardOptions {
                platform: Platform::Linux,
                allow_platform: false,
                allow_osc52: false,
            },
            &mut |_, _| Ok(()),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(error, ClipboardError::NoTransport);

        let error = copy_with(
            "abc",
            ClipboardOptions {
                platform: Platform::Linux,
                allow_platform: true,
                allow_osc52: false,
            },
            &mut |_, _| Err("boom".to_string()),
            &mut out,
        )
        .unwrap_err();
        assert!(error.to_string().contains("wl-copy: boom"));
    }
}
