# tern Use Cases & Integration Playbook

`tern` is a single native Rust binary that runs identically as a terminal TUI, a web workbench, a headless CLI/CI tool, and an **Agent Client Protocol (ACP)** backend for hosts like **T3 Code** and **Zed**. Because every mode shares the same config, credentials, account failover store, skills, MCP servers, and JSONL session ledger, your sessions and statistics stay unified no matter where you work.

---

## 1. Bringing Everything into T3 Code (ACP + Full Statistics + Web Dashboard)

### A. Run `tern` as an ACP Provider inside T3 Code

`tern acp` implements the Agent Client Protocol over stdio (`JSON-RPC 2.0`) with:
- Streaming text, reasoning/thinking blocks, and structured tool-call updates
- Live model switching (`session/set_model`), permission modes (`ask`, `auto-edit`, `yolo`, `plan`), and reasoning effort (`none`, `low`, `high`, `max`)
- Automatic multi-provider model catalogs (DeepSeek, OpenRouter, OpenAI, native Anthropic Claude, Gemini, xAI, Groq, Mistral, Together, Ollama, LM Studio)
- Automatic multi-account failover (`accounts.toml`) when a key hits `429` or quota limits
- Shared workspace instructions (`AGENTS.md`, `TERN.md`), `.claude/skills` / `.agents/skills`, project `.tern/config.toml`, and trusted MCP servers

Register `tern acp` as a custom ACP command in T3 Code (or launch with explicit provider/model flags):

```json
{
  "name": "tern",
  "command": "tern",
  "args": ["acp"]
}
```

Want dedicated T3 Code profiles per provider (e.g. DeepSeek vs. native Claude vs. OpenRouter vs. local Ollama)? Register separate command entries:

```json
[
  { "name": "tern (DeepSeek)", "command": "tern", "args": ["acp", "--provider", "deepseek", "--model", "deepseek-flash"] },
  { "name": "tern (Claude)",   "command": "tern", "args": ["acp", "--provider", "claude", "--model", "claude-sonnet-4-5"] },
  { "name": "tern (OpenRouter)", "command": "tern", "args": ["acp", "--provider", "openrouter", "--model", "anthropic/claude-sonnet-4"] },
  { "name": "tern (Local Ollama)", "command": "tern", "args": ["acp", "--local"] }
]
```

> **Tip:** Make sure `tern` is on your `PATH` (or use the full path such as `~/.local/bin/tern` or `./target/release/tern`).

---

### B. Bringing All Statistics into T3 Code

Every turn run through **TUI (`tern`)**, **Web UI (`tern serve`)**, **Headless (`tern -p`)**, or **T3 Code (`tern acp`)** appends structured token, cache-hit, cost, tool-call, and sub-agent records into the same local JSONL session store (`~/.local/share/tern/sessions/` on Linux/macOS).

You can bring those statistics into T3 Code in **three complementary ways**:

#### 1. Native Real-Time ACP Usage + `session/stats`
- **Per-turn telemetry (`usageUpdate` + `PromptResult._meta`)**: Every prompt turn streams live `inputTokens`, `outputTokens`, `totalTokens`, `cachedReadTokens`, `thoughtTokens`, `costUsd`, `totalCostUsd`, `contextTokens`, `contextWindow`, `cacheHitRate`, `tokensPerSec`, `steps`, `toolCalls`, and `durationMs`.
- **Full environment + session rollup (`session/stats`)**: Calling the ACP JSON-RPC method `session/stats` returns BOTH the live session breakdown AND the full cross-session environment rollup:

```json
{
  "sessionId": "20261205T194902-71dc7f59",
  "provider": "deepseek",
  "model": "deepseek-flash",
  "usage": { "prompt_tokens": 28987, "completion_tokens": 412, "prompt_cache_hit_tokens": 15360 },
  "totalCostUsd": 0.0023,
  "cacheHitRate": 0.53,
  "contextTokens": 12480,
  "contextWindow": 1000000,
  "sessionBreakdown": {
    "tools": [{ "name": "bash", "calls": 3, "errors": 0 }],
    "subagents": []
  },
  "store": {
    "SessionCount": 78,
    "SubagentCount": 24,
    "TurnCount": 1979,
    "CacheHitRate": 0.989,
    "TotalCostUSD": 2.251,
    "EstimatedCacheSavingsUSD": 142.62,
    "Daily": [
      { "Date": "2026-12-05", "Turns": 42, "Sessions": 4, "PromptTokens": 4200000, "CachedTokens": 4110000, "CompletionTokens": 18200, "TotalTokens": 4218200, "CostUSD": 0.08 }
    ],
    "Providers": [
      { "Provider": "deepseek", "Sessions": 78, "Turns": 1979, "CostUSD": 2.251, "CacheHitRate": 0.989 }
    ],
    "TopTools": [
      { "Tool": "bash", "Calls": 1673, "Errors": 2 }
    ],
    "Models": [ ... ],
    "Sessions": [ ... ]
  }
}
```

