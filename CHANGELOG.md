# Changelog

All notable changes to tern are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and tern adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [v1.0.1] - 2026-12-14

### Fixed

- **Windows TUI Keyboard Input (`tern-tui`)**:
  - Ignored `crossterm` `KeyEventKind::Release` events in `App::handle_key` so Windows terminals no longer fire every keystroke twice (fixing doubled characters, `/` turning into `//`, arrow keys skipping every other item, and `Ctrl+P` / `Ctrl+B` / `Ctrl+Y` / `Ctrl+C` shortcuts toggling twice or immediately cancelling on key release).
  - Normalized Windows `AltGr` (`CONTROL | ALT`) printable characters so `@`, `\`, `{`, `}`, `[`, `]`, `|`, `~`, and `€` type normally on German and other European keyboard layouts instead of being swallowed as control shortcuts.
  - Lowercased ASCII letters when `CONTROL` or `ALT` is held so `Ctrl+*` shortcuts (including `Ctrl+P` with Caps Lock on and `Ctrl+Shift+Y` yank) work reliably on Windows.

## [v1.0.0] - 2026-12-06

`tern` reaches **v1.0.0** — a major milestone combining a **32% smaller single native Rust binary** (`12.2 MiB`), **O(1) cached TUI streaming**, a **visual 3-tab `/stats` analytics dashboard**, **categorized multi-provider support with native Anthropic Claude**, **multi-account automatic rate-limit failover**, **built-in Whisper voice input**, **enriched T3 Code ACP integration**, **direct sub-agent steering & git worktree isolation**, **shell completions**, and a comprehensive **18-crate security & reliability audit** (`1,303` passing tests, `0` clippy warnings under `-D warnings`).

### Added

- **Visual 3-Tab `/stats` Dashboard — Session & Entire Environment (`tern-session`, `tern-serve`, `tern-tui`, `tern-cli`, `tern-acp`)**:
  - **Environment-wide analytics (`tern-session`)**: 14-day zero-filled UTC daily token/cost timeseries, per-provider attribution (`SessionMeta.provider` + `infer_provider_from_model`), top 12 tools with error rates, total sub-agent counts, and estimated prompt-cache savings (`estimated_cache_savings_usd`).
  - **Web UI SVG `/stats` (`GET /api/stats/full`)**: wide 3-tab dashboard with zero external JS/chart dependencies (pure inline SVG, dark & light themes):
    1. *This Session*: KPI cards, SVG cache-hit ring, per-tool bars with error badges, and per-subagent cost/token bars.
    2. *Entire Environment*: hero KPIs, 14-day stacked prompt/cached/completion SVG bar chart with hover tooltips (plus clean zero-activity empty state), provider breakdown, model bars, and top tools.
    3. *Providers & Accounts*: per-provider spend/usage, masked API account status, cooldown indicators, and auto-failover controls.
  - **TUI `/stats` (`StatsModal`)**: interactive 3-tab terminal dashboard (`Tab`/`←`/`→`/`1`–`3`) with 14-day Unicode sparkline (`▁▂▃▄▅▆▇█`), bar charts, and live scrolling.
  - **CLI `tern stats`**: expanded terminal dashboard with 14-day sparkline, By Provider, Top Tools, Cache Savings, Models, Recent Sessions, and rich `--json`.
- **Categorized Providers + Native Anthropic Claude Messages API (`tern-config`, `tern-provider`, `tern-serve`, `tern-tui`, `tern-cli`)**:
  - Grouped all providers cleanly into **API Providers** (`deepseek`, `openrouter`, `openai`, `claude` / alias `anthropic`, `gemini`, `xai`, `groq`, `mistral`, `together`) and **Local LLMs & Custom** (`ollama`, `lmstudio`, custom OpenAI-compatible).
  - Added native **`AnthropicClient`** (`/v1/messages` SSE streaming, `tool_use` JSON deltas, extended thinking deltas, `cache_control: ephemeral` on system prompt & last tool, accurate Anthropic prompt/cache token accounting, and cancel-aware retries).
  - Upgraded `/models` across both TUI and Web UI to build full provider-scoped catalogs and fetch live `GET /models` for OpenAI-compatible endpoints (OpenRouter `:free`, OpenAI, Gemini, xAI, Ollama, LM Studio, DeepSeek), added `/models` alias for `/model`, and fixed `r` in TUI `/models` to refresh in place.
  - Added one-click **Provider Logout** across Web UI (`POST /api/provider/logout`), TUI (`/logout [provider]` and `x`/`Ctrl+X` inside `/provider` with a visible in-modal notice), and CLI (`tern providers logout <provider> [--account <id>]`).
- **Multi-Account Pools & Automatic Usage-Limit Failover (`tern-config`, `tern-provider`, `tern-serve`, `tern-tui`, `tern-cli`)**:
  - Added atomic `0600` multi-account store (`~/.config/tern/accounts.toml`) supporting multiple labeled API keys per provider with priority ordering, masked display (`••••1234`), persisted cooldown timestamps, and per-provider `auto_failover` toggles.
  - Added **`FailoverProvider`** (`tern-provider`): automatically puts an account into cooldown (honoring `Retry-After` when provided) and seamlessly fails over to the next healthy account on HTTP `429`/`529` or quota/rate-limit errors — with `max_retries(0)` per candidate in multi-account pools for instant (<100 ms) takeover.
  - Managed everywhere via Web UI (**Accounts & Failover** modal, `/accounts`, `/api/accounts*`), TUI (`/accounts` interactive `AccountsModal` with `←`/`→`/`Tab` provider switcher), and CLI (`tern accounts [list|add|logout|use|failover|reset-cooldown|remove]`).
- **Built-In Whisper Voice Input for `tern serve` (`tern-serve`)**:
  - Added **`POST /api/transcribe`** (10 MiB limit, pure-Rust RFC 7578 multipart builder) supporting **Groq Whisper** (`GROQ_API_KEY` → `whisper-large-v3-turbo`), **OpenAI Whisper** (`OPENAI_API_KEY` → `whisper-1`), and custom/local Whisper servers (`TERN_STT_URL`).
  - Eliminates the browser `"Voice input: network"` error in Brave, Arc, Firefox, Electron/T3 Code Preview, and LAN HTTP tabs by automatically recording with `MediaRecorder` when Whisper STT is configured, with clean single-flight guards, reliable microphone track teardown, and helpful guidance when falling back to browser `SpeechRecognition`.
- **Direct Sub-Agent Steering & Detached Git Worktree Isolation (`tern-subagent`, `tern-tui`, `tern-serve`)**:
  - Added `SteeringQueue`, `Manager::steer(agent_id, message)`, `POST /api/subagents/steer`, and direct composer steering while viewing any active sub-agent tab in both TUI and Web UI (`Esc` returns to `Main`).
  - Added `isolation: "worktree"` to `task` sub-agents for detached git worktrees with RAII `Drop` cleanup, automatic dirty-worktree retention, and per-path write locking.
- **Interactive TUI & Web UI Productivity Upgrades (`tern-tui`, `tern-serve`)**:
  - **Delete All Sessions** in `/sessions`: press **`D`** (Shift+D, two-step `y/n` confirmation) or run `/sessions clear` / `/sessions delete-all` in TUI (matching Web UI's `Clear all` button).
  - **Turn-Level Edit & Fork**: press **`e`** in TUI `/rewind` or hover **`✎ Edit & fork`** on user turns in Web UI (touch-visible on mobile) to restore files to that checkpoint, fork the conversation, and prefill the exact prompt.
  - **Interactive `/jobs`, `/memory`, and syntax-colored `/diff`** modals in TUI, plus syntax-colored diffs (`renderColoredDiff`) in Web UI.
- **Optimized T3 Code / ACP Integration & Playbook (`tern-acp`, `tern-cli`, `docs/USE_CASES.md`)**:
  - Enriched ACP `session/stats` with `provider`, `model`, live `sessionBreakdown`, and full environment analytics (`EstimatedCacheSavingsUSD`, `Daily`, `Providers`, `TopTools`, per-session `Provider`) while preserving 100% backward-compatible Go field names.
  - Wired active provider model catalogs into `tern acp` (`available_catalogs_with`) without leaking DeepSeek pricing models into non-DeepSeek providers.
  - Added comprehensive [docs/USE_CASES.md](docs/USE_CASES.md) covering T3 Code ACP + live stats integration, TUI workflows, `tern serve` + Whisper voice STT, multi-account failover, headless/CI pipes, and shell completions.
- **Shell Completions & Packaging (`tern-cli`, `Cargo.toml`, `.github/workflows/ci.yml`)**:
  - Added `tern completions <bash|zsh|fish|powershell>` (alias `tern completion`).
  - Added `[package.metadata.binstall]` for `cargo-binstall`.

### Performance & Architecture

- **32.2% Smaller Release Binary (`17.99 MiB` → `12.21 MiB`, `-5.78 MiB`)**: trimmed unused `tokio` features (replaced `full` with exact needed features) and tuned `[profile.release]` (`codegen-units = 1`, `panic = "abort"`, `lto = "thin"`, `strip = "symbols"`).
- **O(1) TUI Transcript Rendering & Event-Loop Coalescing (`tern-tui`)**: added `TranscriptCache` with content-hashed `EntryKey` caching finalized entries so streaming only re-renders the active tail, plus 64-message `try_recv()` delta coalescing before redraw.
- **~3.5× Faster Nested `.gitignore` Repo Indexing (`tern-context`)**: upgraded `repomap.rs` to `ignore::WalkBuilder` with incremental nested `.gitignore`, `.git/info/exclude`, and global gitignore support (`3–4 ms` → `1.0 ms` on 209 files).
- **Decomposed `tern-tui/src/app.rs`**: split the 8,991-line monolith into 5 focused modules under `crates/tern-tui/src/app/` (`mod.rs`, `commands_exec.rs`, `render.rs`, `subagents.rs`, `tests.rs`).
- **Strict Zero-Warning CI Gate**: fixed all 28 clippy warnings across the workspace (`0` remaining) and upgraded `.github/workflows/ci.yml` to enforce `cargo clippy --workspace --all-targets --no-deps -- -D warnings`.

### Security & Reliability (Pre-v1.0 Full 18-Crate Audit)

- **Permission & Shell Parser Hardening (`tern-permission`)**:
  - Blocked `git grep -O` / `--open-files-in-pager` and `--pager` from the read-only git allowlist (closing a command-execution bypass in Plan/Ask modes).
  - Recursively inspect nested `$(...)` and backtick command substitutions inside `${...}` and `$((...))`.
  - Added `accounts.toml`, `**/.git/hooks/**`, and `**/.git/config` to `DEFAULT_DENY_WRITE_PATHS` and enforced protected write-path checks on bash output redirections even in Yolo mode.
- **SSRF, Workspace Trust & LSP Containment (`tern-web`, `tern-config`, `tern-tools`)**:
  - Canonicalized trailing-dot hostnames (`http://example.com./`) and pinned both raw and stripped host keys in `tern-web` so DNS-rebinding SSRF cannot bypass pinning.
  - Added `"extensions"` to `MANIFEST_DIRS` in `tern-config/src/trust.rs` so `.tern/extensions/*` changes invalidate workspace trust.
  - Enforced `tern-safepath` workspace containment and a 16 MiB `Content-Length` cap in `LspManager` (`tern-tools`).
  - Redacted secrets in `Debug` impls of `ProviderAccount`, `AccountStore`, and `Credentials`.
