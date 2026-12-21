# tern-web (Cloudflare Workers)

> [!WARNING]
> **Experimental Preview** — this cloud edition lives on branch **`exp/wasm-cloudflare`**, separately from stable **`main`**.
>
> - Runs the agent **in-browser via Rust/WASM** against an **in-memory virtual workspace**: there are **no local `bash`, `git`, or LSP subprocesses**. Files live in browser memory + `localStorage` until you export them as a `.zip`.
> - APIs, Worker routes, storage format, and auth behavior **may change before graduation** to `main`.
> - See the [repository README](../README.md) or [`main`](https://github.com/DeadLaurin/tern/tree/main) for the stable native CLI / TUI / `tern serve` / ACP edition (`v1.0.1`).

Browser-hosted deployment of **tern** powered by a Rust/WebAssembly agent core (`wasm/`, crate `tern-wasm`) and a zero-dependency Cloudflare Workers backend (`src/worker.ts`) with Static Assets.

This edition is **self-contained under `cloudflare/`**: `cloudflare/Cargo.toml` is its own two-member Cargo workspace (for the WASM engine), independent of the native TUI/GUI workspace at the repository root. Nothing in the native `crates/tern-*` build depends on it.

## Architecture

- **Browser (Rust/WASM + Static Assets)**: The UI and agent engine run locally in the browser from `public/` (with compiled WASM bindings in `public/pkg/`). The workspace is virtual (in-browser memory + `localStorage`), not the local filesystem.
- **WASM engine (`wasm/`)**: Pure-Rust `tern-wasm` crate exposing `TernEngine` through `wasm-bindgen`. It owns its default CSS tokens (`wasm/src/theme.rs`) and compiles with no dependency on the native TUI/GUI workspace.
- **Cloudflare Worker (`src/worker.ts`)**:
  - Serves static assets from `env.ASSETS` with SPA fallback and strict security headers (`X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY`).
  - `GET /api/health` — reports runtime status and which providers have server-side fallback keys configured (booleans only; never returns secrets). When auth is enabled and the caller is signed out, the `server_keys` object is redacted.
  - `POST /api/proxy/chat` — streams SSE directly from upstream LLM APIs without buffering (supports OpenAI-compatible and native Anthropic dialects).
  - `POST /api/proxy/models` — fetches and normalizes `/models` catalogs for dynamic model selection.
  - `POST /api/proxy/fetch` — hardened web fetch proxy with SSRF protection, redirect validation (max 3 hops), a 2 MiB download cap, and HTML-to-text extraction.
  - `GET /api/auth/status`, `POST /api/auth/login`, `POST /api/auth/logout` — optional password authentication (see below).

## Prerequisites

- Rust toolchain with the WebAssembly target:
  ```bash
  rustup target add wasm32-unknown-unknown
  ```
- `wasm-bindgen-cli`:
  ```bash
  cargo install wasm-bindgen-cli
  ```
- *(Optional)* `wasm-opt` from [Binaryen](https://github.com/WebAssembly/binaryen) for smaller `.wasm` bundles (`build-wasm.sh` runs `wasm-opt -Oz` automatically when installed).
- Node.js 20+ and npm (for `wrangler` and TypeScript typechecking).

## Local Development

Get the experimental branch and run the Cloudflare edition locally:

```bash
git clone -b exp/wasm-cloudflare https://github.com/DeadLaurin/tern.git
cd tern/cloudflare
npm install
npm run build:wasm
npm run dev
```

`npm run dev` serves the browser UI at <http://localhost:8787>. `npm run build:wasm` builds the self-contained workspace at `cloudflare/Cargo.toml` and writes bindings to `public/pkg/`.

For local server-side keys or auth configuration during development, create an untracked `.dev.vars` file (ignored by `.gitignore`). For example:

```bash
DEEPSEEK_API_KEY=sk-...
TERN_AUTH_PASSWORD=choose-a-strong-password
```

## Deployment

Authenticate with Cloudflare once (`npx wrangler login`), then build and deploy in one command:

```bash
cd cloudflare
npm run deploy
```

Or run `npx wrangler deploy` directly after `npm run build:wasm`.

**Before deploying to a public URL**, read [Exposing to the Open Web & Local Authentication](#exposing-to-the-open-web--local-authentication) below — especially if you configure any server-side provider keys.

## Exposing to the Open Web & Local Authentication

### 1. Built-in Password Auth (`TERN_AUTH_PASSWORD`)

Set a password as a Worker secret to gate the proxy behind a sign-in screen:

```bash
cd cloudflare
npx wrangler secret put TERN_AUTH_PASSWORD
```

When `TERN_AUTH_PASSWORD` is set:

- **Protected routes**: `/api/proxy/chat`, `/api/proxy/models`, and `/api/proxy/fetch` require a valid session cookie; unauthenticated requests are rejected.
- **Redacted health**: `GET /api/health` redacts the `server_keys` field when signed out, so anonymous visitors cannot enumerate configured providers.
- **Cookies**: sessions are signed cookies set with `HttpOnly; SameSite=Strict; Secure` and an HMAC-SHA256 signature.
- **Signing secret (optional)**: by default the cookie signing key is derived from `TERN_AUTH_PASSWORD`. To use a dedicated HMAC-SHA256 signing key instead, set:
  ```bash
  npx wrangler secret put TERN_AUTH_SECRET
  ```
- **Session lifetime (optional)**: `TERN_AUTH_SESSION_HOURS` controls how long a signed-in session lasts. Default `168` (7 days), clamped to `1..720`.
  ```bash
  npx wrangler secret put TERN_AUTH_SESSION_HOURS
  ```
- **Hardening**: password verification is constant-time, state-changing auth/proxy requests are checked for same-origin (CSRF protection), and failed logins are rate-limited per Worker isolate (`429` with `Retry-After`).

**Auth endpoints:**

| Endpoint | Purpose |
| --- | --- |
| `GET /api/auth/status` | Reports whether auth is enabled and whether the caller is signed in |
| `POST /api/auth/login` | Verifies the password and sets the signed session cookie |
| `POST /api/auth/logout` | Clears the session cookie |

The browser UI shows a **Coastal-Tern sign-in screen** when auth is enabled and you are signed out, and a **Sign out** button once signed in.

### 2. Critical Security Warning for Server-Side Provider Keys

> [!CAUTION]
> **If you set any server-side provider secret (`DEEPSEEK_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENROUTER_API_KEY`, `GEMINI_API_KEY`, `XAI_API_KEY`, `GROQ_API_KEY`, `MISTRAL_API_KEY`, `TOGETHER_API_KEY`, etc.) on a public Cloudflare Workers URL, ALWAYS set `TERN_AUTH_PASSWORD` and/or put Cloudflare Access (Zero Trust) in front of your custom domain.** Otherwise anyone on the internet can use your Worker and spend your API credits.

- **With server secrets + public URL**: set `TERN_AUTH_PASSWORD`, and ideally also enable Cloudflare Access on the domain.
- **Pure BYOK mode (all provider secrets unset)**: visitors supply their own API keys in the browser (stored in `localStorage` and sent per request via `X-Tern-Api-Key`). `TERN_AUTH_PASSWORD` is optional in this mode, but still recommended for private team instances so your Worker proxy cannot be used as an open proxy.

### 3. Defense in Depth

Worker isolate memory rate-limiting is **best-effort** and does not share state across Cloudflare edge PoPs, so a distributed attacker can exceed per-isolate limits. For public production URLs:

- Add a **Cloudflare WAF Rate Limiting rule** on `/api/auth/login` (and optionally on `/api/proxy/*`).
- Or enable **Cloudflare Access (Zero Trust)** in front of the domain so only authenticated users reach the Worker at all.
- Use a long, unique `TERN_AUTH_PASSWORD` and rotate `TERN_AUTH_SECRET` if you suspect a compromise (rotating it invalidates all sessions).

## Hosting Modes

### 1. Pure BYOK (Default — Zero Server Secrets)

No secrets are required. Users enter their own API key in the browser UI; the frontend sends it per request via `X-Tern-Api-Key`. Keys are forwarded directly to the selected provider and are never stored or logged on Cloudflare.

### 2. Optional Keyless Public / Team Hosting

Configure one or more Worker secrets so visitors can chat without entering a key:

```bash
npx wrangler secret put DEEPSEEK_API_KEY
npx wrangler secret put OPENROUTER_API_KEY
npx wrangler secret put OPENAI_API_KEY
npx wrangler secret put ANTHROPIC_API_KEY
npx wrangler secret put GEMINI_API_KEY
npx wrangler secret put XAI_API_KEY
npx wrangler secret put GROQ_API_KEY
npx wrangler secret put MISTRAL_API_KEY
npx wrangler secret put TOGETHER_API_KEY
```

If a user also supplies `X-Tern-Api-Key`, their key takes precedence over the Worker secret.

To restrict `provider: "custom"` requests to specific HTTPS hosts, set:

```bash
npx wrangler secret put TERN_CUSTOM_ALLOWLIST
# Example value: llm.example.com, *.internal-gateway.example.org
```

**Remember:** keyless public hosting with server secrets on a public URL requires `TERN_AUTH_PASSWORD` (and/or Cloudflare Access) — see the security warning above.

## Security Notes

- **Authentication**: set `TERN_AUTH_PASSWORD` to require sign-in for proxy routes; cookies are `HttpOnly; SameSite=Strict; Secure`, signed with HMAC-SHA256, with constant-time password checks, same-origin CSRF validation, and per-isolate brute-force limits. For stronger protection, add Cloudflare Access and/or WAF rate limiting.
- **BYOK privacy**: User API keys sent in `X-Tern-Api-Key` are held only for the duration of the upstream `fetch()` call and never persisted to KV, R2, D1, or logs.
- **Strict origin allowlist**: All 9 built-in providers (`deepseek`, `openrouter`, `openai`, `claude`, `gemini`, `xai`, `groq`, `mistral`, `together`) are locked to their exact canonical HTTPS origins.
- **SSRF protection**: Custom provider URLs require `https://`, and both custom providers and `/api/proxy/fetch` reject loopback, RFC1918 private, CGNAT, link-local, cloud metadata (`169.254.169.254`, `metadata.google.internal`), IPv6 private/link-local/mapped-IPv4, `.local`, and `.internal` targets. Redirects on `/api/proxy/fetch` are manually validated at every hop (up to 3 hops), and redirects on auth-bearing chat/model requests are rejected.
- **Path traversal & header hardening**: `endpoint_path` must begin with `/` and cannot contain `..`, `://`, whitespace, query/fragment tokens, or encoded traversal sequences; caller-supplied `extra_headers` cannot override authentication or hop-by-hop headers.