#### 2. Visual Interactive `/stats` Dashboard inside T3 Code's Preview Pane
Start `tern serve` as a T3 Code project script (or background daemon) and open it right inside T3 Code's Preview tab:

```sh
tern serve --port 7433
# Open http://127.0.0.1:7433 in T3 Code Preview → click 📊 Stats
```

You get a 3-tab SVG dashboard covering:
- **This Session**: KPI cards, SVG cache-hit ring, per-tool call/error bars, per-subagent cost/token breakdown
- **Entire Environment**: 14-day stacked prompt/cached/completion SVG chart with hover tooltips, provider breakdown, model bars, top tools, and estimated prompt-cache savings
- **Providers & Accounts**: API provider breakdown, multi-account pools, cooldown status, and auto-failover toggles

You can also query the exact same JSON endpoint directly from any script or T3 Code agent:

```sh
curl -s http://127.0.0.1:7433/api/stats/full | jq .
```

#### 3. Instant CLI / Agent-Queryable Stats JSON (`tern stats --json`)
Any agent inside T3 Code (including Claude, Codex, Gemini, or Tern itself) can pull live stats or build custom charts from a single fast command:

```sh
# Human-readable terminal dashboard (with 14-day Unicode sparkline, By Provider, Top Tools, Cache Savings)
tern stats

# Machine-readable JSON for T3 Code charts, dashboards, or reports
tern stats --json
```

#### 4. Auto-Sync Workspace Setup in T3 Code Project Scripts
In T3 Code **Project Settings → Scripts**, add a saved script to inspect or serve Tern alongside your repo:

| Script Name | Command | Preview URL |
| --- | --- | --- |
| Tern Web & Stats | `tern serve --port 7433` | `http://127.0.0.1:7433` |
| Tern Stats Summary | `tern stats` | — |
| Tern Health Check | `tern doctor` | — |

---

## 2. Terminal Daily Driver (`tern`)

Launch `tern` in any git repository for the zero-latency two-pane coastal-tern TUI:

```sh
cd your-project
tern
```

### Power Workflows
- **Switch providers & models live**: `/provider` (categorized **API Providers** + **Local LLMs & Custom**) and `/models` (or `Ctrl+P`, with live `GET /models` refresh, `f` free-only filter for OpenRouter, `s` sort by free/price/context/name, `←`/`→` reasoning effort).
- **Log out & switch keys without leaving the TUI**: `/logout` or press `x` / `Ctrl+X` inside `/provider`.
- **Visual analytics right in the terminal**: `/stats` opens the interactive 3-tab `StatsModal` (`Tab` / `←` / `→` / `1`–`3` between **This Session**, **Environment (All)** with 14-day sparkline & bar charts, and **Providers & Accounts**).
- **Edit & Fork any earlier turn**: open `/rewind`, highlight a turn, press **`e`** to restore files to that checkpoint, fork the conversation, and prefill your original prompt in the editor to iterate cleanly.
- **Parallel sub-agents + mid-run steering**: press `Ctrl+O` (or click a sub-agent in the sidebar) to open its dedicated tab, and **type directly into the composer while inside a running sub-agent tab** to steer that sub-agent live (`Esc` returns to Main). Sub-agents can also run with `isolation: "worktree"` in detached git worktrees so parallel edits never collide.
- **Interactive panels**: `/jobs` (inspect/kill background shell jobs), `/memory` (add/view/delete project & global notes), `/diff` (syntax-colored git diff), `/git`, `/gh`, `/cf`.

---

## 3. Browser, Tablet & Remote Workbench (`tern serve`)

Run `tern` in a browser on localhost or across your LAN / Tailscale:

```sh
# Localhost (no password needed)
tern serve

# Accessible on your LAN / phone / tablet (auto-generates a strong password)
tern serve --bind 0.0.0.0 --port 7433

# Custom password
TERN_SERVE_PASSWORD="your-passphrase" tern serve --bind 0.0.0.0
```

### Voice Input Setup (Fixing `"Voice input: network"`)
Browser Web Speech API (`webkitSpeechRecognition`) sends audio to Google/Apple cloud speech servers, which Brave, Arc, Electron (T3 Code preview), Firefox, and non-HTTPS LAN pages block with a `"network"` error.

`tern serve` solves this with **built-in server-side Whisper transcription (`POST /api/transcribe`)** using `MediaRecorder`:

