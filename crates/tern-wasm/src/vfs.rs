//! Pure-Rust in-memory Virtual Filesystem for browser/WASM execution.
//!
//! Provides path normalization that blocks directory traversal, baseline
//! snapshots for unified diffs, 5 built-in starter workspace templates, and a
//! zero-extra-dependency ZIP exporter built on `flate2`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use serde::{Deserialize, Serialize};
use similar::TextDiff;

/// Maximum single file size permitted in the in-memory workspace (4 MiB).
pub const MAX_VFS_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum unified diff size returned by diff helpers (256 KiB).
pub const MAX_DIFF_BYTES: usize = 256 * 1024;

/// Deterministic DOS timestamp (2025-01-01 00:00:00) so ZIP output is
/// reproducible and never touches a wall clock.
const DOS_MOD_TIME: u16 = 0x0000;
const DOS_MOD_DATE: u16 = ((2025 - 1980) << 9) | (1 << 5) | 1;

/// Metadata describing one built-in starter workspace template.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StarterTemplateInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub language: String,
    pub file_count: usize,
}

/// Summary of one file inside [`VirtualFs`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub bytes: usize,
    pub lines: usize,
    pub modified: bool,
    pub created: bool,
}

/// Outcome of writing a file into [`VirtualFs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    pub path: String,
    pub bytes: usize,
    pub lines: usize,
    pub created: bool,
    pub diff: String,
}

/// Serializable checkpoint snapshot of the workspace.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VfsSnapshot {
    pub files: BTreeMap<String, String>,
    pub baseline: BTreeMap<String, String>,
    pub template_id: String,
}

/// In-memory virtual workspace with baseline diff tracking.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VirtualFs {
    files: BTreeMap<String, String>,
    baseline: BTreeMap<String, String>,
    template_id: String,
}

/// Normalizes a relative workspace file path.
///
/// Rejects null bytes, leading `/` (absolute paths), Windows drive letters,
/// `..` traversal segments, and empty paths. Converts Windows `\` separators to
/// `/` and collapses redundant `.` or `//` segments.
pub fn normalize_path(raw: &str) -> Result<String, String> {
    if raw.contains('\0') {
        return Err("path contains null byte".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".to_string());
    }
    let slash_norm = trimmed.replace('\\', "/");
    if slash_norm.starts_with('/') {
        return Err(format!("absolute paths are not allowed: {raw}"));
    }
    let bytes = slash_norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("drive-qualified paths are not allowed: {raw}"));
    }

    let mut parts: Vec<&str> = Vec::new();
    for segment in slash_norm.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(format!("path traversal ('..') is not allowed: {raw}"));
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Err(format!("path resolves to workspace root: {raw}"));
    }
    Ok(parts.join("/"))
}

/// Normalizes an optional directory prefix for `ls`, `glob`, and `grep`.
///
/// `None`, `""`, `"."`, and `"./"` map to `""` (workspace root). Traversal and
/// absolute paths are still rejected.
pub fn normalize_dir_prefix(raw: Option<&str>) -> Result<String, String> {
    let Some(raw) = raw else {
        return Ok(String::new());
    };
    if raw.contains('\0') {
        return Err("path contains null byte".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == "./" || trimmed == ".\\" {
        return Ok(String::new());
    }
    let slash_norm = trimmed.replace('\\', "/");
    if slash_norm.starts_with('/') {
        return Err(format!("absolute paths are not allowed: {raw}"));
    }
    let bytes = slash_norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("drive-qualified paths are not allowed: {raw}"));
    }

    let mut parts: Vec<&str> = Vec::new();
    for segment in slash_norm.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(format!("path traversal ('..') is not allowed: {raw}"));
        }
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

/// Counts text lines (matching `split_lines` semantics: empty string is 0 lines).
pub fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let normalized = text.replace("\r\n", "\n");
    let mut count = normalized.split('\n').count();
    if normalized.ends_with('\n') {
        count = count.saturating_sub(1);
    }
    count
}

