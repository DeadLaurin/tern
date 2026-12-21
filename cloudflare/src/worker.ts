/**
 * tern-web Cloudflare Worker
 *
 * Pure Fetch/Workers TypeScript (zero runtime npm dependencies):
 * - Serves static assets (WASM + web UI) from `env.ASSETS` with SPA fallback.
 * - Proxies streaming LLM chat completions (`/api/proxy/chat`) and model
 *   discovery (`/api/proxy/models`) with strict origin allowlists and SSRF guards.
 * - Provides a hardened web fetch proxy (`/api/proxy/fetch`) for browser tools.
 * - Supports both pure BYOK (`X-Tern-Api-Key` header, never stored) and optional
 *   keyless hosting via Worker secrets.
 */

export interface Env {
  ASSETS: Fetcher;
  DEEPSEEK_API_KEY?: string;
  OPENROUTER_API_KEY?: string;
  OPENAI_API_KEY?: string;
  ANTHROPIC_API_KEY?: string;
  GEMINI_API_KEY?: string;
  XAI_API_KEY?: string;
  GROQ_API_KEY?: string;
  MISTRAL_API_KEY?: string;
  TOGETHER_API_KEY?: string;
  TERN_CUSTOM_ALLOWLIST?: string;
  TERN_AUTH_PASSWORD?: string;
  TERN_AUTH_SECRET?: string;
  TERN_AUTH_SESSION_HOURS?: string;
}

export type BuiltinProvider =
  | "deepseek"
  | "openrouter"
  | "openai"
  | "claude"
  | "gemini"
  | "xai"
  | "groq"
  | "mistral"
  | "together";

export type ProviderId = BuiltinProvider | "custom";

type SecretBindingKey =
  | "DEEPSEEK_API_KEY"
  | "OPENROUTER_API_KEY"
  | "OPENAI_API_KEY"
  | "ANTHROPIC_API_KEY"
  | "GEMINI_API_KEY"
  | "XAI_API_KEY"
  | "GROQ_API_KEY"
  | "MISTRAL_API_KEY"
  | "TOGETHER_API_KEY";

interface ProviderSpec {
  readonly id: BuiltinProvider;
  readonly origin: string;
  readonly defaultBaseUrl: string;
  readonly secretKey: SecretBindingKey;
  readonly defaultDialect: "openai" | "anthropic";
}

export const BUILTIN_PROVIDERS: Readonly<Record<BuiltinProvider, ProviderSpec>> = {
  deepseek: {
    id: "deepseek",
    origin: "https://api.deepseek.com",
    defaultBaseUrl: "https://api.deepseek.com",
    secretKey: "DEEPSEEK_API_KEY",
    defaultDialect: "openai",
  },
  openrouter: {
    id: "openrouter",
    origin: "https://openrouter.ai",
    defaultBaseUrl: "https://openrouter.ai/api/v1",
    secretKey: "OPENROUTER_API_KEY",
    defaultDialect: "openai",
  },
  openai: {
    id: "openai",
    origin: "https://api.openai.com",
    defaultBaseUrl: "https://api.openai.com/v1",
    secretKey: "OPENAI_API_KEY",
    defaultDialect: "openai",
  },
  claude: {
    id: "claude",
    origin: "https://api.anthropic.com",
    defaultBaseUrl: "https://api.anthropic.com/v1",
    secretKey: "ANTHROPIC_API_KEY",
    defaultDialect: "anthropic",
  },
  gemini: {
    id: "gemini",
    origin: "https://generativelanguage.googleapis.com",
    defaultBaseUrl: "https://generativelanguage.googleapis.com/v1beta/openai",
    secretKey: "GEMINI_API_KEY",
    defaultDialect: "openai",
  },
  xai: {
    id: "xai",
    origin: "https://api.x.ai",
    defaultBaseUrl: "https://api.x.ai/v1",
    secretKey: "XAI_API_KEY",
    defaultDialect: "openai",
  },
  groq: {
    id: "groq",
    origin: "https://api.groq.com",
    defaultBaseUrl: "https://api.groq.com/openai/v1",
    secretKey: "GROQ_API_KEY",
    defaultDialect: "openai",
  },
  mistral: {
    id: "mistral",
    origin: "https://api.mistral.ai",
    defaultBaseUrl: "https://api.mistral.ai/v1",
    secretKey: "MISTRAL_API_KEY",
    defaultDialect: "openai",
  },
  together: {
    id: "together",
    origin: "https://api.together.xyz",
    defaultBaseUrl: "https://api.together.xyz/v1",
    secretKey: "TOGETHER_API_KEY",
    defaultDialect: "openai",
  },
};

const ANTHROPIC_VERSION = "2023-06-01";
const ANTHROPIC_BETA = "prompt-caching-2024-07-31";
const DEFAULT_OPENROUTER_REFERER = "https://tern.disgusting.work";
const OPENROUTER_TITLE = "tern";

const DEFAULT_FETCH_MAX_CHARS = 24_000;
const HARD_FETCH_MAX_CHARS = 64_000;
const MAX_FETCH_BYTES = 2 * 1024 * 1024; // 2 MiB
const MAX_FETCH_REDIRECTS = 3;
const MAX_ERROR_BODY_BYTES = 256 * 1024;
const MAX_MODELS_BODY_BYTES = 8 * 1024 * 1024;
const MAX_REQUEST_JSON_BYTES = 4 * 1024 * 1024;

const FORBIDDEN_EXTRA_HEADERS = new Set([
  "authorization",
  "x-api-key",
  "host",
  "connection",
  "keep-alive",
  "transfer-encoding",
  "upgrade",
  "content-length",
  "content-type",
  "cookie",
  "proxy-authorization",
  "proxy-connection",
  "te",
  "trailer",
  "x-forwarded-for",
  "x-forwarded-host",
  "x-forwarded-proto",
  "x-real-ip",
]);

interface ChatProxyRequest {
  provider: string;
  dialect?: string;
  base_url?: string;
  endpoint_path: string;
  extra_headers?: Record<string, string>;
  body: unknown;
}

interface ModelsProxyRequest {
  provider: string;
  base_url?: string;
}

interface FetchProxyRequest {
  url: string;
  max_chars?: number;
}

export interface NormalizedModel {
  id: string;
  context_length?: number;
  prompt_per_m?: number;
  output_per_m?: number;
  is_free?: boolean;
}

// ---------------------------------------------------------------------------
// Response helpers & security headers
// ---------------------------------------------------------------------------

function applySecurityHeaders(headers: Headers): void {
  headers.set("X-Content-Type-Options", "nosniff");
  headers.set("Referrer-Policy", "no-referrer");
  headers.set("X-Frame-Options", "DENY");
}

function withSecurityHeaders(response: Response): Response {
  const headers = new Headers(response.headers);
  applySecurityHeaders(headers);
  return new Response(response.body, {
    status: response.status,
    statusText: response.statusText,
    headers,
  });
}

function jsonResponse(
  payload: unknown,
  status = 200,
  extraHeaders?: Record<string, string>,
): Response {
  const headers = new Headers({
    "Content-Type": "application/json; charset=utf-8",
    "Cache-Control": "no-store",
  });
  if (extraHeaders) {
    for (const [k, v] of Object.entries(extraHeaders)) {
      headers.set(k, v);
    }
  }
  applySecurityHeaders(headers);
  return new Response(JSON.stringify(payload), { status, headers });
}