- **Crash, Data Integrity & Concurrency Fixes**:
  - Fixed startup-aborting UTF-8 byte-slice panic on unquoted non-ASCII frontmatter scalars (`Résumé`, `Über uns`) in `tern-context/src/frontmatter.rs`, multi-byte UTF-8 `.git/HEAD` panic in `tern doctor`, and zero-width infinite loop in `tern-tui/src/util.rs::wrap_plain`.
  - Added chained TUI panic hook disabling mouse capture & bracketed paste on panic; added RAII `TurnGuard` in `tern-serve`, RAII `PendingGuard` & `Worktree::Drop` + `notify_waiters()` + `PARENT_CONTEXT` depth/provenance in `tern-subagent`, and `in_turn` cleanup on session append error in `tern-agent`.
  - Stopped `edit`/`multi_edit` from silently corrupting non-UTF-8 files with `U+FFFD`; enabled `.gitignore` honoring in `grep`/`glob` (no longer scanning `target/`) with a 50k candidate cap.
  - Hardened `tern-provider`: cancel-aware HTTP `send()` & error-body reads, relative SSE line-length bounds, strict URL host check in `is_anthropic_endpoint`, `FailoverProvider` strictly gated on quota/rate-limit errors with `Retry-After` propagation, and `AnthropicClient` emitting empty `tool_result` blocks cleanly.
  - Hardened `tern-serve` & `tern-acp`: validated `/api/transcribe?lang=` against CRLF injection, validated `TERN_STT_URL` scheme, scoped CSRF `audio/*` strictly to `POST /api/transcribe`, cleared stale `config.api_key` on logout/account delete, fixed Web UI Escape in slash autocomplete cancelling active turns, cleared client state on logout/401, added `modalGen` stale-fetch guards, bounded ACP stdin framing (16 MiB) with non-UTF-8 recovery, and cancelled ACP reader on broken stdout.

## [v0.9.4] - 2026-12-05

