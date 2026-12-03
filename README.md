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

A small, fast, minimalist terminal coding agent built in **pure Rust** for **DeepSeek**, with first-class support for **OpenRouter**, other cloud providers, local models, and multi-agent / ACP workflows.

`tern` was created for and favors the DeepSeek API (prefix-cache-first architecture, `deepseek-flash` & `deepseek-v4-pro`, reasoning passback), while remaining capable of running against OpenRouter, OpenAI, Groq, xAI, Mistral, Together, Ollama, LM Studio, or any custom OpenAI-compatible endpoint — and integrating with ACP hosts and Claude/Agent skills.

Type `tern` in any repository and start working. Single native Rust binary, ~4 ms startup, ~9 MiB RSS, double-buffered coastal-tern TUI, parallel sub-agents, and transparent plain-file state.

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

Release binaries are SHA-256 verified from [GitHub Releases](https://github.com/DeadLaurin/tern/releases). Update anytime with `tern update` (existing Go `v0.8.x` installs upgrade seamlessly to Rust `v0.9.0+`) or remove with `tern uninstall`.

---

## Why Rust (`v0.9.0+`) vs. the Legacy Go Version (`v0.8.x`)

Starting with **`v0.9.0`**, `tern` is a **pure-Rust 18-crate Cargo workspace** on `main`. The previous Go implementation (`v0.8.1`) is preserved intact on the [`archive/go-legacy`](https://github.com/DeadLaurin/tern/tree/archive/go-legacy) branch. All existing configuration, credentials, trusted-workspace manifests, checkpoints, themes, and JSONL sessions remain **100% compatible** on disk.

### Measured Comparison (macOS arm64, stripped release builds, 40-run median)

| Metric | Go `v0.8.1` | Rust `v0.9.0` | Difference |
| --- | --- | --- | --- |
| `--version` startup | 6.02 ms (p95 24.83 ms) | **3.71 ms** (p95 3.99 ms) | **38% faster** · 6.2× tighter p95 |
| `--help` startup | 5.18 ms (p95 5.76 ms) | **3.81 ms** (p95 4.15 ms) | **26% faster** |
| `tern config` startup | 5.60 ms (p95 8.83 ms) | **4.11 ms** (p95 4.72 ms) | **27% faster** · 47% tighter p95 |
| `tern providers` startup | 5.21 ms (p95 8.17 ms) | **4.19 ms** (p95 4.88 ms) | **20% faster** · 40% tighter p95 |
| Peak RSS memory (`--help` / `config`) | 13.41 / 13.91 MiB | **8.43 / 9.38 MiB** | **33–37% lower memory**, zero GC pauses |
| Stripped release binary (`.tar.gz`) | **13.80 MiB** (5.20 MiB) | 17.99 MiB (7.68 MiB) | +4.2 MiB (bundled `rustls`, `ratatui`, `axum`, `ignore`, `similar`) |
| Architecture & test coverage | 17 Go packages · 543 tests | **18 Rust crates · 1,015 tests** | Stronger compile-time isolation & +87% test depth |

### Key Benefits & Differences

- **Faster startup & lower memory with zero GC pauses**: No garbage-collector stop-the-world jitter during fast token streaming, large diff rendering, or multi-agent execution, with ~35% lower resident memory and 20–38% faster CLI startup.
- **Double-buffered `ratatui` + `crossterm` TUI**: Replaces string-concatenated ANSI redraws with a cell-grid diff renderer — eliminating flicker while adding the coastal-tern color system (sky-cyan → ocean-teal → seafoam emblem gradient, multi-tone status bar, state-aware composer border), elevated corner-glow modals with full-screen backdrop scrims that never clip the right sidebar, windowed slash-command autocomplete with descriptions, and exact wrapped/multiline mouse click, drag-to-copy, right-click copy, and wheel scrolling.
- **Smoother coastal-tern Web UI (`tern serve`)**: Built on `axum` + `tokio` with `requestAnimationFrame`-coalesced 60fps streaming, sticky smart auto-scroll, one-click message/code copy, right-click copy menus, live multi-currency balance polling, and `@layer tern-tokens` CSS theming that matches the TUI token-for-token.
- **Native Rust file, search & diff engine**: Powered directly by `ignore` (ripgrep's `.gitignore`-aware walker), `globset`, `regex`, and `similar` — fast in-process search and unified diffs with strict `tern-safepath` containment and symlink guards.
- **Compile-time memory & concurrency safety**: Ownership, `Send`/`Sync`, and typed state machines eliminate entire classes of data races, nil dereferences, and lock-ordering bugs across the agent loop, parallel sub-agents, MCP clients, ACP server, and Web UI.
- **Strict workspace modularity**: Split into 18 focused crates (`tern-safepath`, `tern-permission`, `tern-provider`, `tern-tools`, `tern-agent`, `tern-subagent`, `tern-tui`, `tern-serve`, `tern-acp`, `tern-cli`, etc.) with clean dependency boundaries and fast incremental testing.
- **Trade-off**: Release binaries are ~4 MiB larger than the Go build (even with `lto = "thin"` and `strip = "symbols"`) because `rustls`, `ratatui`, `axum`, `ignore`, and `regex` are statically compiled in for zero runtime dependencies, and clean-from-scratch Rust builds take longer than Go builds.

---

## Quick Start

```sh
cd your-project
tern
```

On first launch, `tern` opens the TUI immediately and walks you through choosing a provider — recommending **DeepSeek** first while also offering **OpenRouter**, other cloud APIs, **Ollama**, **LM Studio**, and custom OpenAI-compatible servers. Credentials are saved per provider (`0600`). Every launch after that opens straight into your repo and automatically picks up `AGENTS.md`, `TERN.md`, and `.claude/skills` / `.agents/skills`.

Switch providers anytime with `/provider` in the TUI or via CLI flags:

```sh
tern providers
tern --provider openrouter --model anthropic/claude-sonnet-4
tern --local
```

Prefer non-interactive or scripted usage?

```sh
tern -p "summarize crates/tern-agent/src/agent.rs"
git diff | tern -p "review this diff for subtle bugs"
tern --json -p "find all TODOs"
tern --rpc
```

---

## Highlights

- **Minimal look, hidden depth** — Calm two-pane coastal-tern TUI (chat on the left, live inspector on the right with context & cache gauges, multi-currency balance, clickable GitHub/Cloudflare rows, sub-agent tabs, to-dos, drag-to-copy, and right-click copy). Collapses cleanly on narrow terminals, toggles with `Ctrl+B`, and respects `NO_COLOR`.
- **Prefix-cache first for DeepSeek V4** — Defaults to `deepseek-flash` (1M context, native vision) with `deepseek-v4-pro` one keypress away. Strictly append-only history, deterministic tool schemas, and multi-turn `reasoning_content` passback keep DeepSeek's automatic prefix cache warm.
- **Parallel sub-agents** — Delegates exploration, research, code review, or edits concurrently (`--max-agents`), with per-path write locks, live sidebar status, and one-click thread peeking.
- **Queueing & mid-turn steering** — Keep typing while `tern` works: press `Enter` to queue follow-ups, or `Ctrl+S` to steer the active turn mid-flight without losing context.
- **Instant undo without git** — Shadow-copy file checkpoints before every edit turn so `/undo`, `/rewind`, or `tern undo` cleanly roll back changes in any directory.
- **Extensible & transparent** — Plain JSONL sessions (`--continue`, `--resume`, `/sessions`, `/fork`, `/export`), on-demand skills, lifecycle hooks, MCP servers (stdio & HTTP), and folder-based extensions (`tern ext`, `/ext`, `/plugins`).

---

## CLI & Subcommands

| Command | Purpose |
| --- | --- |
| `tern` | Launch the interactive TUI in the current directory |
| `tern -p "..."` | Run a single non-interactive prompt (supports piped stdin) |
| `tern --continue` / `--resume <id>` | Continue the latest session or resume a specific one |
| `tern --json` / `--rpc` | Stream structured JSONL events or run as a JSON-RPC server |
| `tern --provider <name>` | Use DeepSeek, OpenRouter, OpenAI, Groq, xAI, Mistral, Together, Ollama, or LM Studio |
| `tern providers` | List built-in providers, env vars, default models, and API key status |
| `tern --local` | Connect to a local Ollama / OpenAI-compatible endpoint |
| `tern serve` | Start the coastal-tern web UI (`127.0.0.1:7433` by default, `--password`, `--bind`) |
| `tern acp` | Serve Agent Client Protocol (ACP) over stdio for ACP hosts with usage stats |
| `tern plugin` | List, scaffold (`new`), install, remove, or print the AI `guide` for plugins |
| `tern skill` | List, pull from GitHub/URL (`install`), or remove Claude / Agent Skills |
| `tern theme` | Manage your local CSS design system (`~/.config/tern/theme.css`) |
| `tern trust` / `tern untrust` | Manage workspace trust manifests for project MCP servers, hooks, and plugins |
| `tern doctor` | Check environment, API key status, toolchain (`rg`, `git`), and workspace |
| `tern stats` / `tern balance` | Show token usage, cache hit rate, estimated cost, or live provider balance |
| `tern config` | Inspect effective layered settings (API key always redacted) |
| `tern undo` / `tern log` | Restore edit checkpoints or inspect recent session activity |
| `tern policy` | Inspect active permission and deny rules |
| `tern version` | Print the current version and check for newer releases |
| `tern update` / `tern uninstall` | Self-update from GitHub Releases (with release notes) or cleanly uninstall |

---

## Keybindings & Slash Commands

| Shortcut / Command | What it does |
| --- | --- |
| `Ctrl+P` / `/model` | Switch model (`deepseek-flash`, `deepseek-v4-pro`) & reasoning level |
| `Shift+Tab` / `/effort` | Cycle reasoning effort (`none`, `low`, `high`, `max`) |
| `Ctrl+T` | Cycle thinking display (`collapsed` → `expanded` → `hidden`) |
| `Ctrl+S` / `/steer` | Steer an active turn mid-flight (or promote a queued message) |
| `Ctrl+Y` / `/yolo` | Toggle allow-all mode on/off (restores previous mode) |
| `Ctrl+B` | Toggle the right inspector sidebar |
| `Ctrl+O` / `/agents` | Inspect running and completed sub-agents and peek into threads |
| `Alt+C` / right-click / drag | Copy editor selection, draft prompt, or transcript entry |
| `↑` / `↓` & `Ctrl+R` | Persistent shell-style input history & reverse search |
| `Ctrl+G` | Compose a longer prompt in `$EDITOR` |
| `Ctrl+C` | Copy active selection, or cancel the active turn (twice to quit) |
| `/gh` · `/cf` · `/git` | GitHub PR/CI/issues/releases, Cloudflare Pages/Workers, and interactive Git panel |
| `/balance` · `/stats` | Live multi-currency balance readout and usage/cache dashboard |
| `/sessions` | Browse, search, resume, fork, rename, or delete sessions |
| `/undo` · `/rewind` | Restore files to any earlier edit turn |
| `/skills` · `/plugins` · `/mcp` | Inspect loaded skills, plugins, and connected MCP servers |
| `/compact` · `/plan` | Compact context manually or switch to read-only plan mode |
| `/changelog` · `/version` · `/help` | Show What's New modal, version/update status, or command browser |

---

## Configuration & Files

Configuration merges in order: `defaults < global < project < env < flags`.

- **Global config**: `~/.config/tern/config.toml` (or `%APPDATA%\tern` on Windows)
- **Project overrides**: `./.tern/config.toml`
- **Workspace trust store**: `~/.config/tern/trusted_workspaces.json`
- **Pricing table**: `~/.config/tern/pricing.toml` (editable off-peak / peak UTC rates)
- **Extensions, skills, MCP, hooks**: `~/.config/tern/` or `./.tern/` (`extensions/`, `skills/`, `mcp.toml`, `hooks.toml`)
- **Sessions**: `~/.local/share/tern/sessions/` (append-only JSONL, including child sub-agent transcripts)

---

## Safety

By default `tern` runs in `ask` mode, shows unified diffs before applying edits, gates project-local MCP servers/hooks/plugins on an out-of-repo SHA-256 trust store (`tern trust`), and enforces built-in POSIX shell parser deny rules against destructive commands (`rm -rf` on `/` or `~`, raw device writes, etc.) and sensitive paths (`~/.ssh`, credentials). Web pages, MCP outputs, and sub-agent reports are treated as untrusted data and can never escalate permissions.

---

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --no-deps -- -D warnings
cargo test --workspace
cargo build --release --bin tern
```

Looking for the archived Go implementation (`v0.8.1`)? See the [`archive/go-legacy`](https://github.com/DeadLaurin/tern/tree/archive/go-legacy) branch.

## License

[MIT](LICENSE)