function errorResponse(message: string, status: number, extraHeaders?: Record<string, string>): Response {
  return jsonResponse({ error: message }, status, extraHeaders);
}

// ---------------------------------------------------------------------------
// Input sanitization & key resolution
// ---------------------------------------------------------------------------

function normalizeProvider(raw: unknown): ProviderId | null {
  if (typeof raw !== "string") return null;
  const key = raw.trim().toLowerCase();
  if (key === "anthropic") return "claude";
  if (key === "custom") return "custom";
  if (key in BUILTIN_PROVIDERS) {
    return key as BuiltinProvider;
  }
  return null;
}

function sanitizeHeaderToken(raw: string | null | undefined): string {
  if (!raw) return "";
  // Keep only printable ASCII non-space characters (0x21..0x7e) so headers are always valid.
  let out = "";
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i);
    if (code >= 0x21 && code <= 0x7e) {
      out += raw[i];
    }
  }
  return out;
}

function resolveApiKey(
  request: Request,
  provider: ProviderId,
  env: Env,
): string | null {
  const userKey = sanitizeHeaderToken(request.headers.get("X-Tern-Api-Key"));
  if (userKey.length > 0) {
    return userKey;
  }
  if (provider !== "custom") {
    const secretName = BUILTIN_PROVIDERS[provider].secretKey;
    const serverKey = sanitizeHeaderToken(env[secretName]);
    if (serverKey.length > 0) {
      return serverKey;
    }
  }
  return null;
}

function hasServerKey(env: Env, provider: BuiltinProvider): boolean {
  const secretName = BUILTIN_PROVIDERS[provider].secretKey;
  return sanitizeHeaderToken(env[secretName]).length > 0;
}

async function readJsonBody<T>(request: Request): Promise<{ ok: true; data: T } | { ok: false; response: Response }> {
  const contentLength = request.headers.get("content-length");
  if (contentLength) {
    const parsedLength = Number(contentLength);
    if (Number.isFinite(parsedLength) && parsedLength > MAX_REQUEST_JSON_BYTES) {
      return { ok: false, response: errorResponse("Request body too large.", 413) };
    }
  }

  let text: string;
  try {
    const { bytes, truncated } = await readStreamLimited(request.body, MAX_REQUEST_JSON_BYTES);
    if (truncated) {
      return { ok: false, response: errorResponse("Request body too large.", 413) };
    }
    text = new TextDecoder("utf-8", { fatal: false, ignoreBOM: false }).decode(bytes);
  } catch {
    return { ok: false, response: errorResponse("Failed to read request body.", 400) };
  }

  if (!text.trim()) {
    return { ok: false, response: errorResponse("Empty JSON request body.", 400) };
  }

  try {
    const data = JSON.parse(text) as T;
    if (data === null || typeof data !== "object" || Array.isArray(data)) {
      return { ok: false, response: errorResponse("Request body must be a JSON object.", 400) };
    }
    return { ok: true, data };
  } catch {
    return { ok: false, response: errorResponse("Invalid JSON in request body.", 400) };
  }
}

// ---------------------------------------------------------------------------
// Strict SSRF protection
// ---------------------------------------------------------------------------

function parseIpv4(host: string): [number, number, number, number] | null {
  const parts = host.split(".");
  if (parts.length !== 4) return null;
  const octets: number[] = [];
  for (const part of parts) {
    if (!/^\d{1,3}$/.test(part)) return null;
    const n = Number(part);
    if (!Number.isInteger(n) || n < 0 || n > 255) return null;
    octets.push(n);
  }
  return [octets[0], octets[1], octets[2], octets[3]];
}

function isBlockedIpv4(octets: [number, number, number, number]): boolean {
  const [a, b, c] = octets;
  if (a === 0) return true; // 0.0.0.0/8 (unspecified / "this network")
  if (a === 10) return true; // 10.0.0.0/8 (RFC1918 private)
  if (a === 100 && b >= 64 && b <= 127) return true; // 100.64.0.0/10 (CGNAT)
  if (a === 127) return true; // 127.0.0.0/8 (loopback)
  if (a === 169 && b === 254) return true; // 169.254.0.0/16 (link-local & cloud metadata)
  if (a === 172 && b >= 16 && b <= 31) return true; // 172.16.0.0/12 (RFC1918 private)
  if (a === 192 && b === 0 && c === 0) return true; // 192.0.0.0/24 (IETF protocol)
  if (a === 192 && b === 0 && c === 2) return true; // 192.0.2.0/24 (TEST-NET-1)
  if (a === 192 && b === 168) return true; // 192.168.0.0/16 (RFC1918 private)
  if (a === 198 && (b === 18 || b === 19)) return true; // 198.18.0.0/15 (benchmark)
  if (a === 198 && b === 51 && c === 100) return true; // 198.51.100.0/24 (TEST-NET-2)
  if (a === 203 && b === 0 && c === 113) return true; // 203.0.113.0/24 (TEST-NET-3)
  if (a >= 224) return true; // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved & broadcast
  return false;
}

function parseIpv6Groups(raw: string): number[] | null {
  if (!raw.includes(":")) return null;
  if (raw.includes("%")) return null; // Reject zone IDs

  let input = raw.toLowerCase();
  // Handle dotted-quad tail like ::ffff:127.0.0.1
  const lastColon = input.lastIndexOf(":");
  const tail = input.slice(lastColon + 1);
  if (tail.includes(".")) {
    const ipv4 = parseIpv4(tail);
    if (!ipv4) return null;
    const hi = ((ipv4[0] << 8) | ipv4[1]).toString(16);
    const lo = ((ipv4[2] << 8) | ipv4[3]).toString(16);
    input = `${input.slice(0, lastColon + 1)}${hi}:${lo}`;
  }

  const halves = input.split("::");
  if (halves.length > 2) return null;

  const parseSide = (side: string): number[] | null => {
    if (side === "") return [];
    const parts = side.split(":");
    const nums: number[] = [];
    for (const part of parts) {
      if (!/^[0-9a-f]{1,4}$/.test(part)) return null;
      nums.push(parseInt(part, 16));
    }
    return nums;
  };

  if (halves.length === 1) {
    const groups = parseSide(halves[0]);
    return groups && groups.length === 8 ? groups : null;
  }

  const left = parseSide(halves[0]);
  const right = parseSide(halves[1]);
  if (!left || !right) return null;
  const missing = 8 - (left.length + right.length);
  if (missing < 1) return null;
  return [...left, ...new Array<number>(missing).fill(0), ...right];
}