### Added
- **LSP Diagnostics Tool & Auto-Diagnostics (`tern-tools`, `tern-agent`, `tern-subagent`, `tern-cli`)**:
  - Added a zero-dependency JSON-RPC-over-stdio `LspManager` and read-only `lsp` tool (`diagnostics`, `definition`, `references`, `hover`, `status`) with automatic server detection for Rust (`rust-analyzer`), TypeScript/JavaScript (`typescript-language-server`), Python (`pyright-langserver`/`ruff`), and Go (`gopls`).
  - `write`, `edit`, and `multi_edit` automatically append `[LSP diagnostics]` after successful mutations when a language server is installed; `tern doctor` reports detected LSP servers.
- **OS-Level `bash` Sandboxing & Hidden "Super Yolo" (`tern-tools`, `tern-config`, `tern-permission`, `tern-agent`, `tern-subagent`, `tern-tui`, `tern-serve`, `tern-cli`)**:
  - Enabled workspace-scoped OS sandboxing by default (`config.sandbox = true`, untrusted project configs cannot disable it) using macOS `sandbox-exec` (Seatbelt) and Linux `bwrap`, inherited by sub-agents and reported in `tern doctor` & `/ext`.
  - Added hidden `/super-yolo` (TUI & Web UI, omitted from `/help` and completion menus) and hidden `--super-yolo` CLI flag to disable OS sandboxing and built-in default deny rules when explicitly requested, displaying a prominent `SUPER YOLO !!` status badge.
- **Persistent Project Memory (`tern-context`, `tern-agent`, `tern-tui`, `tern-serve`, `tern-cli`)**:
  - Added transparent Markdown memory storage in `.tern/memory/*.md` (project) and `<config>/memory/*.md` (global), injected once on turn 1 via `<project-memory>` and managed via `/memory` (TUI & Web UI), `GET/POST /api/memory`, `POST /api/memory/delete`, and `tern memory [list|show|add|rm]`.
- **Full-Text Session Search (`tern-session`, `tern-tui`, `tern-serve`, `tern-cli`)**:
  - Added `Store::search` across session names and replayed transcripts with contextual snippets and match counts, exposed via `/sessions search <query>` (TUI), live debounced search in the Web UI `/sessions` modal (`GET /api/sessions/search`), and `tern sessions search <query>` (CLI).
- **Background Shell Jobs Panel (`tern-tools`, `tern-tui`, `tern-serve`)**:
  - Added `JobManager::{list_snapshots, snapshot, kill_job}` and a live clickable `SHELL JOBS` sidebar section + inspector + kill controls in both TUI (`/jobs [kill <id>]`) and Web UI (`GET /api/jobs`, `POST /api/jobs/kill`).
- **Budget Alerts & Per-Tool / Per-Subagent Cost Breakdown (`tern-config`, `tern-session`, `tern-agent`, `tern-tui`, `tern-serve`)**:
  - Added `budget_warn_ratio` (default `0.8`), live `budget_ratio`/`budget_limit_usd` on `Usage` events with warning pills in the TUI & Web UI status bars, and `session_breakdown` per-tool call/error and per-subagent token/cost tables in `/stats` and `GET /api/breakdown`.
- **Quick Wins Across TUI & Web UI**:
  - **TUI `@file` fuzzy picker & image attachments**: `@path` fuzzy completion backed by the workspace index, plus `/attach <path>` and pasted image-path detection encoded as base64 data URLs for multimodal turns.
  - **Symbol maps in `<repo-map>`**: enabled `include_symbols: true` in `build_initial_context` so source declarations are injected once on turn 1.
  - **Cached 24h background update check banner**: non-blocking release check rendered under the TUI and Web UI logos when a newer release is available.
  - **Interactive `/ext` & `/diff` views** across TUI and Web UI.
  - **Web UI Voice Input**: push-to-talk / toggle microphone button (`SpeechRecognition` / `webkitSpeechRecognition`) in the `tern serve` composer.

## [v0.9.3] - 2026-12-04

### Added
- **Dedicated Sub-Agent Windows & Tabs in TUI (`tern-tui`)**:
  - Clicking any sub-agent row (or its expanded step rows) in the right sidebar—or pressing `Enter` in `/agents` (`Ctrl+O`) or running `/agents <id>`—now opens that sub-agent in a non-blocking window tab alongside `Main` instead of a centered blocking modal.
  - Switch freely between `Main` and open sub-agent windows via the clickable tab bar (`Main`, `[icon label ×]`), the clickable `← Main` action bar, sidebar clicks, or keyboard shortcuts (`Esc` / `Alt+Left` / `Alt+1` to return to `Main`, `Alt+2..9` to switch tabs, `Ctrl+W` to close the active tab when empty, `Ctrl+T` or `[▸ thought]` to toggle thought blocks).
  - Loads live persisted child-session transcripts (`user`, collapsible `thought`, tool call cards with argument summaries, tool output snippets, and Markdown assistant responses) with smooth scrolling, right-click copy, token/cost/step/elapsed readouts, and automatic return to `Main` when submitting a new prompt.
  - Replaced fragile substring hit-testing in the sidebar with exact row-to-target rendering (`sidebar::render_with_targets`) and highlighted the currently viewed sub-agent with a `▸` marker.
- **Live SSE Sub-Agent Streaming & Pop-Out Windows in Web UI (`tern serve`)**:
  - Wired `Server::subagent_event_handler` through `tern-cli` into `Runtime` so sub-agent start/step/delta/end events push over SSE (`subagent_event`) in real time to update the sidebar, tab bar, and open sub-agent transcripts immediately.
  - Upgraded `#subagentView` with zero-flicker transcript fingerprinting and scroll-position preservation, a sticky header with `← Main`, token/cost/step metrics, collapsible thought toggle (`▸ Thought` / `Ctrl+T`), styled tool cards, live running status banner, keyboard navigation (`Esc`, `Alt+Left`, `Alt+1..9`), auto-return to `Main` on message submit, and a `↗ Window` button that opens the sub-agent in a separate browser window (`?agent=<id>`).

### Fixed
- **Real sub-agent cancellation in TUI**: wired `App::set_subagent_canceller` in `tern_tui::run` to `tern_subagent::Manager::cancel_one` and `cancel_all`, so cancelling a sub-agent from its window header or `/agents` actually stops the running task rather than only updating local UI state.
- **Clippy cleanup**: factored `PermissionChangeHook` in `tern-acp` and `SidebarRender` in `tern-tui` to eliminate `clippy::type_complexity` warnings.

## [v0.9.2] - 2026-12-04