| Option | Env / Credential | Model Used | Works In |
| --- | --- | --- | --- |
| **Groq Whisper** *(fastest)* | `GROQ_API_KEY` (or saved Groq key) | `whisper-large-v3-turbo` | Every browser (Chrome, Brave, Arc, Safari, Firefox, Electron, LAN) |
| **OpenAI Whisper** | `OPENAI_API_KEY` (or saved OpenAI key) | `whisper-1` | Every browser |
| **Local / Custom Whisper** | `TERN_STT_URL=http://localhost:8000/v1` *(optional `TERN_STT_API_KEY`, `TERN_STT_MODEL`)* | Custom (e.g. `faster-whisper-server`, `whisper.cpp`) | Every browser, 100% offline |
| **Browser Speech Fallback** | None | Browser `SpeechRecognition` | Chrome / Safari on `localhost` or HTTPS |

Once any of `GROQ_API_KEY`, `OPENAI_API_KEY`, or `TERN_STT_URL` is set, the 🎙 mic button in `tern serve` automatically switches to local `MediaRecorder` + `/api/transcribe` — click once to record, click again to transcribe straight into the composer.

---

## 4. Multi-Provider & Multi-Account Automatic Failover

`tern` supports **9 API providers** (including native Anthropic Messages API with prompt caching!) and **2 Local LLM runtimes** + custom OpenAI-compatible endpoints:

```sh
# View all grouped providers and which keys are configured
tern providers

# Switch providers from the CLI
tern --provider deepseek --model deepseek-flash
tern --provider claude --model claude-sonnet-4-5
tern --provider openrouter --model anthropic/claude-sonnet-4
tern --provider openai --model gpt-4.1
tern --provider gemini --model gemini-2.5-flash
tern --provider xai --model grok-3
tern --local                           # Ollama at http://localhost:11434/v1
```

### Adding Backup Accounts for Automatic Usage-Limit Takeover
When you have multiple API keys for the same provider (for example, a primary + backup Gemini, OpenRouter, OpenAI, Claude, or DeepSeek key), add them to `tern`'s encrypted-permission (`0600`) account pool:

```sh
# Add primary & backup keys
tern accounts add gemini "Personal" --api-key "$GEMINI_KEY_1"
tern accounts add gemini "Work"     --api-key "$GEMINI_KEY_2"

# Inspect accounts (keys are always masked as ••••1234)
tern accounts

# Enable automatic failover (ON by default when 2+ accounts exist)
tern accounts failover gemini on

# Switch active account, clear a cooldown, or log out
tern accounts use gemini work
tern accounts reset-cooldown gemini personal
tern accounts logout gemini personal
tern providers logout gemini
```

When the active account hits HTTP `429`, `529`, or a quota/rate-limit error before streaming starts, `FailoverProvider` automatically puts that account into cooldown (persisted in `~/.config/tern/accounts.toml`), switches to the next healthy account, and transparently retries the turn. You can manage the exact same accounts visually in TUI (`/accounts`) and Web UI (**Accounts & Failover**).

---

## 5. Headless Automation, Unix Pipes & CI (`tern -p`, `--json`, `tern rpc`)

### One-Shot Prompts & Pipes
```sh
# Code review directly from git diff
git diff main...HEAD | tern -p --plan "review for bugs, races, and missing edge cases"

# Explain a failing test log
cargo test 2>&1 | tern -p "identify the root cause and minimal fix"

# Cap spend on automated runs
tern -p --max-cost 0.25 --max-steps 15 "add unit tests for src/parser.rs"
```

### Structured Machine Output (`--json` / `--output-format stream-json`)
```sh
# Single JSON summary object (text, usage, cost_usd, session_id)
tern --output-format json -p "list all public endpoints in crates/tern-serve" | jq .

# Real-time NDJSON event stream
tern --output-format stream-json -p "refactor error types"
```

### Long-Lived JSON-RPC Sidecar (`tern rpc`)
```sh
tern rpc
```
Useful for editor plugins, desktop wrappers, or custom orchestrators that want persistent multi-turn sessions over stdin/stdout without ACP.

---

## 6. Shell Completions & Productivity Setup

Generate native completions for your shell (sub-5 ms binary):

```sh
# Zsh
tern completions zsh > "${fpath[1]}/_tern"

# Bash
tern completions bash > ~/.local/share/bash-completion/completions/tern

# Fish
tern completions fish > ~/.config/fish/completions/tern.fish

# PowerShell
tern completions powershell | Out-String | Invoke-Expression
```

### Environment Health & Diagnostics
```sh
tern doctor          # Checks config, provider key, git, shell, repo index speed, LSPs, skills, MCP
tern doctor --json   # Secret-free JSON health report
tern config          # Merged effective config (keys redacted)
tern policy          # Active permission mode & shell deny rules
```
