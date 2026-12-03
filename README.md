```text
▄▄▄▄                                 ▄
 ▀████▄                           ▄███
   ▀██████▄                    ▄█████
     ▀▀██████▄▄▄            ▄▄█████▀
       ▀▀████████▄      ▄▄███████▀
          ▀████████▄ ▄▄██████▀▀
            ███████████████▀
             ▀███████████████▄▄
      ██████████████████████▀▀▀█▄▄
       ██████▀▀▀▀████▀▀▀▀▀
```

<p align="left">
  <img src="assets/icon.svg" alt="tern" width="56" height="56" />
</p>

# tern

A fast, minimalist terminal coding agent written in **pure Rust**, crafted for **DeepSeek** with first-class support for **OpenRouter**, major cloud providers, local models, and multi-agent / ACP workflows.

**`v0.9.0`** · **Pure Rust** · **~3.7 ms startup** · **~8.4 MiB RAM** · **1,015 tests** · **MIT**

Type `tern` in any repo and get straight to work — single native binary, zero garbage-collection pauses, calm two-pane coastal-tern TUI, parallel sub-agents, and plain-file state.

Website & installer: **[tern.disgusting.work](https://tern.disgusting.work)**

---

## Install

**macOS & Linux**

```sh
curl -fsSL https://tern.disgusting.work/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://tern.disgusting.work/install.ps1 | iex
```

**From source (Rust 1.85+ / Edition 2024)**

```sh
git clone https://github.com/DeadLaurin/tern.git
cd tern && cargo install --path crates/tern-cli
```

Release binaries are SHA-256 verified from [GitHub Releases](https://github.com/DeadLaurin/tern/releases).
Update anytime with `tern update` (Go `v0.8.x` installs upgrade seamlessly to Rust `v0.9.0+`) or remove with `tern uninstall`.

---

## Faster & Cleaner in Pure Rust (`v0.9.0+`)

In **`v0.9.0`**, `tern` graduated from Go to a **pure-Rust 18-crate workspace** on `main`.
The legacy Go implementation (`v0.8.1`) is preserved on [`archive/go-legacy`](https://github.com/DeadLaurin/tern/tree/archive/go-legacy). Every existing config, credential file, session, checkpoint, trust manifest, and `theme.css` continues to work unchanged.

### Measured Speedups vs. Go `v0.8.1`

*Apple Silicon (`darwin/arm64`), stripped release builds, 40-run median:*

| Metric | Go `v0.8.1` | Rust `v0.9.0` | Improvement |
| --- | ---: | ---: | --- |
| `tern --version` | 6.02 ms *(p95 24.83 ms)* | **3.71 ms** *(p95 3.99 ms)* | **38% faster** · 6.2× tighter p95 |
| `tern --help` | 5.18 ms *(p95 5.76 ms)* | **3.81 ms** *(p95 4.15 ms)* | **26% faster** |
| `tern config` | 5.60 ms *(p95 8.83 ms)* | **4.11 ms** *(p95 4.72 ms)* | **27% faster** · 47% tighter p95 |
| `tern policy` | 5.53 ms *(p95 7.27 ms)* | **4.13 ms** *(p95 4.65 ms)* | **25% faster** · 36% tighter p95 |
| `tern providers` | 5.21 ms *(p95 8.17 ms)* | **4.19 ms** *(p95 4.88 ms)* | **20% faster** · 40% tighter p95 |
| Peak memory (RSS) | 13.41 – 13.91 MiB | **8.43 – 9.38 MiB** | **33–37% less RAM** · zero GC pauses |
| Automated test suite | 543 tests *(17 pkgs)* | **1,015 tests** *(18 crates)* | **+87% coverage** |
| Stripped binary (`.tar.gz`) | **13.80 MiB** *(5.20 MiB)* | 17.99 MiB *(7.68 MiB)* | +4.2 MiB *(bundled `rustls`, `ratatui`, `axum`, `ignore`)* |

### What Improved

- **Snappier everywhere, zero GC jitter** — 20–38% faster CLI startup, up to 6× tighter tail latency, ~35% lower resident memory, and deterministic latency during fast streaming and parallel sub-agent runs.
- **Flicker-free coastal-tern TUI (`ratatui` + `crossterm`)** — Double-buffered cell-grid renderer with a sky-cyan → teal → seafoam emblem gradient, elevated modals with dimmed backdrop scrims and subtle corner glow (never clipping the right sidebar), windowed `/` command autocomplete with descriptions, wrapped Markdown `/changelog` with hairline scrollbar, and exact wrapped/multiline mouse drag-to-copy and right-click copy.
- **60fps coastal-tern Web UI (`tern serve`)** — Built on `axum` + `tokio` with `requestAnimationFrame`-coalesced streaming, sticky smart auto-scroll, one-click & right-click copy, live multi-currency balance polling, and full token-for-token `theme.css` parity with the TUI.
- **Native Rust search & diff engine** — Uses `ignore` (ripgrep's `.gitignore`-aware walker), `globset`, `regex`, and `similar` in-process, guarded by `tern-safepath` containment and symlink checks.
- **Compile-time concurrency & safety** — Ownership, `Send`/`Sync`, and typed state machines eliminate data races and lock-ordering bugs across the agent loop, sub-agents, MCP clients, ACP server, and Web UI.

> **Honest trade-off:** The stripped release binary is ~4 MiB larger than the Go build (with `lto = "thin"` and `strip = "symbols"`) because `rustls`, `ratatui`, `axum`, `ignore`, and `regex` are compiled statically into one self-contained binary with zero runtime dependencies.

---

## Quick Start

```sh
cd your-project
tern
```

On first launch, `tern` opens straight into the TUI and walks you through picking a provider — recommending **DeepSeek** first while supporting **OpenRouter**, OpenAI, Groq, xAI, Mistral, Together, **Ollama**, **LM Studio**, and custom OpenAI-compatible servers. Credentials are stored per provider (`0600`), and `AGENTS.md`, `TERN.md`, and `.claude/skills` / `.agents/skills` are picked up automatically.

Switch providers anytime via `/provider` or CLI flags:

```sh
tern providers
tern --provider openrouter --model anthropic/claude-sonnet-4
tern --local
```

Non-interactive & scripted workflows:

```sh
tern -p "summarize crates/tern-agent/src/agent.rs"
git diff | tern -p "review this diff for subtle bugs"
tern --json -p "find all TODOs"
tern --rpc
```

---

## Highlights

- **DeepSeek-first prefix caching** — Defaults to `deepseek-flash` (1M context, vision) with `deepseek-v4-pro` one keypress away. Append-only history, deterministic tool schemas, and `reasoning_content` passback keep automatic prefix caching warm.
- **Calm two-pane TUI** — Chat on the left; live inspector on the right with context & cache gauges, auto-polled multi-currency balance, clickable GitHub/Cloudflare status, sub-agent tabs, and to-dos (`Ctrl+B` toggles; respects `NO_COLOR`).
- **Parallel sub-agents** — Delegate exploration, research, review, or edits concurrently (`--max-agents`) with per-path write locks and live thread peeking (`Ctrl+O`).
- **Queueing & mid-turn steering** — Press `Enter` while a turn runs to queue follow-ups, or `Ctrl+S` to steer mid-flight without losing context.
- **Instant undo without git** — Shadow-copy file checkpoints before every edit turn so `/undo`, `/rewind`, or `tern undo` cleanly restore any directory.
- **Transparent & extensible** — Append-only JSONL sessions (`/sessions`, `/fork`, `/export`), skills, lifecycle hooks, MCP servers (stdio & HTTP), and plugins (`/plugins`, `/ext`).

---

## CLI Commands

| Command | Purpose |
| --- | --- |
| `tern` | Launch the interactive TUI in the current directory |
| `tern -p "..."` | Run a single non-interactive prompt (supports piped stdin) |
| `tern --continue` / `--resume <id>` | Continue the latest session or resume a specific one |
| `tern --json` / `--rpc` | Stream structured JSONL events or run as a JSON-RPC server |
| `tern providers` / `--provider <name>` | List or select DeepSeek, OpenRouter, OpenAI, Groq, xAI, Ollama, LM Studio, etc. |
| `tern --local` | Connect to a local Ollama / OpenAI-compatible server |
| `tern serve` | Start the coastal-tern web UI (`127.0.0.1:7433` default, `--password`, `--bind`) |
| `tern acp` | Serve Agent Client Protocol (ACP) over stdio for editor hosts |
| `tern plugin` / `tern skill` | Scaffold, install, list, or remove plugins and Claude / Agent Skills |
| `tern theme` | Manage your local CSS design system (`~/.config/tern/theme.css`) |
| `tern trust` / `tern untrust` | Trust or revoke workspace manifests for project MCP servers, hooks, and plugins |
| `tern stats` / `tern balance` | Inspect token usage, cache hit rate, estimated cost, or live provider balance |
| `tern config` / `tern policy` / `tern doctor` | Inspect layered config (redacted), permission rules, or environment health |
| `tern undo` / `tern log` | Restore edit checkpoints or view recent session activity |
| `tern version` / `tern update` / `tern uninstall` | Check version, self-update (SHA-256 verified), or cleanly uninstall |

---

## Keybindings & Slash Commands

| Shortcut / Command | What it does |
| --- | --- |
| `Ctrl+P` / `/model` | Switch model (`deepseek-flash`, `deepseek-v4-pro`) & reasoning level |
| `Shift+Tab` / `/effort` | Cycle reasoning effort (`none`, `low`, `high`, `max`) |
| `Ctrl+T` | Cycle thinking display (`collapsed` → `expanded` → `hidden`) |
| `Ctrl+S` / `/steer` | Steer an active turn mid-flight or promote a queued message |
| `Ctrl+Y` / `/yolo` | Toggle allow-all mode (restores previous mode on toggle off) |
| `Ctrl+B` | Toggle the right inspector sidebar |
| `Ctrl+O` / `/agents` | Inspect sub-agents and peek into live threads |
| `Alt+C` / drag / right-click | Copy editor selection, draft prompt, or transcript entry |
| `↑` / `↓` & `Ctrl+R` | Persistent shell-style input history & reverse search |
| `Ctrl+G` | Compose a longer prompt in `$EDITOR` |
| `Ctrl+C` | Copy active selection, or cancel the current turn (twice to quit) |
| `/gh` · `/cf` · `/git` | GitHub PR/CI/issues/releases, Cloudflare Pages/Workers, and interactive Git panel |
| `/balance` · `/stats` | Live multi-currency balance readout and usage/cache dashboard |
| `/sessions` · `/undo` · `/rewind` | Switch/fork sessions or restore earlier file checkpoints |
| `/skills` · `/plugins` · `/mcp` | Inspect loaded skills, plugins, and connected MCP servers |
| `/compact` · `/plan` | Compact context manually or switch to read-only plan mode |
| `/changelog` · `/version` · `/help` | Open What's New modal, version info, or command browser |

---

## Configuration & Safety

Configuration merges in order: **`defaults < global < project < env < flags`**.

- **Global config & pricing**: `~/.config/tern/config.toml`, `pricing.toml` (`%APPDATA%\tern` on Windows)
- **Project overrides**: `./.tern/config.toml`
- **Trust store**: `~/.config/tern/trusted_workspaces.json` (out-of-repo SHA-256 manifest gating project MCP, hooks, and plugins)
- **Sessions**: `~/.local/share/tern/sessions/` (append-only JSONL, including sub-agent transcripts)

By default `tern` runs in `ask` mode, shows unified diffs before editing, and enforces built-in POSIX shell parser deny rules against destructive commands and sensitive paths (`~/.ssh`, credentials). Web pages, MCP outputs, and sub-agent reports are treated as untrusted data and can never escalate permissions.

---

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --no-deps -- -D clippy::correctness
cargo test --workspace
cargo build --release --bin tern
```

Looking for the archived Go codebase (`v0.8.1`)? See the [`archive/go-legacy`](https://github.com/DeadLaurin/tern/tree/archive/go-legacy) branch.

## License

[MIT](LICENSE)