### Fixed
- **YOLO mode no longer prompts for permission across TUI, Web UI, ACP, or sub-agents**:
  - Synced `subagent_manager` permissions when toggling or changing permission mode in TUI (`Ctrl+Y`, `/yolo`, `/mode yolo`, status bar click) and ACP (`session/set_mode`), and promoted `WebPolicy::Ask` to `WebPolicy::Allow` on read-only web sub-agents (`research`) when the parent is in YOLO mode (`WebPolicy::Deny` remains denied).
  - Read live permissions per tool call inside `Agent::execute_tool_batch` so toggling YOLO mid-batch applies immediately to remaining calls.
  - Allowed toggling YOLO (`Ctrl+Y` in TUI, `POST /api/permission` / `POST /api/mode` in `tern serve`, and `session/set_mode` in ACP) during active turns and while approval prompts are waiting, immediately auto-approving any visible, queued, or in-flight approval requests (and fixed TUI `resolve_approval` `AllowAlways` queue draining & empty-queue status).

### Changed
- **Steer by default while running, hold modifier to queue (TUI & Web UI)**:
  - Pressing `Enter` while a turn is running now steers immediately by default across both the TUI and `tern serve` Web UI (slash commands still run locally, and Web UI messages with image attachments still queue so images are preserved).
  - Hold `Ctrl+Enter` / `Cmd+Enter` (plus `Alt+Q` in TUI, `Alt+Enter` or `+ queue` / modifier-click in Web UI, or `/queue <text>`) to queue a message behind the active turn.
  - Pressing `Ctrl+S` / `Alt+S` (or bare `/steer`) with an empty composer now promotes and steers the first queued message in TUI (matching `tern serve`), or starts it when idle.

## [v0.9.1] - 2026-12-03

### Fixed
- **Native Windows & cross-platform self-update (`tern update`)**: replaced external `unzip` and `tar` shell-outs in `crates/tern-cli/src/update.rs` with built-in pure-Rust `.zip` (Store + Deflate + CRC-32 verification + Data Descriptor support) and `.tar.gz` extractors using `flate2`, eliminating `unzip is required to install this release: program not found` on Windows.
- **Windows in-place binary replacement**: `install_binary` now moves a running `tern.exe` aside to `.old` before renaming the new binary into place (with automatic rollback on error), matching Go's Windows updater reliability.

## [v0.9.0] - 2026-12-03

### Pure-Rust Rewrite Graduated to `main`
- **18-crate pure-Rust workspace on `main`**: graduated the full Rust rewrite (`tern-safepath`, `tern-config`, `tern-theme`, `tern-provider`, `tern-checkpoint`, `tern-web`, `tern-ext`, `tern-permission`, `tern-session`, `tern-context`, `tern-integrations`, `tern-tools`, `tern-agent`, `tern-subagent`, `tern-acp`, `tern-serve`, `tern-tui`, `tern-cli`) to `main` with **1,015 passing tests**. The legacy Go codebase (`v0.8.1`) is preserved on `archive/go-legacy`.
- **100% on-disk compatibility & seamless upgrades**: all existing `config.toml`, `credentials.toml`, `trusted_workspaces.json`, `turns.json`, `theme.css`, and JSONL sessions work unchanged; Go `v0.8.x` and `exp-v0.8.x` users upgrade directly with `tern update`.