function isBlockedIpv6(groups: number[]): boolean {
  const [g0, g1, g2, g3, g4, g5, g6, g7] = groups;

  // :: (unspecified) and ::1 (loopback)
  const firstSevenZero =
    g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0 && g6 === 0;
  if (firstSevenZero && (g7 === 0 || g7 === 1)) return true;

  // fc00::/7 (unique local addresses fc00:: - fdff::)
  if ((g0 & 0xfe00) === 0xfc00) return true;

  // fe80::/10 (link-local) and fec0::/10 (deprecated site-local)
  if ((g0 & 0xffc0) === 0xfe80 || (g0 & 0xffc0) === 0xfec0) return true;

  // ff00::/8 (multicast)
  if ((g0 & 0xff00) === 0xff00) return true;

  // 100::/64 (discard-only)
  if (g0 === 0x0100 && g1 === 0 && g2 === 0 && g3 === 0) return true;

  // 2001:db8::/32 (documentation)
  if (g0 === 0x2001 && g1 === 0x0db8) return true;

  // ::ffff:0:0/96 (IPv4-mapped IPv6)
  if (g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0xffff) {
    const embedded: [number, number, number, number] = [
      (g6 >> 8) & 0xff,
      g6 & 0xff,
      (g7 >> 8) & 0xff,
      g7 & 0xff,
    ];
    return isBlockedIpv4(embedded);
  }

  // ::/96 (deprecated IPv4-compatible IPv6)
  if (g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0) {
    const embedded: [number, number, number, number] = [
      (g6 >> 8) & 0xff,
      g6 & 0xff,
      (g7 >> 8) & 0xff,
      g7 & 0xff,
    ];
    return isBlockedIpv4(embedded);
  }

  // 64:ff9b::/96 (NAT64 well-known prefix)
  if (g0 === 0x0064 && g1 === 0xff9b && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0) {
    const embedded: [number, number, number, number] = [
      (g6 >> 8) & 0xff,
      g6 & 0xff,
      (g7 >> 8) & 0xff,
      g7 & 0xff,
    ];
    return isBlockedIpv4(embedded);
  }

  // 2002::/16 (6to4 embeds IPv4 in g1..g2)
  if (g0 === 0x2002) {
    const embedded: [number, number, number, number] = [
      (g1 >> 8) & 0xff,
      g1 & 0xff,
      (g2 >> 8) & 0xff,
      g2 & 0xff,
    ];
    return isBlockedIpv4(embedded);
  }

  return false;
}

export function isBlockedHostname(rawHostname: string): boolean {
  let host = rawHostname.trim().toLowerCase();
  if (!host) return true;

  // Strip IPv6 brackets from URL.hostname (e.g. "[::1]").
  if (host.startsWith("[") && host.endsWith("]")) {
    host = host.slice(1, -1);
  }

  // Strip trailing DNS root dot(s) ("localhost." -> "localhost").
  while (host.endsWith(".")) {
    host = host.slice(0, -1);
  }
  if (!host) return true;

  // Reject zone IDs or whitespace/control chars in hostnames.
  if (host.includes("%") || /[\s\x00-\x1f\x7f]/.test(host)) {
    return true;
  }

  // Blocked hostnames and internal/local suffixes.
  if (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host === "local" ||
    host.endsWith(".local") ||
    host === "internal" ||
    host.endsWith(".internal") ||
    host === "localdomain" ||
    host.endsWith(".localdomain") ||
    host === "metadata" ||
    host === "metadata.goog" ||
    host === "metadata.google.internal" ||
    host === "instance-data"
  ) {
    return true;
  }

  // IPv6 check.
  if (host.includes(":")) {
    const groups = parseIpv6Groups(host);
    // Any unparseable colon-bearing host is rejected defensively.
    return groups === null ? true : isBlockedIpv6(groups);
  }

  // IPv4 check.
  const ipv4 = parseIpv4(host);
  if (ipv4) {
    return isBlockedIpv4(ipv4);
  }

  // Reject single-label numeric or hex/octal IP obfuscations (e.g., 2130706433, 0x7f000001).
  if (/^(0x[0-9a-f]+|\d+)$/.test(host)) {
    return true;
  }

  // Require at least one dot for public DNS hostnames (blocks bare internal names like "redis").
  if (!host.includes(".")) {
    return true;
  }

  return false;
}

export function matchesCustomAllowlist(url: URL, allowlistRaw: string | undefined): boolean {
  if (!allowlistRaw || !allowlistRaw.trim()) {
    return true;
  }
  const entries = allowlistRaw
    .split(/[\s,]+/)
    .map((entry) => entry.trim().toLowerCase())
    .filter(Boolean);

  if (entries.length === 0) {
    return true;
  }

  const hostname = url.hostname.toLowerCase().replace(/\.+$/, "");
  const hostWithPort = url.host.toLowerCase();
  const origin = url.origin.toLowerCase();

  for (const entry of entries) {
    if (entry.startsWith("https://")) {
      try {
        if (new URL(entry).origin.toLowerCase() === origin) {
          return true;
        }
      } catch {
        continue;
      }
      continue;
    }

    const normalized = entry.replace(/\.+$/, "");
    if (normalized.startsWith("*.")) {
      const suffix = normalized.slice(1); // ".example.com"
      if (suffix.length > 1 && hostname.endsWith(suffix) && hostname.length > suffix.length) {
        return true;
      }
      continue;
    }

    if (normalized.includes(":")) {
      if (hostWithPort === normalized) return true;
    } else if (hostname === normalized) {
      return true;
    }
  }

  return false;
}

export function validateEndpointPath(endpointPath: unknown): { ok: true; path: string } | { ok: false; error: string } {
  if (typeof endpointPath !== "string") {
    return { ok: false, error: "endpoint_path must be a string." };
  }
  if (!endpointPath.startsWith("/")) {
    return { ok: false, error: "endpoint_path must start with '/'." };
  }
  if (
    endpointPath.length > 512 ||
    endpointPath.includes("..") ||
    endpointPath.includes("://") ||
    endpointPath.includes("\\") ||
    endpointPath.includes("?") ||
    endpointPath.includes("#") ||
    /[\s\x00-\x1f\x7f]/.test(endpointPath) ||
    /%2e|%2f|%5c/i.test(endpointPath)
  ) {
    return { ok: false, error: "Invalid endpoint_path." };
  }
  return { ok: true, path: endpointPath };
}

export function resolveProviderBaseUrl(
  provider: ProviderId,
  rawBaseUrl: string | undefined,
  env: Env,
): { ok: true; baseUrl: URL } | { ok: false; error: string; status: number } {
  if (provider === "custom") {
    if (!rawBaseUrl || !rawBaseUrl.trim()) {
      return { ok: false, error: "base_url is required for custom provider.", status: 400 };
    }
    let parsed: URL;
    try {
      parsed = new URL(rawBaseUrl.trim());
    } catch {
      return { ok: false, error: "Invalid custom base_url.", status: 400 };
    }
    if (parsed.protocol !== "https:") {
      return { ok: false, error: "Custom provider base_url must use https://.", status: 400 };
    }
    if (parsed.username || parsed.password) {
      return { ok: false, error: "Credentials in base_url are not allowed.", status: 400 };
    }
    if (parsed.search || parsed.hash) {
      return { ok: false, error: "Query string or fragment in base_url is not allowed.", status: 400 };
    }
    if (parsed.pathname.includes("..") || /%2e|%5c/i.test(parsed.pathname)) {
      return { ok: false, error: "Invalid path in base_url.", status: 400 };
    }
    if (isBlockedHostname(parsed.hostname)) {
      return { ok: false, error: "Target host is blocked by SSRF policy.", status: 403 };
    }
    if (!matchesCustomAllowlist(parsed, env.TERN_CUSTOM_ALLOWLIST)) {
      return { ok: false, error: "Custom provider host is not in TERN_CUSTOM_ALLOWLIST.", status: 403 };
    }
    return { ok: true, baseUrl: parsed };
  }

  const spec = BUILTIN_PROVIDERS[provider];
  if (!rawBaseUrl || !rawBaseUrl.trim()) {
    return { ok: true, baseUrl: new URL(spec.defaultBaseUrl) };
  }

  let parsed: URL;
  try {
    parsed = new URL(rawBaseUrl.trim());
  } catch {
    return { ok: false, error: "Invalid base_url.", status: 400 };
  }

  if (parsed.protocol !== "https:" || parsed.origin !== spec.origin) {
    return {
      ok: false,
      error: `base_url origin for provider '${provider}' must be ${spec.origin}.`,
      status: 403,
    };
  }
  if (parsed.username || parsed.password) {
    return { ok: false, error: "Credentials in base_url are not allowed.", status: 400 };
  }
  if (parsed.search || parsed.hash) {
    return { ok: false, error: "Query string or fragment in base_url is not allowed.", status: 400 };
  }
  if (parsed.pathname.includes("..") || /%2e|%5c/i.test(parsed.pathname)) {
    return { ok: false, error: "Invalid path in base_url.", status: 400 };
  }

  return { ok: true, baseUrl: parsed };
}