/// Generates a unified diff between `old` and `new` for `path`.
pub fn unified_diff(path: &str, old: &str, new: &str) -> String {
    if old == new {
        return String::new();
    }
    let diff = TextDiff::from_lines(old, new);
    let rendered = diff
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string();
    if rendered.len() > MAX_DIFF_BYTES {
        let mut end = MAX_DIFF_BYTES;
        while !rendered.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}\n... [diff truncated]", &rendered[..end])
    } else {
        rendered
    }
}

/// Returns metadata for all 5 built-in starter workspace templates.
pub fn starter_templates() -> Vec<StarterTemplateInfo> {
    TEMPLATE_IDS
        .iter()
        .map(|id| {
            let (name, description, language, files) = build_template_spec(id);
            StarterTemplateInfo {
                id: (*id).to_string(),
                name: name.to_string(),
                description: description.to_string(),
                language: language.to_string(),
                file_count: files.len(),
            }
        })
        .collect()
}

const TEMPLATE_IDS: &[&str] = &[
    "empty",
    "ts-web",
    "rust-mini",
    "python-script",
    "cloudflare-worker",
];

fn build_template_spec(
    id: &str,
) -> (
    &'static str,
    &'static str,
    &'static str,
    BTreeMap<String, String>,
) {
    match id {
        "empty" => (
            "Empty Workspace",
            "Blank virtual workspace ready for your own files or prompts.",
            "text",
            BTreeMap::new(),
        ),
        "ts-web" => {
            let mut m = BTreeMap::new();
            m.insert(
                "package.json".into(),
                r#"{
  "name": "tern-ts-web-starter",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "vite",
    "build": "tsc --noEmit && vite build",
    "test": "vitest run"
  },
  "devDependencies": {
    "typescript": "^5.8.0",
    "vite": "^6.2.0"
  }
}
"#
                .into(),
            );
            m.insert(
                "tsconfig.json".into(),
                r#"{
  "compilerOptions": {
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "bundler",
    "strict": true,
    "noEmit": true,
    "skipLibCheck": true
  },
  "include": ["src"]
}
"#
                .into(),
            );
            m.insert(
                "index.html".into(),
                r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <title>Tern TS Starter</title>
    <link rel="stylesheet" href="/src/styles.css" />
  </head>
  <body>
    <main id="app"></main>
    <script type="module" src="/src/main.ts"></script>
  </body>
</html>
"#
                .into(),
            );
            m.insert(
                "src/counter.ts".into(),
                r#"export interface CounterState {
  value: number;
  step: number;
}

export function createCounter(initial = 0, step = 1): CounterState {
  return { value: initial, step };
}

export function increment(state: CounterState): CounterState {
  return { ...state, value: state.value + state.step };
}

export function reset(state: CounterState): CounterState {
  return { ...state, value: 0 };
}
"#
                .into(),
            );
            m.insert(
                "src/main.ts".into(),
                r##"import { createCounter, increment, reset } from "./counter";

let state = createCounter(0, 1);

function render(): void {
  const root = document.getElementById("app");
  if (!root) return;
  root.innerHTML = `
    <section class="card">
      <h1>Tern TypeScript Starter</h1>
      <p class="count">Count: <strong>${state.value}</strong></p>
      <div class="actions">
        <button id="inc">+${state.step}</button>
        <button id="reset">Reset</button>
      </div>
    </section>
  `;
  root.querySelector("#inc")?.addEventListener("click", () => {
    state = increment(state);
    render();
  });
  root.querySelector("#reset")?.addEventListener("click", () => {
    state = reset(state);
    render();
  });
}

render();
"##
                .into(),
            );
            m.insert(
                "src/styles.css".into(),
                r#":root {
  color-scheme: dark;
  font-family: system-ui, -apple-system, sans-serif;
}

body {
  margin: 0;
  min-height: 100vh;
  display: grid;
  place-items: center;
  background: #14171c;
  color: #e6eaf0;
}

.card {
  padding: 2rem;
  border-radius: 12px;
  border: 1px solid #2e3440;
  background: #1b1f27;
  min-width: 280px;
}