### Performance & Footprint (vs. Go `v0.8.1`, macOS arm64, 40-run median)
- **20–38% faster CLI startup & tighter tail latency**: `3.71 ms` (`--version`, p95 `3.99 ms` vs. Go's `6.02 ms` / p95 `24.83 ms`), `3.81 ms` (`--help`), and `4.11 ms` (`config`, 47% tighter p95).
- **33–37% lower peak memory with zero GC pauses**: `8.43–9.38 MiB` peak RSS vs. Go's `13.41–13.91 MiB`.
- **Lean LTO release binaries**: `[profile.release]` uses `lto = "thin"`, `strip = "symbols"`, and `opt-level = 3` (`17.99 MiB` / `7.68 MiB` `.tar.gz` with bundled `rustls`, `ratatui`, `axum`, `ignore`, `regex`, and `similar`).

### TUI, Web UI & Integrations
- **Double-buffered coastal-tern TUI (`ratatui` + `crossterm`)**: sky-cyan → ocean-teal → seafoam hero gradient, multi-tone status chrome, state-aware composer borders, transparent terminal background, and full `theme.css` / `NO_COLOR` support.
- **Elevated modals & windowed slash menu**: full-screen dimmed backdrop scrim, clean air cushion, subtle true-color coastal corner glow, sidebar-safe positioning in two-pane mode, wrapped Markdown `/changelog` with hairline scrollbar and mouse-wheel scrolling, and a windowed `/` command menu with descriptions so scrolling never leaves the frame.
- **Mouse, clipboard, GitHub/Cloudflare & live balance**: wrapped/multiline editor click-to-position, drag-to-copy, right-click copy, `Alt+C` / `Ctrl+C` selection copy, `/gh` & `/cf` commands + clickable sidebar rows, and automatic multi-currency balance polling.
- **60fps coastal-tern Web UI (`tern serve`)**: `axum` + `tokio` backend with `requestAnimationFrame`-coalesced streaming, sticky smart auto-scroll (`↓ Jump to bottom`), one-click & right-click copy, live balance updates, `@layer tern-tokens` CSS theming, and full `/api/*` parity.

### Cross-Platform CI & Packaging
- **Full Rust CI & Release pipelines**: Linux, macOS, and Windows test suites (with Unix-only symlink/shell tests cleanly gated and `libc` scoped to Unix targets), plus 5-target release builds (`darwin/arm64`, `darwin/amd64`, `linux/amd64`, `linux/arm64`, `windows/amd64`) and SHA-256 `checksums.txt`.

## [exp-v0.8.2] - 2026-12-03

### Experimental — Rust TUI & Web UI Full Parity + Lean Release Builds
- **Rust TUI GitHub & Cloudflare integration**: wired `/gh [status|prs|issues|releases|pr <title>]`, `/cf [status|deploy]`, and `/plugins` into `tern-tui`, with live clickable `GH` (PR/CI/repo) and `CF` (Pages/Workers) rows in the right sidebar under `CHANGES` and real PR creation from the `/git` panel.
- **Rust TUI editor mouse & clipboard parity**: added exact wrapped/multiline click-to-position, left-drag selection with auto-copy on release, right-click copy (editor selection/draft or transcript entry), `Alt+C` draft/response copy, and `Ctrl+C` selection copy without clearing drafts or cancelling turns.
- **Automatic multi-currency balance polling**: fetches provider balance on startup, after every completed turn, and every 2 minutes while idle, displaying live color-coded balances in the `CONTEXT & STATS` sidebar and detailed multi-currency breakdowns via `/balance`.
- **Coastal-tern Web UI (`tern serve`) overhaul**: matched the Rust TUI's exact coastal-tern dark/light palette, gradient soaring-tern hero emblem, multi-tone status chrome, teal sidebar headers, state-aware composer border (slate/cyan/amber/coral), and `@layer tern-tokens` `theme.css` overrides; added `requestAnimationFrame`-coalesced 60fps streaming, sticky smart auto-scroll with a floating `↓ Jump to bottom` pill, one-click message & code-block copy, right-click copy menu, `Alt+C` copy, live auto-refreshing balance, and verified zero 404 mismatches across all `/api/*` endpoints.
- **Smaller release binaries**: enabled `lto = "thin"` and `strip = "symbols"` in `[profile.release]` to significantly shrink release binary size with full runtime optimization.

## [exp-v0.8.1] - 2026-12-03

### Experimental — Pure-Rust Rewrite (`exp/rust-rewrite`)
- **Full 18-crate pure-Rust rewrite of `tern`**: ported the entire codebase (`tern-safepath`, `tern-config`, `tern-theme`, `tern-provider`, `tern-checkpoint`, `tern-web`, `tern-ext`, `tern-context`, `tern-permission`, `tern-session`, `tern-integrations`, `tern-tools`, `tern-agent`, `tern-subagent`, `tern-acp`, `tern-serve`, `tern-tui`, `tern-cli`) with **988 passing tests** and full feature, security, and on-disk format parity (`turns.json`, JSONL sessions, `config.toml`, `credentials.toml`, `trusted_workspaces.json`, `theme.css`).
- **Double-buffered `ratatui` + `crossterm` TUI**: cell-grid terminal renderer matching tern's top-centered soaring-tern hero and centered 96-column / responsive two-pane workspace layout, upgraded with a coastal-tern palette (sky-cyan → teal → seafoam emblem gradient, multi-tone status bar, state-aware editor border, and bold teal sidebar headers) while keeping transparent terminal backgrounds and full `theme.css` / `NO_COLOR` support.
- **Native Rust runtime stack**: `tokio` async agent loop with interruptive per-step `steer()`, `axum` `tern serve` web UI with embedded `ui.html` and full `v0.7.8` parity, `ignore` + `globset` + `regex` + `similar` native file/search/diff tools, hand-written POSIX shell permission parser, and stdio `tern acp` JSON-RPC server.
- **Easy opt-in & rollback**: install or update the experimental Rust build anytime with `tern experimental update` or `tern update experimental` (SHA-256 verified from GitHub Pre-releases), and return to the stable Go release anytime with `tern update`.

## [v0.8.1] - 2026-12-03

### Added
- **Experimental Rust channel updater**: added `tern experimental update`, `tern update experimental`, and `tern update --experimental` (plus `--check` and `--force`) to install or update to the latest SHA-256 verified pure-Rust experimental pre-release from GitHub Releases; run `tern update` anytime to switch back to stable.

## [v0.8.0] - 2026-12-02

### Security
- **Workspace trust boundary & `tern trust` / `tern untrust`**: project-local `.tern/mcp.toml`, `.tern/hooks.toml`, `.tern/plugins/`, `.tern/agents/`, and sensitive `.tern/config.toml` keys are now gated on an out-of-repo SHA-256 manifest trust store (`~/.config/tern/trusted_workspaces.json`); untrusted repos never auto-connect MCP servers, run project hooks/plugins, or override built-in read-only sub-agents (`explore`, `research`, `review`).
- **Hardened `tern serve` defaults, auth & CSRF protection**: `tern serve` now binds `127.0.0.1` by default, auto-generates authentication whenever binding non-loopback (unless `--no-auth` is passed), masks user-supplied `--password` in startup output, enforces `Host`/DNS-rebinding, `Origin`/`Sec-Fetch-Site`/`Content-Type` CSRF checks, `SameSite=Strict` cookies, CSP/security headers, per-IP `/api/login` rate limiting, token-bound SSE teardown on logout, auth-gated/sanitized `/theme.css`, and prevents preset API key reuse on custom `base_url`s.
- **POSIX AST shell permission engine**: replaced naive string splitting in `internal/permission` with `mvdan.cc/sh/v3/syntax` AST parsing, split `AllowBash` (every segment must match, no wrapper stripping) from `DenyBash`, closed all `IsReadOnlyBashCommand` bypasses (quoted flags, `env`, path-prefixed binaries, `git -c`/`--upload-pack`, `go test`/`-toolexec`, `rg --pre`, `yq -i`, `sed -ni`/`w`/`e`), blocked `bash` `action:"kill"` in `plan`/read-only modes, and resolved symlinks up to the deepest existing ancestor in path checks.
- **SSRF, symlink, traversal & supply-chain hardening**: added a shared SSRF-safe HTTP dialer and redirect validator for `web.Fetch`, `web.Search`, and HTTP MCP; added `internal/safepath` containment/symlink/regular-file/size-cap guards across `git.Diff`, `theme.css`, `AGENTS.md`, skills, commands, and file tools; fixed DOM XSS and external URL scheme checks in `ui.html`; hardened `git clone`/`git push` against option injection, Cloudflare `wrangler.toml` validation (removing `npx` fallback), `tern update` (no silent downgrades, repo/tag validation, bounded archive extraction), and `tern uninstall --purge` path safety.

### Fixed
- **Eliminated deadlocks & data races across all frontends**: separated `Agent` config/state locks from turn execution (`runMu`) so `SetModel`, `SetReasoningEffort`, `SetPermission`, `ContextTokens`, and `TotalUsage` never deadlock TUI, `tern serve`, ACP, or `--rpc`; fixed AB-BA deadlocks and TOCTOU `running` races in `tern serve`, `handleApprove` 404 hangs and concurrent approval overwrites, `subagent.PathLocker` duplicate-path & lost-wakeup deadlocks + `workDir` key resolution, and MCP stdio process-group kills/reaping.
- **Core agent, compaction, SSE & session reliability**: fixed `Steer()` ghost approvals, provider error masking, next-turn steer leaks, and parent cancellation (`StopCancelled`); prevented infinite auto-compaction loops, nil-provider panics, and orphaned `role: tool` messages; bounded SSE line reads, surfaced mid-stream provider error frames, validated `ToolCallIndex`, and capped `Retry-After`; added workspace-strict `tern undo`, `flock` + `0600` session locking/permissions, truncated-tail JSONL recovery with taint preservation, depth-2+ `TotalUsage` accuracy, and skipped empty checkpoints.
- **Web UI, TUI, tools & Git fixes**: fixed broken `/agents`, `/thinking hide` (`Ctrl+T`), `/tools hide`, `/copy`, sub-agent permission sync, active-session deletion guard, logout timer cleanup, and 20 MiB screenshot uploads in `tern serve`; fixed stale `turnDoneMsg` after `Ctrl+C`, `entrySpans` click offsets, `lipgloss`/`x/ansi` Unicode width & truncation, prompt editor click/selection/soft-wrap navigation, discarded model-modal `tea.Cmd`s, `/git` async/busy/stale-diff handling, `agent_peek` caching, async clipboard (with Windows UTF-16LE BOM), first-run `Ctrl+C` quit, unified `/help` command registry, `bash` UTF-8/footer/timeout handling, and Git Porcelain v2 spaced renames / unborn-HEAD unstage.

## [v0.7.9] - 2026-11-29

### Fixed
- **TUI prompt editor click-to-position & copying**: left-clicking anywhere in the TUI input box (including wrapped and multi-line drafts) moves the cursor directly to that character; dragging highlights and automatically copies the selection on release; right-clicking or pressing `Alt+C` copies the selection or entire unsent draft prompt; and `Ctrl+C` with an active editor selection copies without clearing your draft.

## [v0.7.8] - 2026-11-28

### Added
- **Full TUI ↔ Web UI (`tern serve`) feature parity**:
  - Added **`/rewind`** modal (`GET /api/checkpoints`, `POST /api/rewind`) to inspect and restore file-edit checkpoints from any turn.
  - Added **`/fork`** (`POST /api/sessions/fork`) and **`/export [md|html]`** (`GET /api/export`) for instant session branching and Markdown/HTML transcript downloads.
  - Added **`/mcp`** modal (`GET /api/mcp`, wired to `rt.MCP`) to inspect connected MCP servers and tool counts.
  - Added **`/agents`** modal (`Ctrl+O`) and interactive **`/help`** modal with clickable commands and keyboard shortcut reference.
  - Upgraded **`/sessions`** modal with live search filtering, `Fork current`, and per-session delete (`POST /api/sessions/delete`).
  - Added TUI-matching keyboard shortcuts in `tern serve`: `Ctrl+P` (models), `Ctrl+O` (sub-agents), `Ctrl+T` (toggle thinking), alongside `Ctrl+S` (steer), `Ctrl+B` (sidebar), `Ctrl+Y` (YOLO), and `Shift+Tab` (effort).

## [v0.7.7] - 2026-11-28

### Fixed
- **Immediate interruptive steering (`Ctrl+S` / `/steer`) & message queueing across TUI and `tern serve`**:
  - `Agent.Steer()` now cancels the active step's stream or running tool batch immediately via a per-step cancellable context, skips remaining queued tool calls in the interrupted batch, preserves any partial streamed text, and immediately pivots to the user's steering direction as highest priority.
  - `tern serve` Web UI now matches the TUI 1:1: `Enter` while running queues messages into a live `Queued (N)` strip (`POST /api/prompt`, `GET`/`POST /api/queue`, `/queue [clear|run]`), while `Ctrl+S` / `Alt+S` / `^S steer` (`POST /api/steer`) immediately interrupts and steers (or promotes the first queued message).
- **TUI `EventSteer` & idle `Ctrl+S`**: fixed `EventSteer` to read `ev.Message` and cleanly split interrupted assistant blocks, and made `Ctrl+S` when idle start the current editor prompt or next queued message.

## [v0.7.6] - 2026-11-28

### Added
- **Git, GitHub & Cloudflare integration in TUI and `tern serve` right sidebar**:
  - Live **Changes** section in both TUI and Web UI right side panels showing current branch, `↑ahead ↓behind`, `+added -removed`, and clickable changed files with stage/unstage toggles.
  - Interactive **Diff & Commit / Push** interface (right sidebar + Diff modal in `tern serve`, clickable sidebar + `/git` modal in TUI) with syntax-colored diffs, **AI-drafted commit messages** (`✨ AI` / `Ctrl+G`), **Commit**, **Commit & Push**, and **Push**.
  - **GitHub integration** (`gh` CLI): shows repo link, active PR status + checks badge, latest GitHub Actions CI run, quick **Create PR** modal/action, and `/gh [status|prs|issues|releases|pr <title>]`.
  - **Cloudflare Pages/Workers integration**: detects `wrangler.toml`, `wrangler.json`, and `wrangler.jsonc`, surfaces project/deployment status in the right sidebar, and adds a one-click **Deploy** action + `/cf [status|deploy]`.
- **DeepSeek V4 Flash speed optimizations**:
  - Cache-safe static execution playbook (`ModelOptimizationGuidance`) for `deepseek-flash` encouraging parallel read-only batching, native tools over shell, chained verification commands, and crisp reasoning, plus a built-in `deepseek-flash-fast` fallback skill.

### Improved
- **Faster, hang-resistant `bash` tool execution**: bounded foreground output capture (`newBoundedBuffer`), closed `stdin`, non-interactive environment defaults (`GIT_TERMINAL_PROMPT=0`, `PAGER=cat`, `GIT_PAGER=cat`, `CI=true`, `DEBIAN_FRONTEND=noninteractive`), and tighter tool guidance.

## [v0.7.5] - 2026-11-28

### Added
- **Session preview & auto-derived friendly titles in TUI `/sessions`**: navigating sessions in the TUI `/sessions` modal now shows a live preview pane (title, model, message count, and latest snippet) for the highlighted session, displays friendly auto-derived titles from the first prompt on unnamed sessions, and includes preview text in live `/sessions` search filtering.

## [v0.7.4] - 2026-11-27

### Fixed
- **Scrollable `/` command menu in `tern serve`**: the Web UI slash-command autocomplete menu now renders all matching commands in a scrollable list and smoothly scrolls along with `↑`/`↓` arrow navigation (just like the TUI).

## [v0.7.3] - 2026-11-27

### Added
- **Clickable `/sessions` with hover preview & clear-all in `tern serve`**: added `POST /api/sessions/resume`, `POST /api/sessions/new`, and `POST /api/sessions/clear`; clicking any session in the Web UI `/sessions` modal now opens it immediately, hovering/focusing displays a live preview snippet, and the footer includes `+ New session` and a two-click `Clear all` button.
- **`/steps [n]` & live balance refresh in `tern serve`**: added `GET`/`POST /api/steps`, clear step-limit stop notifications on `max_steps`, and automatic balance refreshes after every completed turn and every 2 minutes while idle.

## [v0.7.2] - 2026-11-27

### Added
- **Friendly default session names**: unnamed sessions now automatically derive a clean, readable title from their first user prompt (up to 48 characters at a word boundary) so past conversations are easy to recognize in `/sessions`.
- **Clear all inactive sessions in TUI `/sessions`**: press `c` (with `y/n` confirmation) to clear all inactive sessions while keeping the current session safe.

## [v0.7.1] - 2026-11-27

### Added
- **`/steps [n]` command**: view or change `max_steps` per turn live in the TUI (alias `/max-steps`).
- **Clickable top-right model switcher in TUI**: clicking the model name under `CONTEXT & STATS` in the right sidebar cycles DeepSeek models immediately (`deepseek-flash` ↔ `deepseek-v4-pro`) or opens `/model` on multi-model providers.
- **Automatic balance refresh**: TUI balance now refreshes automatically after every completed turn and every 2 minutes while idle.

### Changed
- Raised `DefaultMaxSteps` from `50` to `250` in non-YOLO modes and updated the step-limit stop notice to clearly report the limit and how to continue or raise it.
- Replaced horizontal scrolling in the TUI textbar with word-aware soft-wrapping so long prompts and linebreaks behave naturally.

## [v0.7.0] - 2026-11-27

### Added
- **Multi-currency balance checking**: `tern balance [--provider <name>] [--json]`, TUI `/balance` + live sidebar balance, and `tern serve` `/api/balance` + sidebar readout for DeepSeek (showing both CNY and USD with currency symbols/codes, e.g. `¥12.09 CNY · $0.02 USD left`) and OpenRouter (`/credits` with `/auth/key` fallback).
- **Google Gemini (Free Tier) & data-collection notices**: added `gemini` (`gemini-2.5-flash` / `gemini-2.5-pro`, 1M context, free tier via Google AI Studio) alongside OpenRouter `:free` and Groq free tiers, with clear data-collection disclosures in `tern providers`, the TUI `/provider` modal, and `tern serve`.
- **Clickable sub-agent tabs in `tern serve`**: clicking any sub-agent in the `SUB-AGENTS` sidebar opens it in a live tab (`Main` | `<agent>`) displaying its thought process, tool calls, output, and a Cancel button.
- **Full `tern serve` Web UI parity**: interactive `ask_user` prompts (`/api/ask`), live `SUB-AGENTS` and `TASKS` sidebar sections, `/sessions` browser & `/name` rename, `/theme [dark|light]` toggle, interactive `/skills` & `/plugins` modals, and clipboard image paste in the composer.

### Fixed
- **Sub-agent approvals in `tern serve`**: wired `Subagents.Approvals().SetApprover` so sub-agent tool calls prompt the browser instead of failing with `no approval handler configured`.
- **`Allow turn` and `Allow session` in `tern serve`**: `Allow session` and `Allow turn` now actually auto-approve subsequent calls instead of prompting on every tool execution.
- **Chronological tool/response ordering in `tern serve`**: assistant responses and thinking streamed after tool/sub-agent execution now render strictly below the tool/task rows, with human-readable tool durations (`12.4s`, `2m 52s`).

## [v0.6.2] - 2026-11-26

### Added
- **3-step Provider → Connect → Model wizard**: clear visual stepper (`① Provider → ② Connect → ③ Model`) in both the TUI and `tern serve`, automatically transitioning from provider setup into that provider's live model picker, plus a `p` shortcut inside `/model` to switch providers.
- **Full `tern serve` command & modal parity**: added `/api/providers`, `/api/provider`, `/api/models`, `/api/changelog`, `/api/config`, `/api/skills`, `/api/plugins`, and `/api/undo`, along with the interactive Provider → Model modal (with `[FREE]` badges, Free-only toggle, sort, and search), What's New modal, and full slash-command parity (`/provider`, `/model`, `/model free`, `/thinking`, `/tools`, `/copy`, `/changelog`, `/config`, `/skills`, `/plugins`, `/stats`, `/undo`, `/steer`).

### Changed
- **Visible API key input**: pasting or typing an API key in the setup modal now shows the actual key in a clean bordered box (replacing the placeholder cleanly with a character-count confirmation) instead of hiding it behind dots.

### Fixed
- **Windows `Authorization` header error**: sanitized API keys on paste, save, load, and HTTP request construction to strip CR/LF, bracketed-paste ANSI escape sequences, UTF-8 BOMs, and control characters so `net/http` never rejects pasted keys on Windows.

## [v0.6.1] - 2026-11-26

### Added
- **Provider-aware `/model` selector**: fetches live models from the active provider's `/models` endpoint (OpenRouter, OpenAI, Groq, xAI, Mistral, Together, Ollama, LM Studio, or custom endpoints) with instant curated fallbacks, per-provider caching, and `r` to refresh.
- **OpenRouter free-model badge, filter, sort & search**: marks free models with `[FREE]`, defaults OpenRouter to `free-first` sorting, adds **`f`** (and `/model free`) to filter to free models only, **`s`** to cycle sort order (`free-first`, `price`, `context`, `name`), and **`/`** for live substring search.

## [v0.6.0] - 2026-11-26

### Added
- **Multi-provider support**: built-in presets for `deepseek`, `openrouter`, `openai`, `groq`, `xai`, `mistral`, `together`, `ollama`, and `lmstudio`, plus any custom OpenAI-compatible `--base-url` endpoint (`--provider <name>`, `TERN_PROVIDER`, or `provider = "..."` in `config.toml`).
- **Per-provider credentials**: resolves provider-specific env vars (`OPENROUTER_API_KEY`, `OPENAI_API_KEY`, `GROQ_API_KEY`, `XAI_API_KEY`, `MISTRAL_API_KEY`, `TOGETHER_API_KEY`, `DEEPSEEK_API_KEY`, `TERN_API_KEY`) and stores keys per provider under `[providers]` in `~/.config/tern/credentials.toml` while staying backwards-compatible with legacy `api_key`.
- **`tern providers [--json]`**: lists all built-in providers, key status, env vars, default models, and endpoints.
- **First-run TUI onboarding & `/provider` switcher**: launching `tern` with no key configured now opens the TUI immediately with an interactive provider setup modal highlighting DeepSeek as recommended while also offering OpenRouter, other cloud APIs, Ollama, LM Studio, and custom OpenAI-compatible servers.
- **OpenRouter & OpenAI-compatible streaming**: omits DeepSeek-only `thinking` fields on non-DeepSeek APIs, sends OpenRouter attribution headers, streams `delta.reasoning`, and recognizes Claude, Gemini, GPT-4/5, and o3/o4 model capabilities.

### Fixed
- `tern update` no longer dumps release notes into the terminal; it records a pending changelog marker so the `What's New` modal opens reliably once on the next TUI launch.

## [v0.5.1] - 2026-11-26

### Added
- Automatic discovery of Claude (`.claude/skills`) and Agent Skills (`.agents/skills`) directories globally and per-project, including symlinked skill folders.
- `tern skill [list|install|remove]` to pull and manage skills from GitHub browser URLs (`/tree/...`, `/blob/...`), `owner/repo[/subdir]` shorthands, direct raw `SKILL.md` URLs, or local paths.

## [v0.5.0] - 2026-11-26

### Added
- **Plugins** (renamed from extensions, with full backwards compatibility): discover from `~/.config/tern/plugins/` and `./.tern/plugins/` (`plugin.toml`), scaffold starter plugins with `tern plugin new <name>`, and print the AI-friendly spec with `tern plugin guide` (plus `/plugins` in the TUI).
- **Local CSS design system**: customize colors and typography in `~/.config/tern/theme.css` (and optional `./.tern/theme.css`) via standard CSS custom properties applied to both the TUI and `tern serve`, with `tern theme init|check|path|reset` and automatic schema/missing-token warnings across updates.
- **TUI Changelog popup**: scrollable `What's New` modal (`/changelog` or `/whatsnew`) that also opens once automatically after upgrading.
- **TUI drag-to-select & copy**: left-click and drag anywhere in the transcript to highlight and copy text, plus `/copy`, `/mouse` (native terminal selection toggle), and `/tools [compact|expanded|hidden]`.
- **Mobile-optimized `tern serve`**: responsive mobile header + slide-over `CONTEXT & STATS` drawer, `100dvh` + safe-area insets, `16px` composer input, and touch-friendly controls.

### Changed
- `tern serve` now binds to `0.0.0.0:7433` by default so devices on your home network can connect immediately (use `--local-only` for `127.0.0.1`).
- Refined TUI tool calls (`◐`/`✓`/`✗` semantic glyphs, shortened paths, `read` line ranges, `ask_user` question extraction, per-tool click-to-expand), cleaner `▸ Thought` blocks, and sleeker `━`/`─` sidebar gauges.

### Fixed
- Fixed `TestPathLocker` goroutine-ordering flake in `internal/subagent`.

## [v0.4.1] - 2026-11-26

### Changed
- Redesigned the `tern serve` web UI to match the `tern` CLI two-pane terminal aesthetic (welcome emblem, `❯ ┃` transcript, `▸ Thought` blocks, `⚙ tool` lines, `CONTEXT & STATS` block gauges, and clickable bottom status bar).
- Added live `/` command autocomplete with inline ghost text, global terminal-style keyboard focus, `Ctrl+B` / `Ctrl+Y` / `Shift+Tab` shortcuts, and `/api/permission` + `/api/compact` endpoints to `tern serve`.

### Fixed
- Fixed `tern serve` composer focus, welcome hiding on user prompt, and `turn_end` message rendering so typing and submitting work immediately.

## [v0.4.0] - 2026-11-26

### Added
- `tern serve`: lightweight LAN-accessible minimalist web UI with SSE streaming, interactive tool approvals, live context/cache/cost stats, model/effort switching, and optional password login (`--password`, `TERN_SERVE_PASSWORD`, or `--auth`).
- `tern acp`: Agent Client Protocol (JSON-RPC 2.0 over stdio) connector for T3 Code and ACP hosts, with live `usage_update` notifications, `session/stats`, mode/model switching, and bidirectional permission prompts.
- `CHANGELOG.md` and release-notes display in `tern update` / `tern update --check`, plus automatic changelog extraction in the release workflow.

## [v0.3.2] - 2026-11-26

### Added
- Live slash-command autocomplete in the TUI with ghost-text completion, a version indicator, and an update-available badge.
- `tern version` now checks GitHub for newer releases (skippable with `--no-check`) and the TUI update checker runs asynchronously.

## [v0.3.1] - 2026-11-26

### Fixed
- Streaming token deltas now accumulate accurately, cache hits no longer report 0%, and the context gauge no longer clips.
- Provider usage normalizes `cached_tokens`, cache misses, and `total_tokens` from SSE streams.
- Context token accounting retains completion tokens and excludes tool arguments from answer tok/s.

### Changed
- README refreshed with updated source-install instructions and tern.disgusting.work install URLs.
- MIT license added alongside a minimalist site hosting `install.sh` and `install.ps1`.

### Removed
- GitHub Pages workflow, migrated to Cloudflare Pages.

## [v0.3.0] - 2026-11-26

### Added
- `tern doctor` diagnostics command with `--json` output.
- Extension framework (`tern ext list|install|remove`) for tools, hooks, and MCP servers.
- Interactive `/ext` panel and expandable diff stats in the TUI.
- `--local` / `--base-url` offline mode plus `tern undo`, `tern log`, and `tern policy` commands.
- Fast, `.gitignore`-respecting repo indexer injected once on the first turn.
- TUI workspace polish: clickable sidebar, status bar, modals, thinking toggle, right-click copy, and sub-agent thread peek.
- Message queueing, mid-turn steering UX, and a soaring tern emblem.
- `tern uninstall`, and a more robust `tern update` with `--check` and symlink-safe replacement.

### Changed
- `/theme dark|light`, a compaction banner, and an accurate parent context meter.
- Repo indexing and `.git/HEAD` reads now run asynchronously without subprocesses.
- Default step limit raised to 1000 in YOLO mode.

### Fixed
- Parent `ContextTokens` now reports accurately on usage, compaction, and `turn_end` events.
- `duration_ms` is at least 1 on Windows coarse timers when tokens were produced.
- `tern doctor` section headers render in order.
- All `IsParallelSafe` tools, including task sub-agents, run concurrently.

[v0.7.5]: https://github.com/DeadLaurin/tern/compare/v0.7.4...v0.7.5
[v0.7.4]: https://github.com/DeadLaurin/tern/compare/v0.7.3...v0.7.4
[v0.7.3]: https://github.com/DeadLaurin/tern/compare/v0.7.2...v0.7.3
[v0.7.2]: https://github.com/DeadLaurin/tern/compare/v0.7.1...v0.7.2
[v0.7.1]: https://github.com/DeadLaurin/tern/compare/v0.7.0...v0.7.1
[v0.7.0]: https://github.com/DeadLaurin/tern/compare/v0.6.2...v0.7.0
[v0.6.2]: https://github.com/DeadLaurin/tern/compare/v0.6.1...v0.6.2
[v0.6.1]: https://github.com/DeadLaurin/tern/compare/v0.6.0...v0.6.1
[v0.6.0]: https://github.com/DeadLaurin/tern/compare/v0.5.1...v0.6.0
[v0.5.1]: https://github.com/DeadLaurin/tern/compare/v0.5.0...v0.5.1
[v0.5.0]: https://github.com/DeadLaurin/tern/compare/v0.4.1...v0.5.0
[v0.4.1]: https://github.com/DeadLaurin/tern/compare/v0.4.0...v0.4.1
[v0.4.0]: https://github.com/DeadLaurin/tern/compare/v0.3.2...v0.4.0
[v0.3.2]: https://github.com/DeadLaurin/tern/compare/v0.3.1...v0.3.2
[v0.3.1]: https://github.com/DeadLaurin/tern/compare/v0.3.0...v0.3.1
[v0.3.0]: https://github.com/DeadLaurin/tern/compare/v0.2.0...v0.3.0