export function buildUpstreamUrl(baseUrl: URL, endpointPath: string): string {
  const basePath = baseUrl.pathname.replace(/\/+$/, "");
  let path = endpointPath;

  // Avoid duplicate `/v1/v1/...` when callers pass `/v1/messages` against a `/v1` base URL.
  if (basePath.endsWith("/v1") && path.startsWith("/v1/")) {
    path = path.slice(3);
  }

  return `${baseUrl.origin}${basePath}${path}`;
}

export function validateFetchUrl(rawUrl: unknown): { ok: true; url: URL } | { ok: false; error: string; status: number } {
  if (typeof rawUrl !== "string" || !rawUrl.trim()) {
    return { ok: false, error: "url must be a non-empty string.", status: 400 };
  }

  let parsed: URL;
  try {
    parsed = new URL(rawUrl.trim());
  } catch {
    return { ok: false, error: "Invalid URL.", status: 400 };
  }

  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    return { ok: false, error: "Only http:// and https:// URLs are allowed.", status: 400 };
  }
  if (parsed.username || parsed.password) {
    return { ok: false, error: "URLs with embedded credentials are not allowed.", status: 400 };
  }
  if (isBlockedHostname(parsed.hostname)) {
    return { ok: false, error: "Target host is blocked by SSRF policy.", status: 403 };
  }

  return { ok: true, url: parsed };
}

// ---------------------------------------------------------------------------
// Stream reading & HTML text extraction
// ---------------------------------------------------------------------------

async function readStreamLimited(
  stream: ReadableStream<Uint8Array> | null,
  maxBytes: number,
): Promise<{ bytes: Uint8Array; truncated: boolean }> {
  if (!stream) {
    return { bytes: new Uint8Array(0), truncated: false };
  }

  const reader = stream.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  let truncated = false;

  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value || value.byteLength === 0) continue;

      const remaining = maxBytes - total;
      if (value.byteLength > remaining) {
        if (remaining > 0) {
          chunks.push(value.subarray(0, remaining));
          total += remaining;
        }
        truncated = true;
        await reader.cancel().catch(() => undefined);
        break;
      }

      chunks.push(value);
      total += value.byteLength;
    }
  } finally {
    reader.releaseLock();
  }

  const out = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return { bytes: out, truncated };
}

const NAMED_ENTITIES: Readonly<Record<string, string>> = {
  amp: "&",
  lt: "<",
  gt: ">",
  quot: '"',
  apos: "'",
  nbsp: " ",
  ndash: "-",
  mdash: "--",
  hellip: "...",
  copy: "(c)",
  reg: "(R)",
  trade: "(TM)",
  laquo: "<<",
  raquo: ">>",
  ldquo: '"',
  rdquo: '"',
  lsquo: "'",
  rsquo: "'",
};

function decodeHtmlEntities(text: string): string {
  return text.replace(/&(#x[0-9a-fA-F]+|#\d+|[a-zA-Z]+);/g, (match, body: string) => {
    if (body.startsWith("#x") || body.startsWith("#X")) {
      const code = parseInt(body.slice(2), 16);
      if (Number.isInteger(code) && code >= 0x20 && code <= 0x10ffff) {
        try {
          return String.fromCodePoint(code);
        } catch {
          return match;
        }
      }
      return "";
    }
    if (body.startsWith("#")) {
      const code = parseInt(body.slice(1), 10);
      if (Number.isInteger(code) && code >= 0x20 && code <= 0x10ffff) {
        try {
          return String.fromCodePoint(code);
        } catch {
          return match;
        }
      }
      return "";
    }
    return NAMED_ENTITIES[body.toLowerCase()] ?? match;
  });
}

export function stripHtmlToText(html: string): string {
  let text = html;

  // Remove HTML comments.
  text = text.replace(/<!--[\s\S]*?-->/g, " ");

  // Remove non-visible/non-text blocks completely.
  text = text.replace(/<script\b[^>]*>[\s\S]*?<\/script>/gi, " ");
  text = text.replace(/<style\b[^>]*>[\s\S]*?<\/style>/gi, " ");
  text = text.replace(/<noscript\b[^>]*>[\s\S]*?<\/noscript>/gi, " ");
  text = text.replace(/<template\b[^>]*>[\s\S]*?<\/template>/gi, " ");
  text = text.replace(/<svg\b[^>]*>[\s\S]*?<\/svg>/gi, " ");

  // Preserve readable line breaks at common block boundaries.
  text = text.replace(/<(?:br|hr)\s*\/?>/gi, "\n");
  text = text.replace(
    /<\/(?:p|div|section|article|main|header|footer|aside|nav|blockquote|pre|h[1-6]|li|tr|dt|dd|figcaption)>/gi,
    "\n",
  );
  text = text.replace(/<(?:li|tr)\b[^>]*>/gi, "\n");
  text = text.replace(/<\/(?:td|th)>/gi, "\t");

  // Strip all remaining tags.
  text = text.replace(/<[^>]+>/g, " ");

  // Decode entities.
  text = decodeHtmlEntities(text);

  // Normalize line endings and whitespace while keeping paragraph structure.
  text = text.replace(/\r\n?/g, "\n");
  const lines = text.split("\n").map((line) => line.replace(/[ \t\f\v]+/g, " ").trim());

  const collapsed: string[] = [];
  let blankRun = 0;
  for (const line of lines) {
    if (line.length === 0) {
      blankRun++;
      if (blankRun <= 1 && collapsed.length > 0) {
        collapsed.push("");
      }
    } else {
      blankRun = 0;
      collapsed.push(line);
    }
  }

  return collapsed.join("\n").trim();
}

function truncateChars(text: string, maxChars: number): { text: string; truncated: boolean } {
  if (text.length <= maxChars) {
    return { text, truncated: false };
  }
  let end = maxChars;
  // Avoid splitting a UTF-16 surrogate pair.
  const prevCode = text.charCodeAt(end - 1);
  if (prevCode >= 0xd800 && prevCode <= 0xdbff) {
    end--;
  }
  return { text: text.slice(0, end), truncated: true };
}

// ---------------------------------------------------------------------------
// Model normalization
// ---------------------------------------------------------------------------

function parseFlexibleNumber(value: unknown): number | undefined {
  if (typeof value === "number" && Number.isFinite(value)) {
    return value;
  }
  if (typeof value === "string") {
    const trimmed = value.trim();
    if (!trimmed) return undefined;
    const parsed = Number(trimmed);
    if (Number.isFinite(parsed)) {
      return parsed;
    }
  }
  return undefined;
}

function roundPrice(usdPerM: number): number {
  return Math.round(usdPerM * 1_000_000) / 1_000_000;
}