.actions {
  display: flex;
  gap: 0.75rem;
}

button {
  padding: 0.5rem 1rem;
  border-radius: 8px;
  border: 1px solid #2e3440;
  background: #252b36;
  color: #e6eaf0;
  cursor: pointer;
}
"#
                .into(),
            );
            m.insert(
                "README.md".into(),
                "# TypeScript Web Starter\n\nA minimal TypeScript + Vite web app ready to edit with tern.\n".into(),
            );
            (
                "TypeScript Web App",
                "Minimal TypeScript + Vite frontend with modular state and styles.",
                "typescript",
                m,
            )
        }
        "rust-mini" => {
            let mut m = BTreeMap::new();
            m.insert(
                "Cargo.toml".into(),
                r#"[package]
name = "rust-mini"
version = "0.1.0"
edition = "2024"

[dependencies]
"#
                .into(),
            );
            m.insert(
                "src/lib.rs".into(),
                r#"//! Small pure-Rust library starter.

/// Summarizes word and line counts for an input document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextStats {
    pub lines: usize,
    pub words: usize,
    pub chars: usize,
}

pub fn analyze(input: &str) -> TextStats {
    TextStats {
        lines: input.lines().count(),
        words: input.split_whitespace().count(),
        chars: input.chars().count(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_basic_text() {
        let stats = analyze("hello world\nfrom rust\n");
        assert_eq!(stats.lines, 2);
        assert_eq!(stats.words, 4);
    }
}
"#
                .into(),
            );
            m.insert(
                "src/main.rs".into(),
                r#"use rust_mini::analyze;

fn main() {
    let sample = "Welcome to tern!\nEdit this Rust starter in the browser.\n";
    let stats = analyze(sample);
    println!(
        "lines={} words={} chars={}",
        stats.lines, stats.words, stats.chars
    );
}
"#
                .into(),
            );
            m.insert(
                "README.md".into(),
                "# Rust Mini Crate\n\nA compact Rust binary + library crate with unit tests.\n"
                    .into(),
            );
            (
                "Rust Mini Crate",
                "Compact Rust binary and library crate with zero external dependencies.",
                "rust",
                m,
            )
        }
        "python-script" => {
            let mut m = BTreeMap::new();
            m.insert(
                "pyproject.toml".into(),
                r#"[project]
name = "tern-py-starter"
version = "0.1.0"
requires-python = ">=3.11"
description = "Compact Python utility starter"

[tool.pytest.ini_options]
pythonpath = ["src"]
"#
                .into(),
            );
            m.insert(
                "src/utils.py".into(),
                r#""""Formatting and text helpers."""

from __future__ import annotations


def slugify(text: str) -> str:
    """Convert arbitrary text into a lowercase URL-friendly slug."""
    cleaned = "".join(ch.lower() if ch.isalnum() else "-" for ch in text.strip())
    parts = [part for part in cleaned.split("-") if part]
    return "-".join(parts)
"#
                .into(),
            );
            m.insert(
                "src/app.py".into(),
                r#""""Entry point for the Python utility."""

from __future__ import annotations

from utils import slugify


def format_report(titles: list[str]) -> list[dict[str, str]]:
    """Pair each title with its generated slug."""
    return [{"title": title, "slug": slugify(title)} for title in titles]


if __name__ == "__main__":
    samples = ["Hello World!", "Tern WASM Workspace"]
    for item in format_report(samples):
        print(f"{item['title']} -> {item['slug']}")
"#
                .into(),
            );
            m.insert(
                "tests/test_app.py".into(),
                r#"from app import format_report
from utils import slugify


def test_slugify() -> None:
    assert slugify("Hello, World! 2025") == "hello-world-2025"


def test_format_report() -> None:
    report = format_report(["First Post"])
    assert report == [{"title": "First Post", "slug": "first-post"}]
"#
                .into(),
            );
            m.insert(
                "README.md".into(),
                "# Python Utility Starter\n\nA clean Python 3.11+ package layout with pytest unit tests.\n".into(),
            );
            (
                "Python Utility",
                "Clean Python 3.11+ package layout with helpers and pytest unit tests.",
                "python",
                m,
            )
        }
        "cloudflare-worker" => {
            let mut m = BTreeMap::new();
            m.insert(
                "wrangler.toml".into(),
                r#"name = "tern-worker-starter"
main = "src/index.ts"
compatibility_date = "2025-03-01"
"#
                .into(),
            );
            m.insert(
                "package.json".into(),
                r#"{
  "name": "tern-worker-starter",
  "version": "0.1.0",
  "private": true,
  "scripts": {
    "dev": "wrangler dev",
    "deploy": "wrangler deploy",
    "typecheck": "tsc --noEmit"
  },
  "devDependencies": {
    "@cloudflare/workers-types": "^4.20250301.0",
    "typescript": "^5.8.0",
    "wrangler": "^4.0.0"
  }
}
"#
                .into(),
            );
            m.insert(
                "src/router.ts".into(),
                r#"export type RouteHandler = (request: Request, url: URL) => Promise<Response> | Response;

export class Router {
  private routes: Array<{ method: string; path: string; handler: RouteHandler }> = [];

  get(path: string, handler: RouteHandler): this {
    this.routes.push({ method: "GET", path, handler });
    return this;
  }

  post(path: string, handler: RouteHandler): this {
    this.routes.push({ method: "POST", path, handler });
    return this;
  }

  async handle(request: Request): Promise<Response> {
    const url = new URL(request.url);
    for (const route of this.routes) {
      if (route.method === request.method && route.path === url.pathname) {
        return route.handler(request, url);
      }
    }
    return Response.json({ error: "Not Found", path: url.pathname }, { status: 404 });
  }
}
"#
                .into(),
            );
            m.insert(
                "src/index.ts".into(),
                r#"import { Router } from "./router";

const router = new Router()
  .get("/", () =>
    Response.json({
      service: "tern-worker-starter",
      status: "ok",
    })
  )
  .get("/api/health", () => Response.json({ healthy: true }));

export default {
  async fetch(request: Request): Promise<Response> {
    return router.handle(request);
  },
};
"#
                .into(),
            );
            m.insert(
                "README.md".into(),
                "# Cloudflare Worker Starter\n\nEdge TypeScript Worker with a lightweight JSON router.\n".into(),
            );
            (
                "Cloudflare Worker",
                "Edge TypeScript Worker with wrangler.toml and a lightweight JSON router.",
                "typescript",
                m,
            )
        }
        _ => (
            "Empty Workspace",
            "Blank virtual workspace.",
            "text",
            BTreeMap::new(),
        ),
    }
}

