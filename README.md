> [!WARNING]
> **You are on the `exp/wasm-cloudflare` experimental branch — not `main`!**
> This is an **EXPERIMENTAL Rust/WASM + Cloudflare Workers cloud edition of `tern`**. For the stable native CLI / TUI / `tern serve` / ACP version (`v1.0.1`), go to **[`main`](https://github.com/DeadLaurin/tern/tree/main)**.
>
> **What is experimental on this branch:**
> - A self-contained Cloudflare/WASM edition under **`cloudflare/`** — its own Cargo workspace, Rust/WASM agent engine (`cloudflare/wasm/`), Cloudflare Worker (`cloudflare/src/worker.ts`), static web UI (`cloudflare/public/`), and build/deploy scripts. It does **not** depend on the native TUI/GUI Cargo workspace.
> - An **in-browser virtual workspace** — files live in browser memory + `localStorage` (exportable as `.zip`); there is **no local shell/`bash`, LSP, or `git` CLI**.
> - Optional **password authentication** (`TERN_AUTH_PASSWORD`) with signed `HttpOnly` cookies, plus signed-out redaction of server-side key status, for safely exposing an instance to the open web.
>
> **Quickstart (Cloudflare edition):**
> 1. `git clone -b exp/wasm-cloudflare https://github.com/DeadLaurin/tern.git && cd tern/cloudflare`
> 2. `rustup target add wasm32-unknown-unknown && cargo install wasm-bindgen-cli`
> 3. `npm install && npm run build:wasm`
> 4. `npm run dev` (local) or `npx wrangler login && npx wrangler secret put TERN_AUTH_PASSWORD && npm run deploy` — see **[`cloudflare/README.md`](cloudflare/README.md)** for usage, local auth, security, and deployment instructions.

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

A fast, minimalist coding agent written in **pure Rust**, crafted for **DeepSeek** with first-class support for **native Anthropic Claude**, **OpenRouter**, **OpenAI**, **Google Gemini**, **xAI**, **local LLMs**, **multi-account failover**, **visual `/stats` dashboards**, and **T3 Code / ACP** workflows.

**`v1.0.0`** · **Pure Rust** · **`3.7 ms` startup** · **`12.2 MiB` binary** · **`8.4 MiB` RAM** · **`1,303` tests** · **`0` warnings** · **MIT**

Type `tern` in any repo and get straight to work — single self-contained native binary, zero GC pauses, O(1)-cached two-pane coastal-tern TUI, parallel worktree-isolated sub-agents, built-in Whisper voice Web UI, and plain-file state.

Website & installer: **[tern.disgusting.work](https://tern.disgusting.work)** · Full integration playbook (including T3 Code + stats): **[docs/USE_CASES.md](docs/USE_CASES.md)**

---

## Performance & Footprint (`v1.0.0`)

<p align="center">
  <img src="assets/benchmarks-v1.svg" alt="tern v1.0.0 speed, binary size, memory, and test coverage benchmarks" width="920" />
</p>

*Measured on Apple Silicon (`darwin/arm64`), stripped release builds, repeated-run medians:*

| Metric | Go `v0.8.1` | Rust `v0.9.4` | **Rust `v1.0.0`** | Improvement |
| --- | ---: | ---: | ---: | --- |
| `tern --version` median *(p95)* | 6.02 ms *(24.83 ms)* | 3.71 ms *(3.99 ms)* | **3.71 ms** *(3.99 ms)* | **38% faster** · 6.2× tighter p95 |
| `tern --help` median | 5.18 ms | 3.81 ms | **3.66 ms** | **29% faster** |
| Workspace repo-map index (209 files) | — | 3.5 ms | **1.0 ms** | **~3.5× faster** *(nested `.gitignore`)* |
| Peak resident memory (RSS) | 13.41 – 13.91 MiB | 8.43 – 9.38 MiB | **8.43 MiB** | **37% less RAM** · zero GC pauses |
| Stripped release binary | 13.80 MiB | 17.99 MiB | **12.21 MiB** | **-32.2% vs v0.9.4** · smaller than Go |
| TUI streaming render cost | O(N) / token | O(N) / token | **O(1) cached** | Only active tail re-renders |
| Automated test suite | 543 tests | 1,069 tests | **1,303 tests** | **+140% vs Go** · `0` clippy warnings |

---

## Install Native CLI / TUI

**macOS & Linux**

```sh
curl -fsSL https://tern.disgusting.work/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://tern.disgusting.work/install.ps1 | iex
```

**Cargo / `cargo-binstall` (Rust 1.85+ / Edition 2024)**

```sh
cargo binstall tern-cli
# or build from source:
git clone https://github.com/DeadLaurin/tern.git
cd tern && cargo install --path crates/tern-cli
```

Release binaries are SHA-256 verified from [GitHub Releases](https://github.com/DeadLaurin/tern/releases). Update anytime with `tern update` or remove cleanly with `tern uninstall`.

---

## Cloudflare / WASM Edition (Experimental)

The browser-hosted edition lives separately under **`cloudflare/`** on branch **`exp/wasm-cloudflare`**. It bundles its own Cargo workspace (`cloudflare/Cargo.toml`), the `tern-wasm` engine (`cloudflare/wasm/`), the Cloudflare Worker (`cloudflare/src/worker.ts`), and the zero-dependency web UI (`cloudflare/public/`). The native TUI/GUI workspace at the repo root does not include or depend on it.

**Requirements:** Rust + `wasm32-unknown-unknown`, `wasm-bindgen-cli`, Node.js 20+.

```sh
# prerequisites
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli

# build and run locally
git clone -b exp/wasm-cloudflare https://github.com/DeadLaurin/tern.git
cd tern/cloudflare
npm install
npm run build:wasm
npm run dev   # http://localhost:8787
```

**Deploy to Cloudflare Workers:**

From `cloudflare/`:

```sh
npx wrangler login
npx wrangler secret put TERN_AUTH_PASSWORD   # required before exposing server-side provider keys
npm run deploy
```

**Use it:** open your Worker URL, paste a provider API key in **Providers & API keys** (stored only in the browser), and work in the virtual workspace. Files can be exported as `.zip`; there is no local `bash`, `git`, or LSP execution. See [cloudflare/README.md](cloudflare/README.md) for BYOK vs server-key hosting, auth, and security details.

---

## Quick Start

```sh
cd your-project
tern
```

On first launch, `tern` opens straight into the TUI and walks you through choosing a provider — cleanly grouped into:
- **API Providers**: **DeepSeek** (recommended default with prefix caching & balance tracking), **OpenRouter** (`:free` filter & live model list), **OpenAI**, native **Anthropic Claude** (`/v1/messages` + ephemeral prompt caching), **Google Gemini**, **xAI (Grok)**, **Groq**, **Mistral**, **Together**
- **Local LLMs & Custom**: **Ollama**, **LM Studio**, and any custom OpenAI-compatible endpoint

```sh
tern providers
tern --provider claude --model claude-sonnet-4-5
tern --provider openrouter --model anthropic/claude-sonnet-4
tern --local                                       # Ollama at http://localhost:11434/v1
```

### Multi-Account Automatic Failover
Add backup API keys for any provider and `tern` automatically puts rate-limited (`429`/`529`/quota) keys into cooldown and hands off transparently to the next healthy account:

```sh
tern accounts add openai "Primary" --api-key "$OPENAI_KEY_1"
tern accounts add openai "Backup"  --api-key "$OPENAI_KEY_2"
tern accounts                                      # keys always masked as ••••1234
```

Manage accounts, switch active keys, toggle failover, or log out from the CLI (`tern accounts`, `tern providers logout`), TUI (`/accounts`, `/logout`, `x`/`Ctrl+X` in `/provider`), or Web UI.

---

## Highlights

- **Visual 3-Tab `/stats` Dashboard (Session + Entire Environment)** — Interactive inline SVG charts in `tern serve` and Unicode sparklines/bar charts in TUI `/stats` & `tern stats`: 14-day activity timeline, cache hit ring, estimated prompt-cache savings, per-provider & per-model spend, top tools with error rates, and sub-agent breakdowns.
- **T3 Code & ACP Native Integration (`tern acp`)** — Full Agent Client Protocol server over stdio with streaming tool updates, multi-provider model catalogs, live per-turn usage `_meta`, and enriched `session/stats` (including 14-day daily series, cache savings, and `sessionBreakdown`). See **[docs/USE_CASES.md](docs/USE_CASES.md#1-bringing-everything-into-t3-code-acp--full-statistics--web-dashboard)**.
- **60fps Coastal-Tern Web UI + Whisper Voice Input (`tern serve`)** — `axum` + `tokio` web workbench with sticky auto-scroll, SVG `/stats`, syntax-colored diffs, hover `✎ Edit & fork`, direct sub-agent tab steering, and built-in server-side Whisper transcription (`POST /api/transcribe` via `GROQ_API_KEY`, `OPENAI_API_KEY`, or local `TERN_STT_URL`) so voice input works in every browser without `"Voice input: network"` errors.
- **O(1) Cached TUI + Parallel Worktree Sub-Agents** — Per-entry cached Markdown rendering with 64-msg delta coalescing, interactive `/jobs`, `/memory`, `/diff`, `/sessions` (with `D` delete-all), `/rewind` (`e` Edit & Fork), direct mid-run sub-agent steering from dedicated tabs, and `isolation: "worktree"` detached git worktrees.
- **Built-In LSP, OS Sandbox & Hardened Security** — Zero-dependency LSP tool & auto-diagnostics (`rust-analyzer`, `tsserver`, `pyright`/`ruff`, `gopls`), macOS Seatbelt / Linux `bwrap` sandboxing, POSIX shell parser deny engine (blocking nested `${...}`/`$((...))` substitutions and `git grep -O`), DNS-pinned SSRF protection, workspace trust manifests (`tern trust`), and shadow-copy checkpoints (`tern undo`).

---

## CLI Commands

| Command | Purpose |
| --- | --- |
| `tern` | Launch the interactive coastal-tern TUI in the current directory |
| `tern -p "..."` | Run a single non-interactive prompt (supports piped stdin & `--max-cost`) |
| `tern --continue` / `--resume <id>` | Continue the latest session or resume a specific one |
| `tern --output-format json\|stream-json` | Emit structured JSON summary or real-time NDJSON events |
| `tern serve` | Start the coastal-tern web UI (`127.0.0.1:7433`, SVG `/stats`, Whisper STT, `--password`, `--bind`) |
| `tern acp` | Serve Agent Client Protocol (ACP) over stdio for T3 Code, Zed, and editor hosts |
| `tern providers` / `providers logout` | List grouped API & Local providers or forget stored credentials |
| `tern accounts` | Manage multiple API accounts per provider with automatic 429/quota failover |
| `tern stats [--json]` | View 14-day activity sparkline, provider/model/tool stats, and cache savings |
| `tern completions <shell>` | Generate shell completions (`bash`, `zsh`, `fish`, `powershell`) |
| `tern sessions` / `tern memory` | Search/manage saved sessions or persistent `.tern/memory/*.md` notes |
| `tern plugin` / `tern skill` / `tern theme` | Manage plugins, Claude/Agent Skills, or `~/.config/tern/theme.css` |
| `tern trust` / `tern untrust` | Trust or revoke out-of-repo SHA-256 workspace manifests |
| `tern balance` / `tern doctor` / `tern config` / `tern policy` | Check balance, environment health, redacted config, or permission rules |
| `tern undo` / `tern log` / `tern rpc` | Restore file checkpoints, inspect history, or run JSON-RPC sidecar |
| `tern version` / `tern update` / `tern uninstall` | Check version, self-update (SHA-256 verified), or uninstall cleanly |

---

## Keybindings & Slash Commands

| Shortcut / Command | What it does |
| --- | --- |
| `Ctrl+P` / `/model` / `/models` | Switch model (live `GET /models`, `f` free, `s` sort, `r` refresh) & reasoning effort |
| `/provider` / `/logout` / `/accounts` | Switch provider, log out (`x`/`Ctrl+X`), or manage multi-account failover |
| `/stats` / `/balance` | Interactive 3-tab usage/cache/provider dashboard & live multi-currency balance |
| `Shift+Tab` / `/effort` | Cycle reasoning effort (`none`, `low`, `high`, `max`) |
| `Ctrl+T` / `Ctrl+B` | Toggle thinking visibility / toggle right inspector sidebar |
| `Enter` (running) / `Ctrl+Enter` / `Ctrl+S` | Steer active turn mid-flight / queue follow-up / promote queued prompt |
| `Ctrl+O` / `/agents` | Open sub-agent tabs & steer running sub-agents directly from the composer |
| `Ctrl+Y` / `/yolo` / `/plan` | Toggle allow-all mode or read-only plan mode |
| `/sessions` (`d` / `D` / `f` / `r` / `search`) | Switch, search, fork, rename, delete, or delete all (`D`) sessions |
| `/rewind` (`e` Edit & Fork) / `/undo` | Restore file checkpoints or fork & edit an earlier turn's prompt |
| `/jobs` · `/memory` · `/diff` · `/ext` | Interactive background shell jobs, project memory, colored diff, and extensions |
| `/gh` · `/cf` · `/git` | GitHub PR/CI/issues/releases, Cloudflare Pages/Workers, and interactive Git panel |
| `Alt+C` / drag / right-click / `Ctrl+G` | Copy selection/entries or compose long prompts in `$EDITOR` |

---

## Configuration & Safety

Configuration merges in order: **`defaults < global < project < env < flags`**.

- **Global config, credentials & accounts**: `~/.config/tern/config.toml`, `pricing.toml`, `credentials.toml` (`0600`), `accounts.toml` (`0600`)
- **Project overrides**: `./.tern/config.toml`, `./.tern/memory/*.md`
- **Trust store**: `~/.config/tern/trusted_workspaces.json` (out-of-repo SHA-256 manifest covering `config.toml`, `mcp.toml`, `hooks.toml`, `plugins/`, `extensions/`, `agents/`)
- **Sessions**: `~/.local/share/tern/sessions/` (append-only JSONL, shared across TUI, Web UI, CLI, and T3 Code ACP)

---

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --no-deps -- -D warnings
cargo test --workspace
cargo build --release --bin tern
```

Looking for the archived Go codebase (`v0.8.1`)? See the [`archive/go-legacy`](https://github.com/DeadLaurin/tern/tree/archive/go-legacy) branch.

## License

[MIT](LICENSE)