export function normalizeModelsPayload(raw: unknown): NormalizedModel[] {
  let items: unknown[] = [];
  if (Array.isArray(raw)) {
    items = raw;
  } else if (raw && typeof raw === "object") {
    const obj = raw as Record<string, unknown>;
    if (Array.isArray(obj.data)) {
      items = obj.data;
    } else if (Array.isArray(obj.models)) {
      items = obj.models;
    }
  }

  const seen = new Set<string>();
  const models: NormalizedModel[] = [];

  for (const entry of items) {
    if (!entry || typeof entry !== "object") continue;
    const rec = entry as Record<string, unknown>;
    const rawId = typeof rec.id === "string" ? rec.id : typeof rec.name === "string" ? rec.name : "";
    const id = rawId.trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);

    const model: NormalizedModel = { id };

    const topProvider =
      rec.top_provider && typeof rec.top_provider === "object"
        ? (rec.top_provider as Record<string, unknown>)
        : undefined;
    const ctx =
      parseFlexibleNumber(rec.context_length) ??
      parseFlexibleNumber(topProvider?.context_length) ??
      parseFlexibleNumber(rec.context_window) ??
      parseFlexibleNumber(rec.max_context_length);
    if (ctx !== undefined && ctx > 0) {
      model.context_length = Math.trunc(ctx);
    }

    const pricing =
      rec.pricing && typeof rec.pricing === "object"
        ? (rec.pricing as Record<string, unknown>)
        : undefined;
    if (pricing) {
      const promptRaw = parseFlexibleNumber(pricing.prompt);
      const completionRaw = parseFlexibleNumber(pricing.completion);
      if (promptRaw !== undefined || completionRaw !== undefined) {
        const promptPerToken = promptRaw ?? 0;
        const outputPerToken = completionRaw ?? 0;
        model.prompt_per_m = roundPrice(promptPerToken * 1_000_000);
        model.output_per_m = roundPrice(outputPerToken * 1_000_000);
        if (promptPerToken === 0 && outputPerToken === 0) {
          model.is_free = true;
        } else {
          model.is_free = false;
        }
      } else {
        // Together-style per-1M pricing (`pricing.input`, `pricing.output`)
        const inputPerM = parseFlexibleNumber(pricing.input);
        const outputPerM = parseFlexibleNumber(pricing.output);
        if (inputPerM !== undefined || outputPerM !== undefined) {
          model.prompt_per_m = roundPrice(inputPerM ?? 0);
          model.output_per_m = roundPrice(outputPerM ?? 0);
          model.is_free = model.prompt_per_m === 0 && model.output_per_m === 0;
        }
      }
    }

    if (model.is_free === undefined && id.toLowerCase().endsWith(":free")) {
      model.is_free = true;
    }

    models.push(model);
  }

  return models;
}

// ---------------------------------------------------------------------------
// Optional local password authentication (stateless signed session cookies)
// ---------------------------------------------------------------------------

const SESSION_COOKIE_NAME = "tern_web_session";
const SESSION_KEY_DERIVATION_LABEL = "tern-web-session-key-v1";
const DEFAULT_SESSION_HOURS = 168;
const MIN_SESSION_HOURS = 1;
const MAX_SESSION_HOURS = 720;
const MAX_LOGIN_FAILURES = 5;
const RATE_LIMIT_BASE_LOCK_MS = 30_000;
const RATE_LIMIT_MAX_LOCK_MS = 900_000;

interface LoginAttemptRecord {
  failures: number;
  lockedUntil: number;
  lastFailureAt: number;
}

const loginAttempts = new Map<string, LoginAttemptRecord>();

function authPassword(env: Env): string {
  return (env.TERN_AUTH_PASSWORD ?? "").trim();
}

function isAuthEnabled(env: Env): boolean {
  return authPassword(env).length > 0;
}

function sessionTtlSeconds(env: Env): number {
  const raw = (env.TERN_AUTH_SESSION_HOURS ?? "").trim();
  if (!raw) return DEFAULT_SESSION_HOURS * 3600;
  if (!/^\d+$/.test(raw)) return DEFAULT_SESSION_HOURS * 3600;
  const parsed = Number(raw);
  if (!Number.isFinite(parsed) || parsed <= 0) return DEFAULT_SESSION_HOURS * 3600;
  const hours = Math.min(MAX_SESSION_HOURS, Math.max(MIN_SESSION_HOURS, Math.trunc(parsed)));
  return hours * 3600;
}

function bytesToBase64Url(bytes: Uint8Array): string {
  let binary = "";
  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i]);
  }
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}

function base64UrlToBytes(value: string): Uint8Array | null {
  if (!/^[A-Za-z0-9_-]*$/.test(value)) return null;
  const padded = value.replace(/-/g, "+").replace(/_/g, "/") + "=".repeat((4 - (value.length % 4)) % 4);
  try {
    const binary = atob(padded);
    const out = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) {
      out[i] = binary.charCodeAt(i);
    }
    return out;
  } catch {
    return null;
  }
}

async function deriveSessionKey(env: Env): Promise<CryptoKey> {
  const rawSecret = (env.TERN_AUTH_SECRET ?? "").trim();
  let keyBytes: Uint8Array;
  if (rawSecret.length > 0) {
    keyBytes = new TextEncoder().encode(rawSecret);
  } else {
    const derivationKey = await crypto.subtle.importKey(
      "raw",
      new TextEncoder().encode(SESSION_KEY_DERIVATION_LABEL),
      { name: "HMAC", hash: "SHA-256" },
      false,
      ["sign"],
    );
    const derived = await crypto.subtle.sign(
      "HMAC",
      derivationKey,
      new TextEncoder().encode(authPassword(env)),
    );
    keyBytes = new Uint8Array(derived);
  }
  return crypto.subtle.importKey(
    "raw",
    keyBytes,
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign", "verify"],
  );
}

function bytesToHex(bytes: Uint8Array): string {
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, "0");
  }
  return out;
}

async function createSessionToken(env: Env): Promise<string> {
  const nonceBytes = new Uint8Array(16);
  crypto.getRandomValues(nonceBytes);
  const payloadJson = JSON.stringify({
    v: 1,
    exp: Date.now() + sessionTtlSeconds(env) * 1000,
    nonce: bytesToHex(nonceBytes),
  });
  const payloadBytes = new TextEncoder().encode(payloadJson);
  const key = await deriveSessionKey(env);
  const signature = await crypto.subtle.sign("HMAC", key, payloadBytes);
  return `${bytesToBase64Url(payloadBytes)}.${bytesToBase64Url(new Uint8Array(signature))}`;
}

async function verifySessionToken(env: Env, token: string): Promise<boolean> {
  if (!token) return false;
  const parts = token.split(".");
  if (parts.length !== 2) return false;
  const [payloadPart, signaturePart] = parts;
  const payloadBytes = base64UrlToBytes(payloadPart);
  const signatureBytes = base64UrlToBytes(signaturePart);
  if (!payloadBytes || !signatureBytes) return false;

  try {
    const key = await deriveSessionKey(env);
    const valid = await crypto.subtle.verify("HMAC", key, signatureBytes, payloadBytes);
    if (!valid) return false;
    const payload = JSON.parse(new TextDecoder().decode(payloadBytes)) as {
      v?: unknown;
      exp?: unknown;
      nonce?: unknown;
    };
    if (!payload || typeof payload !== "object") return false;
    if (payload.v !== 1) return false;
    if (typeof payload.exp !== "number" || !Number.isFinite(payload.exp)) return false;
    if (payload.exp <= Date.now()) return false;
    if (typeof payload.nonce !== "string" || payload.nonce.length === 0) return false;
    return true;
  } catch {
    return false;
  }
}