impl VirtualFs {
    /// Creates an empty virtual workspace.
    pub fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            baseline: BTreeMap::new(),
            template_id: "empty".to_string(),
        }
    }

    /// Loads one of the 5 built-in starter templates, resetting the workspace
    /// and baseline snapshot.
    pub fn load_template(&mut self, id: &str) -> Result<StarterTemplateInfo, String> {
        let trimmed = id.trim();
        if !TEMPLATE_IDS.contains(&trimmed) {
            return Err(format!(
                "unknown starter template '{trimmed}'; available: {}",
                TEMPLATE_IDS.join(", ")
            ));
        }
        let (name, description, language, files) = build_template_spec(trimmed);
        let file_count = files.len();
        self.baseline = files.clone();
        self.files = files;
        self.template_id = trimmed.to_string();
        Ok(StarterTemplateInfo {
            id: trimmed.to_string(),
            name: name.to_string(),
            description: description.to_string(),
            language: language.to_string(),
            file_count,
        })
    }

    /// Imports files from a path -> content map.
    ///
    /// Every path is validated via [`normalize_path`] before mutating state.
    /// When `replace` is true, existing files are cleared and the baseline is
    /// reset to the imported files. When `replace` is false, imported files are
    /// merged into the workspace (and added to baseline if absent).
    pub fn import_files(
        &mut self,
        incoming: BTreeMap<String, String>,
        replace: bool,
    ) -> Result<usize, String> {
        let mut normalized = BTreeMap::new();
        for (raw_path, content) in incoming {
            if content.len() > MAX_VFS_FILE_BYTES {
                return Err(format!(
                    "file '{raw_path}' exceeds maximum size of {MAX_VFS_FILE_BYTES} bytes"
                ));
            }
            let path = normalize_path(&raw_path)?;
            normalized.insert(path, content);
        }
        let count = normalized.len();
        if replace {
            self.baseline = normalized.clone();
            self.files = normalized;
            self.template_id = "custom".to_string();
        } else {
            for (path, content) in normalized {
                self.baseline
                    .entry(path.clone())
                    .or_insert_with(|| content.clone());
                self.files.insert(path, content);
            }
        }
        Ok(count)
    }

    /// Returns a reference to the current file map.
    pub fn files(&self) -> &BTreeMap<String, String> {
        &self.files
    }

    /// Returns a reference to the baseline snapshot map.
    pub fn baseline(&self) -> &BTreeMap<String, String> {
        &self.baseline
    }

    /// Returns the active template identifier.
    pub fn template_id(&self) -> &str {
        &self.template_id
    }

    /// Reads a file from the workspace.
    pub fn read(&self, path: &str) -> Result<&str, String> {
        let norm = normalize_path(path)?;
        self.files
            .get(&norm)
            .map(String::as_str)
            .ok_or_else(|| format!("file not found: {norm}"))
    }

    /// Checks whether a normalized path exists in the workspace.
    pub fn exists(&self, path: &str) -> Result<bool, String> {
        let norm = normalize_path(path)?;
        Ok(self.files.contains_key(&norm))
    }

    /// Writes or overwrites a file, returning a unified diff against the
    /// previous content.
    pub fn write(&mut self, path: &str, content: String) -> Result<WriteOutcome, String> {
        let norm = normalize_path(path)?;
        if content.len() > MAX_VFS_FILE_BYTES {
            return Err(format!(
                "file '{norm}' exceeds maximum size of {MAX_VFS_FILE_BYTES} bytes"
            ));
        }
        let old = self.files.get(&norm).cloned();
        let created = old.is_none();
        let diff = unified_diff(&norm, old.as_deref().unwrap_or(""), &content);
        let bytes = content.len();
        let lines = count_lines(&content);
        self.files.insert(norm.clone(), content);
        Ok(WriteOutcome {
            path: norm,
            bytes,
            lines,
            created,
            diff,
        })
    }

    /// Deletes a file from the workspace, returning its prior content if it
    /// existed.
    pub fn delete(&mut self, path: &str) -> Result<Option<String>, String> {
        let norm = normalize_path(path)?;
        Ok(self.files.remove(&norm))
    }

    /// Returns sorted metadata for every file in the workspace.
    pub fn list_entries(&self) -> Vec<FileEntry> {
        self.files
            .iter()
            .map(|(path, content)| {
                let base = self.baseline.get(path);
                let created = base.is_none();
                let modified = match base {
                    Some(prev) => prev != content,
                    None => true,
                };
                FileEntry {
                    path: path.clone(),
                    bytes: content.len(),
                    lines: count_lines(content),
                    modified,
                    created,
                }
            })
            .collect()
    }

    /// Computes the unified diff for one file against the baseline snapshot.
    pub fn diff_file(&self, path: &str) -> Result<String, String> {
        let norm = normalize_path(path)?;
        let old = self.baseline.get(&norm).map(String::as_str).unwrap_or("");
        let new = self.files.get(&norm).map(String::as_str).unwrap_or("");
        Ok(unified_diff(&norm, old, new))
    }

    /// Computes a combined unified diff for all modified, created, or deleted
    /// files relative to the baseline snapshot.
    pub fn diff_all(&self) -> String {
        let mut keys = BTreeSet::new();
        for key in self.baseline.keys() {
            keys.insert(key.as_str());
        }
        for key in self.files.keys() {
            keys.insert(key.as_str());
        }
        let mut out = String::new();
        for key in keys {
            let old = self.baseline.get(key).map(String::as_str).unwrap_or("");
            let new = self.files.get(key).map(String::as_str).unwrap_or("");
            if old != new {
                let chunk = unified_diff(key, old, new);
                if !chunk.is_empty() {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(&chunk);
                }
            }
        }
        out
    }

    /// Captures a checkpoint snapshot of the workspace.
    pub fn snapshot(&self) -> VfsSnapshot {
        VfsSnapshot {
            files: self.files.clone(),
            baseline: self.baseline.clone(),
            template_id: self.template_id.clone(),
        }
    }

    /// Restores the workspace from a previously captured snapshot.
    pub fn restore(&mut self, snapshot: VfsSnapshot) {
        self.files = snapshot.files;
        self.baseline = snapshot.baseline;
        self.template_id = snapshot.template_id;
    }

    /// Exports the entire workspace as a standard ZIP archive using pure-Rust
    /// Deflate compression (`flate2::write::DeflateEncoder`) and CRC-32
    /// (`flate2::Crc`).
    pub fn export_zip(&self) -> Result<Vec<u8>, String> {
        struct CdEntry {
            name: Vec<u8>,
            method: u16,
            crc32: u32,
            compressed_size: u32,
            uncompressed_size: u32,
            local_header_offset: u32,
        }

        if self.files.len() > u16::MAX as usize {
            return Err("workspace has too many files for standard ZIP format".to_string());
        }

        let mut archive: Vec<u8> = Vec::new();
        let mut central_dir: Vec<CdEntry> = Vec::with_capacity(self.files.len());

        for (path, content) in &self.files {
            let name_bytes = path.as_bytes();
            let name_len = u16::try_from(name_bytes.len())
                .map_err(|_| format!("filename too long for ZIP: {path}"))?;
            let raw = content.as_bytes();
            let uncompressed_size =
                u32::try_from(raw.len()).map_err(|_| format!("file too large for ZIP: {path}"))?;

            let mut crc = Crc::new();
            crc.update(raw);
            let crc32 = crc.sum();

            let (method, payload): (u16, Vec<u8>) = if raw.is_empty() {
                (0u16, Vec::new())
            } else {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
                encoder
                    .write_all(raw)
                    .map_err(|err| format!("deflate write failed for {path}: {err}"))?;
                let compressed = encoder
                    .finish()
                    .map_err(|err| format!("deflate finish failed for {path}: {err}"))?;
                (8u16, compressed)
            };

            let compressed_size = u32::try_from(payload.len())
                .map_err(|_| format!("compressed file too large for ZIP: {path}"))?;
            let local_header_offset = u32::try_from(archive.len())
                .map_err(|_| "ZIP archive exceeds 4 GiB limit".to_string())?;

            // Local File Header (30 bytes + filename + payload)
            archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes()); // signature
            archive.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
            archive.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
            archive.extend_from_slice(&method.to_le_bytes()); // compression method
            archive.extend_from_slice(&DOS_MOD_TIME.to_le_bytes());
            archive.extend_from_slice(&DOS_MOD_DATE.to_le_bytes());
            archive.extend_from_slice(&crc32.to_le_bytes());
            archive.extend_from_slice(&compressed_size.to_le_bytes());
            archive.extend_from_slice(&uncompressed_size.to_le_bytes());
            archive.extend_from_slice(&name_len.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes()); // extra field length
            archive.extend_from_slice(name_bytes);
            archive.extend_from_slice(&payload);

            central_dir.push(CdEntry {
                name: name_bytes.to_vec(),
                method,
                crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
        }

        let cd_offset = u32::try_from(archive.len())
            .map_err(|_| "ZIP archive exceeds 4 GiB limit".to_string())?;

        for entry in &central_dir {
            let name_len = entry.name.len() as u16;
            // Central Directory File Header (46 bytes + filename)
            archive.extend_from_slice(&0x0201_4b50u32.to_le_bytes()); // signature
            archive.extend_from_slice(&0x0314u16.to_le_bytes()); // version made by (Unix, 2.0)
            archive.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
            archive.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
            archive.extend_from_slice(&entry.method.to_le_bytes());
            archive.extend_from_slice(&DOS_MOD_TIME.to_le_bytes());
            archive.extend_from_slice(&DOS_MOD_DATE.to_le_bytes());
            archive.extend_from_slice(&entry.crc32.to_le_bytes());
            archive.extend_from_slice(&entry.compressed_size.to_le_bytes());
            archive.extend_from_slice(&entry.uncompressed_size.to_le_bytes());
            archive.extend_from_slice(&name_len.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes()); // extra length
            archive.extend_from_slice(&0u16.to_le_bytes()); // comment length
            archive.extend_from_slice(&0u16.to_le_bytes()); // disk number start
            archive.extend_from_slice(&0u16.to_le_bytes()); // internal file attributes
            archive.extend_from_slice(&(0o100644u32 << 16).to_le_bytes()); // external file attributes
            archive.extend_from_slice(&entry.local_header_offset.to_le_bytes());
            archive.extend_from_slice(&entry.name);
        }

        let cd_end = u32::try_from(archive.len())
            .map_err(|_| "ZIP archive exceeds 4 GiB limit".to_string())?;
        let cd_size = cd_end - cd_offset;
        let entry_count = central_dir.len() as u16;

        // End of Central Directory Record (22 bytes)
        archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes()); // signature
        archive.extend_from_slice(&0u16.to_le_bytes()); // disk number
        archive.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        archive.extend_from_slice(&entry_count.to_le_bytes()); // entries on disk
        archive.extend_from_slice(&entry_count.to_le_bytes()); // total entries
        archive.extend_from_slice(&cd_size.to_le_bytes());
        archive.extend_from_slice(&cd_offset.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // comment length

        Ok(archive)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::DeflateDecoder;
    use std::io::Read;

    fn read_u16(buf: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([buf[off], buf[off + 1]])
    }

    fn read_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    }

    /// Parses a standard ZIP buffer (EOCD -> Central Directory -> Local Headers)
    /// and inflates every entry while verifying its CRC-32.
    fn decode_zip_and_verify(bytes: &[u8]) -> BTreeMap<String, String> {
        assert!(bytes.len() >= 22, "zip too short");
        let eocd = bytes.len() - 22;
        assert_eq!(read_u32(bytes, eocd), 0x0605_4b50, "EOCD signature");
        let entries_on_disk = read_u16(bytes, eocd + 8);
        let total_entries = read_u16(bytes, eocd + 10);
        assert_eq!(entries_on_disk, total_entries);
        let cd_size = read_u32(bytes, eocd + 12) as usize;
        let cd_offset = read_u32(bytes, eocd + 16) as usize;
        assert_eq!(cd_offset + cd_size, eocd);

        let mut out = BTreeMap::new();
        let mut cursor = cd_offset;
        for _ in 0..total_entries {
            assert_eq!(read_u32(bytes, cursor), 0x0201_4b50, "CD signature");
            let method = read_u16(bytes, cursor + 10);
            let crc32 = read_u32(bytes, cursor + 16);
            let comp_size = read_u32(bytes, cursor + 20) as usize;
            let uncomp_size = read_u32(bytes, cursor + 24) as usize;
            let name_len = read_u16(bytes, cursor + 28) as usize;
            let extra_len = read_u16(bytes, cursor + 30) as usize;
            let comment_len = read_u16(bytes, cursor + 32) as usize;
            let local_off = read_u32(bytes, cursor + 42) as usize;
            let name = std::str::from_utf8(&bytes[cursor + 46..cursor + 46 + name_len])
                .expect("utf8 filename")
                .to_string();
            cursor += 46 + name_len + extra_len + comment_len;

            // Verify Local File Header matches CD metadata.
            assert_eq!(read_u32(bytes, local_off), 0x0403_4b50, "LFH signature");
            let lfh_name_len = read_u16(bytes, local_off + 26) as usize;
            let lfh_extra_len = read_u16(bytes, local_off + 28) as usize;
            let data_start = local_off + 30 + lfh_name_len + lfh_extra_len;
            let comp_data = &bytes[data_start..data_start + comp_size];

            let raw = match method {
                0 => comp_data.to_vec(),
                8 => {
                    let mut dec = DeflateDecoder::new(comp_data);
                    let mut plain = Vec::new();
                    dec.read_to_end(&mut plain).expect("inflate entry");
                    plain
                }
                other => panic!("unexpected compression method {other}"),
            };
            assert_eq!(raw.len(), uncomp_size);
            let mut crc = Crc::new();
            crc.update(&raw);
            assert_eq!(crc.sum(), crc32, "CRC mismatch for {name}");

            out.insert(name, String::from_utf8(raw).expect("utf8 content"));
        }
        assert_eq!(cursor, eocd);
        out
    }

    #[test]
    fn normalize_path_handles_valid_and_rejects_traversal() {
        assert_eq!(normalize_path("src/main.rs").unwrap(), "src/main.rs");
        assert_eq!(normalize_path("./src//lib.rs").unwrap(), "src/lib.rs");
        assert_eq!(
            normalize_path(r"src\nested\app.ts").unwrap(),
            "src/nested/app.ts"
        );

        for bad in [
            "",
            "   ",
            ".",
            "./",
            "/etc/passwd",
            "\\windows\\system32",
            "../secret.txt",
            "src/../../secret.txt",
            "a/b/..",
            "C:\\foo\\bar.txt",
            "a\0b.txt",
        ] {
            assert!(
                normalize_path(bad).is_err(),
                "expected error for invalid path: {bad:?}"
            );
        }
    }

    #[test]
    fn normalize_dir_prefix_allows_root_and_rejects_traversal() {
        assert_eq!(normalize_dir_prefix(None).unwrap(), "");
        assert_eq!(normalize_dir_prefix(Some("")).unwrap(), "");
        assert_eq!(normalize_dir_prefix(Some(".")).unwrap(), "");
        assert_eq!(normalize_dir_prefix(Some("./src/")).unwrap(), "src");
        assert!(normalize_dir_prefix(Some("../up")).is_err());
        assert!(normalize_dir_prefix(Some("/abs")).is_err());
    }

    #[test]
    fn starter_templates_load_and_export_zip_roundtrip() {
        let templates = starter_templates();
        assert_eq!(templates.len(), 5);

        let mut vfs = VirtualFs::new();
        for tmpl in &templates {
            let info = vfs.load_template(&tmpl.id).expect("load template");
            assert_eq!(info.id, tmpl.id);
            assert_eq!(vfs.files().len(), tmpl.file_count);
            assert!(vfs.diff_all().is_empty());

            let zip = vfs.export_zip().expect("export zip");
            let decoded = decode_zip_and_verify(&zip);
            assert_eq!(
                &decoded,
                vfs.files(),
                "zip roundtrip mismatch for {}",
                tmpl.id
            );
        }

        // Also test empty file + UTF-8 path roundtrip in ZIP.
        vfs.write("empty.txt", String::new()).unwrap();
        vfs.write("docs/über.md", "héllo 🌍\n".repeat(20)).unwrap();
        let zip = vfs.export_zip().expect("export zip with unicode & empty");
        let decoded = decode_zip_and_verify(&zip);
        assert_eq!(&decoded, vfs.files());
    }

    #[test]
    fn diffs_and_snapshots_track_changes() {
        let mut vfs = VirtualFs::new();
        vfs.load_template("rust-mini").unwrap();
        let snap = vfs.snapshot();

        vfs.write(
            "src/main.rs",
            "fn main() { println!(\"changed\"); }\n".into(),
        )
        .unwrap();
        vfs.write("NEW.md", "new file\n".into()).unwrap();
        let diff = vfs.diff_all();
        assert!(diff.contains("--- a/src/main.rs"));
        assert!(diff.contains("+fn main() { println!(\"changed\"); }"));
        assert!(diff.contains("+++ b/NEW.md"));

        vfs.restore(snap);
        assert!(!vfs.exists("NEW.md").unwrap());
        assert!(vfs.diff_all().is_empty());
    }
}
