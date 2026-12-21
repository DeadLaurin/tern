# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users

- **Primary — Developers seeking a fast, minimalist coding agent:** Engineers working across local repositories and multiple LLM providers who want an instant, low-footprint coding agent without framework bloat or single-vendor lock-in.
- **Browser-first evaluators and lightweight users:** Developers trying or using `tern` directly from a browser without installing a local binary, working inside an in-memory virtual workspace with `.zip` export.
- **Self-hosters:** Individuals or small teams deploying a private, password-gated browser instance of `tern` on Cloudflare Workers using bring-your-own-key (BYOK) or server-side provider keys.

## Product Purpose

`tern` is a fast, minimalist coding agent written in pure Rust, spanning a native CLI/TUI, a local web workbench (`tern serve`), an ACP server (`tern acp` for T3 Code and editor hosts), an experimental Rust/WASM + Cloudflare Workers browser edition (`cloudflare/`), and a public website/installer (`docs/index.html` at `tern.disgusting.work`).

Success means a developer can open `tern` — locally or in the browser — connect any supported LLM provider, inspect diffs, usage, and cache efficiency clearly, and complete real coding tasks with minimal latency and zero unnecessary ceremony.

## Positioning

A single-binary, pure-Rust coding agent (`3.71 ms` startup, `12.21 MiB` binary, `8.43 MiB` RSS, zero GC pauses) crafted for DeepSeek with first-class support for native Anthropic Claude, OpenRouter, OpenAI, Google Gemini, xAI, and local LLMs — paired with zero-dependency static HTML/CSS/JS web surfaces and a Rust/WASM browser engine that runs the same core agent logic without a Node/React frontend toolchain.

## Operating Context

- **Surfaces in this repository:**
  - Native CLI / two-pane TUI (`crates/tern-tui`, `crates/tern-cli`)
  - Local `axum`/`tokio` web workbench (`crates/tern-serve/src/ui.html`, served on `127.0.0.1:7433`)
  - Experimental browser-hosted Rust/WASM + Cloudflare Workers web edition (`cloudflare/public/`, `cloudflare/src/worker.ts`, `cloudflare/wasm/` — self-contained Cargo workspace)
  - Public website and install scripts (`docs/index.html`, `docs/USE_CASES.md`, `tern.disgusting.work`)
- **Adjacent tools & workflows:** DeepSeek, Anthropic, OpenRouter, OpenAI, Gemini, xAI, Ollama/LM Studio, T3 Code / ACP hosts, Git/GitHub, Cloudflare Workers (`wrangler`), and browser `localStorage` + `.zip` archive workflows.

## Capabilities and Constraints

- **Zero-dependency static web frontend:** Web UIs (`cloudflare/public/`, `crates/tern-serve/src/ui.html`, `docs/index.html`) must remain plain static HTML/CSS/JS with no React or JS bundler build step, alongside compiled Rust/WASM where applicable.
- **Native capabilities (`main` / CLI / TUI / `tern serve` / `tern acp`):** Multi-provider streaming, multi-account automatic 429/quota failover, 3-tab `/stats` dashboard with 14-day activity and prompt-cache savings, parallel worktree-isolated sub-agents, Whisper voice input (`POST /api/transcribe`), built-in LSP diagnostics, OS sandboxing (Seatbelt / `bwrap`), workspace trust manifests, and file checkpoints (`tern undo`).
- **Cloudflare/WASM edition constraints (`exp/wasm-cloudflare`):** Agent runs in-browser via Rust/WASM against an in-memory + `localStorage` virtual workspace exportable as `.zip`; there is no local `bash`, `git`, or LSP subprocess execution. Cloudflare Worker provides static-asset hosting, SSRF-hardened web-fetch proxy (`/api/proxy/fetch`), streaming SSE LLM proxy (`/api/proxy/chat`, `/api/proxy/models`), and optional password auth (`TERN_AUTH_PASSWORD`) with signed `HttpOnly` cookies and signed-out redaction of server-side key status.
- **Security headers:** Cloudflare Worker enforces `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, and `X-Frame-Options: DENY`.
- **Undecided:** Formal accessibility compliance targets (e.g., WCAG level) and graduation timeline of `exp/wasm-cloudflare` to `main` are not yet set.

## Brand Commitments

- **Name:** `tern` (experimental cloud deployment package: `tern-web`).
- **Identity:** Coastal-tern identity, anchored by the existing mark at `assets/icon.svg` (also `docs/favicon.svg`, `cloudflare/public/favicon.svg`) and the ASCII tern mark in `README.md`.
- **Voice & stance:** Minimalist, fast, technical, transparent, and unbloated.

## Evidence on Hand

- **Measured v1.0.0 benchmarks (`README.md`, `assets/benchmarks-v1.svg`):** Apple Silicon (`darwin/arm64`) stripped release medians — `3.71 ms` `tern --version` (`3.99 ms` p95), `3.66 ms` `tern --help`, `1.0 ms` workspace repo-map index (209 files), `8.43 MiB` peak RSS, `12.21 MiB` stripped release binary, O(1) cached TUI streaming render, `1,303` automated tests, `0` clippy warnings.
- **Brand assets:** `assets/icon.svg`, `assets/benchmarks-v1.svg`, `docs/favicon.svg`, `cloudflare/public/favicon.svg`.
- **Documentation & real copy:** `README.md`, `cloudflare/README.md`, `docs/USE_CASES.md`, `CHANGELOG.md`.
- **Absences (do not fabricate):** No customer testimonials, user counts, enterprise logos, third-party press quotes, or paid pricing tiers exist in the repository.

## Product Principles

1. **Speed and low footprint are product features:** Keep interfaces responsive and lightweight; never introduce heavy frontend dependencies or sluggish abstractions.
2. **Provider freedom without lock-in:** Treat multi-provider switching, local LLMs, BYOK, and multi-account failover as first-class workflows.
3. **Minimalism with operational depth:** Stay uncluttered at rest while keeping power-user diagnostics (diffs, `/stats`, cache savings, sub-agents, auth/key status) immediately inspectable.
4. **Honesty about boundaries and security:** Make execution limits (virtual workspace vs. local repo), auth state, and key handling explicit and verifiable.