function getCookieValue(request: Request, name: string): string | null {
  const header = request.headers.get("cookie");
  if (!header) return null;
  for (const part of header.split(";")) {
    const trimmed = part.trim();
    const eq = trimmed.indexOf("=");
    if (eq === -1) continue;
    if (trimmed.slice(0, eq) === name) {
      return trimmed.slice(eq + 1);
    }
  }
  return null;
}

async function isAuthenticated(request: Request, env: Env): Promise<boolean> {
  if (!isAuthEnabled(env)) return true;
  const token = getCookieValue(request, SESSION_COOKIE_NAME);
  if (!token) return false;
  return verifySessionToken(env, token);
}

function buildSessionCookie(request: Request, token: string, maxAgeSeconds: number): string {
  let cookie = `${SESSION_COOKIE_NAME}=${token}; HttpOnly; SameSite=Strict; Path=/; Max-Age=${maxAgeSeconds}`;
  if (new URL(request.url).protocol === "https:") {
    cookie += "; Secure";
  }
  return cookie;
}

function isSameOrigin(request: Request): boolean {
  const origin = request.headers.get("origin");
  if (origin === null) return true;
  try {
    return new URL(origin).origin === new URL(request.url).origin;
  } catch {
    return false;
  }
}

async function sha256Bytes(input: string): Promise<Uint8Array> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(input));
  return new Uint8Array(digest);
}

async function verifyPasswordConstantTime(submitted: string, expected: string): Promise<boolean> {
  const [a, b] = await Promise.all([sha256Bytes(submitted), sha256Bytes(expected)]);
  let diff = 0;
  for (let i = 0; i < a.length; i++) {
    diff |= a[i] ^ b[i];
  }
  return diff === 0;
}

function clientKey(request: Request): string {
  const cf = request.headers.get("CF-Connecting-IP");
  if (cf && cf.trim()) return cf.trim();
  const xff = request.headers.get("X-Forwarded-For");
  if (xff) {
    const first = xff.split(",")[0]?.trim();
    if (first) return first;
  }
  return "local";
}

function pruneLoginAttempts(now: number): void {
  if (loginAttempts.size <= 1000) return;
  for (const [key, record] of loginAttempts) {
    const lockExpired = record.lockedUntil <= now;
    const stale = now - record.lastFailureAt > 15 * 60 * 1000;
    if (lockExpired && stale) {
      loginAttempts.delete(key);
    }
  }
}

function checkLoginRateLimit(key: string, now: number): { limited: true; retryAfterSec: number } | { limited: false } {
  const record = loginAttempts.get(key);
  if (record && record.lockedUntil > now) {
    return { limited: true, retryAfterSec: Math.max(1, Math.ceil((record.lockedUntil - now) / 1000)) };
  }
  return { limited: false };
}

function recordLoginFailure(key: string, now: number): void {
  pruneLoginAttempts(now);
  const existing = loginAttempts.get(key);
  const failures = (existing?.failures ?? 0) + 1;
  let lockedUntil = 0;
  if (failures >= MAX_LOGIN_FAILURES) {
    const lockMs = Math.min(
      RATE_LIMIT_MAX_LOCK_MS,
      RATE_LIMIT_BASE_LOCK_MS * 2 ** (failures - MAX_LOGIN_FAILURES),
    );
    lockedUntil = now + lockMs;
  }
  loginAttempts.set(key, { failures, lockedUntil, lastFailureAt: now });
}

function clearLoginFailures(key: string): void {
  loginAttempts.delete(key);
}

async function handleAuthStatus(request: Request, env: Env): Promise<Response> {
  const enabled = isAuthEnabled(env);
  const authenticated = enabled ? await isAuthenticated(request, env) : true;
  return jsonResponse({ auth_enabled: enabled, authenticated });
}

async function handleAuthLogin(request: Request, env: Env): Promise<Response> {
  if (!isAuthEnabled(env)) {
    return jsonResponse({ ok: true, auth_enabled: false, authenticated: true });
  }
  if (!isSameOrigin(request)) {
    return errorResponse("Invalid origin.", 403);
  }

  const key = clientKey(request);
  const now = Date.now();
  const rate = checkLoginRateLimit(key, now);
  if (rate.limited) {
    return jsonResponse(
      { error: "Too many failed login attempts. Try again later.", retry_after_sec: rate.retryAfterSec },
      429,
      { "Retry-After": String(rate.retryAfterSec) },
    );
  }

  const parsed = await readJsonBody<{ password?: unknown }>(request);
  if (!parsed.ok) return parsed.response;
  const password = parsed.data.password;
  if (typeof password !== "string") {
    return errorResponse("Missing or invalid password.", 400);
  }

  const ok = await verifyPasswordConstantTime(password, authPassword(env));
  if (!ok) {
    recordLoginFailure(key, Date.now());
    return jsonResponse({ error: "Invalid password.", authenticated: false }, 401);
  }

  clearLoginFailures(key);
  const token = await createSessionToken(env);
  const cookie = buildSessionCookie(request, token, sessionTtlSeconds(env));
  return jsonResponse(
    { ok: true, auth_enabled: true, authenticated: true },
    200,
    { "Set-Cookie": cookie },
  );
}

function handleAuthLogout(request: Request, _env: Env): Response {
  if (!isSameOrigin(request)) {
    return errorResponse("Invalid origin.", 403);
  }
  const cookie = buildSessionCookie(request, "", 0);
  return jsonResponse({ ok: true, authenticated: false }, 200, { "Set-Cookie": cookie });
}

// ---------------------------------------------------------------------------
// Route handlers
// ---------------------------------------------------------------------------

function handleHealth(env: Env, authenticated: boolean): Response {
  const enabled = isAuthEnabled(env);
  const hideKeys = enabled && !authenticated;
  const keyState = (provider: BuiltinProvider): boolean =>
    hideKeys ? false : hasServerKey(env, provider);
  return jsonResponse({
    ok: true,
    runtime: "cloudflare-workers",
    auth_enabled: enabled,
    authenticated,
    server_keys: {
      deepseek: keyState("deepseek"),
      openrouter: keyState("openrouter"),
      openai: keyState("openai"),
      claude: keyState("claude"),
      gemini: keyState("gemini"),
      xai: keyState("xai"),
      groq: keyState("groq"),
      mistral: keyState("mistral"),
      together: keyState("together"),
    },
  });
}

async function handleProxyChat(request: Request, env: Env): Promise<Response> {
  const parsed = await readJsonBody<ChatProxyRequest>(request);
  if (!parsed.ok) return parsed.response;
  const payload = parsed.data;

  const provider = normalizeProvider(payload.provider);
  if (!provider) {
    return errorResponse("Unsupported or missing provider.", 400);
  }

  const pathCheck = validateEndpointPath(payload.endpoint_path);
  if (!pathCheck.ok) {
    return errorResponse(pathCheck.error, 400);
  }

  const baseResult = resolveProviderBaseUrl(provider, payload.base_url, env);
  if (!baseResult.ok) {
    return errorResponse(baseResult.error, baseResult.status);
  }

  const apiKey = resolveApiKey(request, provider, env);
  if (!apiKey) {
    return errorResponse(
      `No API key provided for provider '${provider}'. Supply one via X-Tern-Api-Key or configure a Worker secret.`,
      401,
    );
  }

  if (payload.body === undefined || payload.body === null || typeof payload.body !== "object") {
    return errorResponse("body must be a JSON object.", 400);
  }

  const dialect = (
    payload.dialect?.trim().toLowerCase() ||
    (provider === "custom" ? "openai" : BUILTIN_PROVIDERS[provider].defaultDialect)
  );
  if (dialect !== "openai" && dialect !== "deepseek" && dialect !== "anthropic") {
    return errorResponse("Unsupported dialect. Expected 'openai', 'deepseek', or 'anthropic'.", 400);
  }

  const upstreamHeaders = new Headers({
    "Content-Type": "application/json",
    Accept: "text/event-stream, application/json",
  });

  // Apply sanitized optional extra headers first so canonical auth headers always win.
  if (payload.extra_headers && typeof payload.extra_headers === "object" && !Array.isArray(payload.extra_headers)) {
    for (const [rawName, rawValue] of Object.entries(payload.extra_headers)) {
      if (typeof rawValue !== "string") continue;
      const name = rawName.trim();
      const lower = name.toLowerCase();
      if (
        !name ||
        !/^[A-Za-z0-9-]+$/.test(name) ||
        lower.startsWith("cf-") ||
        FORBIDDEN_EXTRA_HEADERS.has(lower)
      ) {
        continue;
      }
      const cleanValue = rawValue.replace(/[\r\n\x00]/g, "").trim();
      if (cleanValue.length > 0 && cleanValue.length <= 2048) {
        upstreamHeaders.set(name, cleanValue);
      }
    }
  }

  if (dialect === "anthropic") {
    upstreamHeaders.set("x-api-key", apiKey);
    upstreamHeaders.set("anthropic-version", ANTHROPIC_VERSION);
    if (!upstreamHeaders.has("anthropic-beta")) {
      upstreamHeaders.set("anthropic-beta", ANTHROPIC_BETA);
    }
  } else {
    upstreamHeaders.set("Authorization", `Bearer ${apiKey}`);
    if (provider === "openrouter") {
      if (!upstreamHeaders.has("HTTP-Referer")) {
        upstreamHeaders.set("HTTP-Referer", DEFAULT_OPENROUTER_REFERER);
      }
      if (!upstreamHeaders.has("X-Title")) {
        upstreamHeaders.set("X-Title", OPENROUTER_TITLE);
      }
    }
  }

  const upstreamUrl = buildUpstreamUrl(baseResult.baseUrl, pathCheck.path);

  let upstream: Response;
  try {
    upstream = await fetch(upstreamUrl, {
      method: "POST",
      headers: upstreamHeaders,
      body: JSON.stringify(payload.body),
      redirect: "manual",
    });
  } catch (err) {
    const detail = err instanceof Error ? err.message : "Network error";
    return errorResponse(`Upstream request failed: ${detail}`, 502);
  }

  if (upstream.status >= 300 && upstream.status < 400) {
    return errorResponse("Upstream redirected unexpectedly.", 502);
  }

  if (!upstream.ok) {
    const { bytes } = await readStreamLimited(upstream.body, MAX_ERROR_BODY_BYTES);
    const text = new TextDecoder("utf-8", { fatal: false, ignoreBOM: false }).decode(bytes).trim();
    const extra: Record<string, string> = {};
    const retryAfter = upstream.headers.get("retry-after");
    if (retryAfter) extra["Retry-After"] = retryAfter;
    const reqId = upstream.headers.get("x-request-id") ?? upstream.headers.get("request-id");
    if (reqId) extra["X-Upstream-Request-Id"] = reqId;

    if (text) {
      try {
        const parsedErr: unknown = JSON.parse(text);
        return jsonResponse(parsedErr, upstream.status, extra);
      } catch {
        // Fall through to structured error wrapper.
      }
    }
    return jsonResponse(
      { error: text || upstream.statusText || `Upstream HTTP ${upstream.status}` },
      upstream.status,
      extra,
    );
  }

  const responseHeaders = new Headers();
  const upstreamContentType = (upstream.headers.get("content-type") ?? "").toLowerCase();
  const bodyRecord = payload.body as Record<string, unknown>;
  const wantsJson = bodyRecord.stream === false && upstreamContentType.includes("application/json");

  if (wantsJson) {
    responseHeaders.set("Content-Type", "application/json; charset=utf-8");
    responseHeaders.set("Cache-Control", "no-store");
  } else {
    responseHeaders.set("Content-Type", "text/event-stream; charset=utf-8");
    responseHeaders.set("Cache-Control", "no-cache, no-transform");
    responseHeaders.set("X-Accel-Buffering", "no");
  }

  const reqId = upstream.headers.get("x-request-id") ?? upstream.headers.get("request-id");
  if (reqId) responseHeaders.set("X-Upstream-Request-Id", reqId);

  applySecurityHeaders(responseHeaders);

  // Stream upstream response body directly without buffering.
  return new Response(upstream.body, {
    status: upstream.status,
    headers: responseHeaders,
  });
}

async function handleProxyModels(request: Request, env: Env): Promise<Response> {
  const parsed = await readJsonBody<ModelsProxyRequest>(request);
  if (!parsed.ok) return parsed.response;
  const payload = parsed.data;

  const provider = normalizeProvider(payload.provider);
  if (!provider) {
    return errorResponse("Unsupported or missing provider.", 400);
  }

  const baseResult = resolveProviderBaseUrl(provider, payload.base_url, env);
  if (!baseResult.ok) {
    return errorResponse(baseResult.error, baseResult.status);
  }

  const apiKey = resolveApiKey(request, provider, env);
  // OpenRouter's /models endpoint is publicly accessible without a key.
  if (!apiKey && provider !== "openrouter") {
    return errorResponse(
      `No API key provided for provider '${provider}'. Supply one via X-Tern-Api-Key or configure a Worker secret.`,
      401,
    );
  }

  const upstreamHeaders = new Headers({
    Accept: "application/json",
  });
  if (apiKey) {
    if (provider === "claude") {
      upstreamHeaders.set("x-api-key", apiKey);
      upstreamHeaders.set("anthropic-version", ANTHROPIC_VERSION);
    } else {
      upstreamHeaders.set("Authorization", `Bearer ${apiKey}`);
    }
  }
  if (provider === "openrouter") {
    upstreamHeaders.set("HTTP-Referer", DEFAULT_OPENROUTER_REFERER);
    upstreamHeaders.set("X-Title", OPENROUTER_TITLE);
  }

  const upstreamUrl = buildUpstreamUrl(baseResult.baseUrl, "/models");

  let upstream: Response;
  try {
    upstream = await fetch(upstreamUrl, {
      method: "GET",
      headers: upstreamHeaders,
      redirect: "manual",
    });
  } catch (err) {
    const detail = err instanceof Error ? err.message : "Network error";
    return errorResponse(`Failed to fetch models: ${detail}`, 502);
  }

  if (upstream.status >= 300 && upstream.status < 400) {
    return errorResponse("Upstream models endpoint redirected unexpectedly.", 502);
  }

  const { bytes } = await readStreamLimited(upstream.body, MAX_MODELS_BODY_BYTES);
  const text = new TextDecoder("utf-8", { fatal: false, ignoreBOM: false }).decode(bytes).trim();

  if (!upstream.ok) {
    if (text) {
      try {
        return jsonResponse(JSON.parse(text), upstream.status);
      } catch {
        // Fall through
      }
    }
    return errorResponse(text || upstream.statusText || `Upstream HTTP ${upstream.status}`, upstream.status);
  }

  let rawJson: unknown;
  try {
    rawJson = JSON.parse(text);
  } catch {
    return errorResponse("Upstream models endpoint returned invalid JSON.", 502);
  }

  const models = normalizeModelsPayload(rawJson);
  return jsonResponse({ models });
}

async function handleProxyFetch(request: Request): Promise<Response> {
  const parsed = await readJsonBody<FetchProxyRequest>(request);
  if (!parsed.ok) return parsed.response;
  const payload = parsed.data;

  const initialCheck = validateFetchUrl(payload.url);
  if (!initialCheck.ok) {
    return errorResponse(initialCheck.error, initialCheck.status);
  }

  let maxChars = DEFAULT_FETCH_MAX_CHARS;
  if (payload.max_chars !== undefined) {
    if (typeof payload.max_chars !== "number" || !Number.isFinite(payload.max_chars) || payload.max_chars < 1) {
      return errorResponse("max_chars must be a positive number.", 400);
    }
    maxChars = Math.min(Math.floor(payload.max_chars), HARD_FETCH_MAX_CHARS);
  }

  let currentUrl = initialCheck.url;
  let upstream: Response | null = null;

  for (let hop = 0; hop <= MAX_FETCH_REDIRECTS; hop++) {
    let resp: Response;
    try {
      resp = await fetch(currentUrl.toString(), {
        method: "GET",
        headers: {
          "User-Agent": "tern-web/1.0 (+https://tern.disgusting.work)",
          Accept: "text/html, text/markdown, text/plain, application/json;q=0.9, */*;q=0.1",
        },
        redirect: "manual",
      });
    } catch (err) {
      const detail = err instanceof Error ? err.message : "Network error";
      return errorResponse(`Fetch failed: ${detail}`, 502);
    }

    if (resp.status >= 300 && resp.status < 400) {
      const location = resp.headers.get("location");
      // Consume/cancel redirect body before following.
      await resp.body?.cancel().catch(() => undefined);

      if (!location) {
        upstream = resp;
        break;
      }
      if (hop === MAX_FETCH_REDIRECTS) {
        return errorResponse(`Too many redirects (max ${MAX_FETCH_REDIRECTS}).`, 502);
      }

      let nextUrl: URL;
      try {
        nextUrl = new URL(location, currentUrl);
      } catch {
        return errorResponse("Invalid redirect location.", 502);
      }

      const redirectCheck = validateFetchUrl(nextUrl.toString());
      if (!redirectCheck.ok) {
        return errorResponse(`Redirect blocked: ${redirectCheck.error}`, redirectCheck.status);
      }
      currentUrl = redirectCheck.url;
      continue;
    }

    upstream = resp;
    break;
  }

  if (!upstream) {
    return errorResponse("Failed to retrieve target URL.", 502);
  }

  const contentType = upstream.headers.get("content-type") ?? "";
  const mediaType = contentType.split(";")[0].trim().toLowerCase();

  if (
    mediaType.startsWith("image/") ||
    mediaType.startsWith("video/") ||
    mediaType.startsWith("audio/") ||
    mediaType === "application/octet-stream" ||
    mediaType === "application/pdf" ||
    mediaType === "application/zip" ||
    mediaType === "application/gzip"
  ) {
    await upstream.body?.cancel().catch(() => undefined);
    return errorResponse(`Unsupported binary content-type: ${mediaType}`, 415);
  }

  const { bytes, truncated: byteTruncated } = await readStreamLimited(upstream.body, MAX_FETCH_BYTES);
  const decoded = new TextDecoder("utf-8", { fatal: false, ignoreBOM: false }).decode(bytes);

  const isHtml = mediaType === "text/html" || mediaType === "application/xhtml+xml";
  const processed = isHtml ? stripHtmlToText(decoded) : decoded;
  const { text: content, truncated: charTruncated } = truncateChars(processed, maxChars);

  return jsonResponse({
    url: initialCheck.url.toString(),
    final_url: currentUrl.toString(),
    status: upstream.status,
    content_type: contentType,
    truncated: byteTruncated || charTruncated,
    content,
  });
}

// ---------------------------------------------------------------------------
// Static asset fallback
// ---------------------------------------------------------------------------

async function handleStaticAssets(request: Request, env: Env): Promise<Response> {
  const response = await env.ASSETS.fetch(request);
  if (response.status !== 404) {
    return withSecurityHeaders(response);
  }

  // SPA fallback: serve /index.html for browser navigation requests without a file extension.
  if (request.method === "GET" || request.method === "HEAD") {
    const url = new URL(request.url);
    const accept = request.headers.get("accept") ?? "";
    const lastSegment = url.pathname.split("/").pop() ?? "";
    const looksLikeFile = lastSegment.includes(".");

    if (!looksLikeFile && accept.includes("text/html")) {
      const indexUrl = new URL("/index.html", url.origin);
      const fallback = await env.ASSETS.fetch(new Request(indexUrl.toString(), request));
      return withSecurityHeaders(fallback);
    }
  }

  return withSecurityHeaders(response);
}

// ---------------------------------------------------------------------------
// Worker entrypoint
// ---------------------------------------------------------------------------

const worker: ExportedHandler<Env> = {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const pathname = url.pathname;

    if (pathname === "/api/health") {
      if (request.method !== "GET") {
        return errorResponse("Method not allowed.", 405, { Allow: "GET" });
      }
      const authenticated = await isAuthenticated(request, env);
      return handleHealth(env, authenticated);
    }

    if (pathname === "/api/auth/status") {
      if (request.method !== "GET") {
        return errorResponse("Method not allowed.", 405, { Allow: "GET" });
      }
      return handleAuthStatus(request, env);
    }

    if (pathname === "/api/auth/login") {
      if (request.method !== "POST") {
        return errorResponse("Method not allowed.", 405, { Allow: "POST" });
      }
      return handleAuthLogin(request, env);
    }

    if (pathname === "/api/auth/logout") {
      if (request.method !== "POST") {
        return errorResponse("Method not allowed.", 405, { Allow: "POST" });
      }
      return handleAuthLogout(request, env);
    }

    if (pathname.startsWith("/api/proxy/")) {
      const authenticated = await isAuthenticated(request, env);
      if (!authenticated) {
        return jsonResponse(
          { error: "Authentication required. Please sign in first.", auth_required: true },
          401,
        );
      }

      if (pathname === "/api/proxy/chat") {
        if (request.method !== "POST") {
          return errorResponse("Method not allowed.", 405, { Allow: "POST" });
        }
        return handleProxyChat(request, env);
      }

      if (pathname === "/api/proxy/models") {
        if (request.method !== "POST") {
          return errorResponse("Method not allowed.", 405, { Allow: "POST" });
        }
        return handleProxyModels(request, env);
      }

      if (pathname === "/api/proxy/fetch") {
        if (request.method !== "POST") {
          return errorResponse("Method not allowed.", 405, { Allow: "POST" });
        }
        return handleProxyFetch(request);
      }
    }

    if (pathname === "/api" || pathname.startsWith("/api/")) {
      return errorResponse("API route not found.", 404);
    }

    return handleStaticAssets(request, env);
  },
};

export default worker;
