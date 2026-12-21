import init, { TernWasmEngine } from "./pkg/tern_wasm.js";

// ---------------------------------------------------------------------------
// Storage keys & static fallbacks
// ---------------------------------------------------------------------------
const STORAGE_KEYS = {
  theme: "tern-theme",
  apiKeys: "tern-wasm-keys",
  config: "tern-wasm-config",
  sessions: "tern-wasm-sessions",
  activeSessionId: "tern-wasm-active-session",
  baseUrls: "tern-wasm-base-urls",
};

const FALLBACK_PROVIDERS = [
  { id: "deepseek", name: "DeepSeek", dialect: "openai", default_model: "deepseek-chat", models: ["deepseek-chat", "deepseek-reasoner"] },
  { id: "openrouter", name: "OpenRouter", dialect: "openai", default_model: "anthropic/claude-sonnet-4", models: ["anthropic/claude-sonnet-4", "openai/gpt-4.1", "google/gemini-2.5-pro", "deepseek/deepseek-r1"] },
  { id: "openai", name: "OpenAI", dialect: "openai", default_model: "gpt-4.1", models: ["gpt-4.1", "gpt-4.1-mini", "o4-mini", "o3"] },
  { id: "claude", name: "Anthropic Claude", dialect: "anthropic", default_model: "claude-sonnet-4-20250514", models: ["claude-sonnet-4-20250514", "claude-opus-4-20250514", "claude-3-5-haiku-20241022"] },
  { id: "gemini", name: "Google Gemini", dialect: "openai", default_model: "gemini-2.5-pro", models: ["gemini-2.5-pro", "gemini-2.5-flash"] },
  { id: "xai", name: "xAI Grok", dialect: "openai", default_model: "grok-3", models: ["grok-3", "grok-3-mini"] },
  { id: "groq", name: "Groq", dialect: "openai", default_model: "llama-3.3-70b-versatile", models: ["llama-3.3-70b-versatile", "qwen-qwq-32b"] },
  { id: "mistral", name: "Mistral", dialect: "openai", default_model: "mistral-large-latest", models: ["mistral-large-latest", "codestral-latest"] },
  { id: "together", name: "Together AI", dialect: "openai", default_model: "meta-llama/Llama-3.3-70B-Instruct-Turbo", models: ["meta-llama/Llama-3.3-70B-Instruct-Turbo", "Qwen/Qwen2.5-Coder-32B-Instruct"] },
  { id: "custom", name: "Custom OpenAI-Compatible", dialect: "openai", default_model: "gpt-4o-mini", models: [] },
];

const FALLBACK_TEMPLATES = [
  { id: "ts-web", name: "TypeScript Web", description: "TypeScript + Vite starter project", language: "typescript", file_count: 5 },
  { id: "rust-mini", name: "Rust Mini", description: "Minimal Rust crate", language: "rust", file_count: 3 },
  { id: "python-script", name: "Python Script", description: "Python CLI & tests", language: "python", file_count: 3 },
  { id: "cloudflare-worker", name: "Cloudflare Worker", description: "Edge TypeScript Worker", language: "typescript", file_count: 4 },
  { id: "empty", name: "Empty Workspace", description: "Blank virtual workspace", language: "text", file_count: 0 },
];

const FALLBACK_SLASH_COMMANDS = [
  { name: "/help", description: "Show slash commands and keyboard shortcuts" },
  { name: "/clear", description: "Clear conversation history" },
  { name: "/compact", description: "Compact conversation context now" },
  { name: "/model", description: "Switch model (/model <id>)" },
  { name: "/provider", description: "Open provider & API key settings (/provider <id>)" },
  { name: "/mode", description: "Switch permission mode: ask | auto-edit | yolo" },
  { name: "/diff", description: "Inspect workspace unified diff (/diff [path])" },
  { name: "/rewind", description: "Rewind to a turn checkpoint (/rewind [id])" },
  { name: "/undo", description: "Undo the last conversation turn & file changes" },
  { name: "/export", description: "Export transcript (/export md | html)" },
  { name: "/stats", description: "Open SVG token & cost telemetry modal" },
  { name: "/sessions", description: "Manage saved browser sessions" },
  { name: "/files", description: "Toggle the workspace files rail" },
  { name: "/template", description: "Switch starter workspace template (/template <id>)" },
  { name: "/download", description: "Download virtual workspace as tern-workspace.zip" },
];

const READ_ONLY_TOOLS = new Set(["read", "read_file", "ls", "list_files", "glob", "grep", "search", "todo"]);
const DESTRUCTIVE_TOOLS = new Set(["delete_file", "delete", "remove", "rm"]);
const MUTATING_TOOLS = new Set(["write", "write_file", "edit", "edit_file", "multi_edit", "patch", "delete_file", "delete", "remove"]);
const MAX_UPLOAD_BYTES = 2 * 1024 * 1024;
const MAX_AGENT_STEPS = 40;

// ---------------------------------------------------------------------------
// Application State
// ---------------------------------------------------------------------------
const state = {
  engine: null,
  wasmReady: false,
  version: "0.0.0",
  providers: [],
  templates: [],
  slashCommands: [],
  serverKeys: {},
  authEnabled: false,
  authenticated: true,
  localKeys: {},
  customBaseUrls: {},
  fetchedModels: {}, // provider -> array of NormalizedModel | string
  config: {
    provider: "deepseek",
    model: "deepseek-chat",
    reasoning_effort: "high",
    permission_mode: "auto-edit",
    base_url: "",
  },
  currentTemplateId: "ts-web",
  files: [],
  collapsedDirs: new Set(),
  status: null,
  todos: [],
  checkpoints: [],
  attachments: [], // { name, dataUrl, mimeType }
  sessions: [],
  activeSessionId: null,
  transcriptLog: [], // lightweight mirror for rich restore across sessions

  // Streaming & modal state
  isStreaming: false,
  abortController: null,
  pendingApproval: null, // { resolve }
  approvalReturnFocus: null,
  activeFilePath: null,
  activeFileTab: "edit",
  selectedModalProvider: "deepseek",
  providerDrafts: {},
  slashMatches: [],
  slashIndex: 0,
  autoScroll: true,
  toastTimer: null,
  rafId: null,
  resizeRaf: null,
  scrollRaf: null,
  jumpVisible: false,
  streamLive: null, // { text, reasoning, assistantEl, bodyEl, reasoningEl, reasoningBodyEl }
  pendingFollowUp: null,
  allowAllSession: false,
  fileEditorDirty: false,
  fileEditorOriginal: "",
  authAvailable: true,
  authUnavailable: false,
  authReturnFocus: null,
  booted: false,
  initializing: false,
  confirmResolver: null,
  confirmInputMode: false,
  storageWarned: false,
};

// ---------------------------------------------------------------------------
// DOM Helpers
// ---------------------------------------------------------------------------
const $ = (id) => document.getElementById(id);

function safeJsonParse(str, fallback = null) {
  if (typeof str !== "string" || !str.trim()) return fallback;
  try {
    return JSON.parse(str);
  } catch {
    return fallback;
  }
}

function escapeHtml(text) {
  return String(text ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function iconSvg(name, cls = "") {
  return `<svg class="icon${cls ? ` ${cls}` : ""}" aria-hidden="true"><use href="#i-${name}"/></svg>`;
}

function formatBytes(bytes) {
  const n = Number(bytes) || 0;
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(2)} MB`;
}

function formatNumber(n) {
  const v = Number(n) || 0;
  if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(2)}M`;
  if (v >= 10_000) return `${(v / 1_000).toFixed(1)}k`;
  return v.toLocaleString();
}

function formatUsd(val) {
  const n = Number(val) || 0;
  if (n === 0) return "$0.000";
  if (n < 0.01) return `$${n.toFixed(4)}`;
  return `$${n.toFixed(3)}`;
}

function showToast(msg, kind = "ok") {
  const el = $("toast");
  el.textContent = msg;
  el.className = "show" + (kind === "warn" ? " warn" : kind === "err" ? " err" : "");
  clearTimeout(state.toastTimer);
  state.toastTimer = setTimeout(() => {
    el.className = "";
  }, 2400);
}

function triggerDownload(blob, filename) {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

// ---------------------------------------------------------------------------
// Theme Management + WASM Theme CSS Layer Injection
// ---------------------------------------------------------------------------
function getCurrentTheme() {
  return document.documentElement.getAttribute("data-theme") === "light" ? "light" : "dark";
}

function applyTheme(theme) {
  const normalized = theme === "light" ? "light" : "dark";
  document.documentElement.setAttribute("data-theme", normalized);
  try {
    localStorage.setItem(STORAGE_KEYS.theme, normalized);
  } catch (_) {}
  if (state.wasmReady && typeof TernWasmEngine.default_theme_css === "function") {
    try {
      injectWasmThemeLayer(TernWasmEngine.default_theme_css(normalized));
    } catch (_) {}
  }
  const btn = $("btnToggleTheme");
  if (btn) btn.textContent = normalized === "light" ? "Theme: light" : "Theme: dark";
  const themeIcon = iconSvg(normalized === "light" ? "sun" : "moon");
  const topBtn = $("btnTopTheme");
  if (topBtn) topBtn.innerHTML = themeIcon;
  const mobThemeBtn = $("mobThemeBtn");
  if (mobThemeBtn) mobThemeBtn.innerHTML = themeIcon;
}

function toggleTheme() {
  applyTheme(getCurrentTheme() === "dark" ? "light" : "dark");
}

function injectWasmThemeLayer(css) {
  if (!css || typeof css !== "string") return;
  let styleEl = document.querySelector("style#tern-wasm-theme");
  if (!styleEl) {
    styleEl = document.createElement("style");
    styleEl.id = "tern-wasm-theme";
    const firstLink = document.head.querySelector('link[rel="stylesheet"]');
    if (firstLink) {
      document.head.insertBefore(styleEl, firstLink);
    } else {
      document.head.appendChild(styleEl);
    }
  }
  styleEl.textContent = css.includes("@layer") ? css : `@layer tern-wasm-base {\n${css}\n}`;
}

// ---------------------------------------------------------------------------
// Syntax Tinting, Safe Markdown & Colored Unified Diff Rendering
// ---------------------------------------------------------------------------
const CODE_KEYWORDS = new Set([
  "async", "await", "break", "case", "catch", "class", "const", "continue", "crate",
  "default", "def", "del", "do", "elif", "else", "enum", "export", "extends", "false",
  "finally", "fn", "for", "from", "func", "function", "if", "impl", "import", "in",
  "interface", "let", "loop", "match", "mod", "mut", "new", "nil", "none", "null",
  "package", "pub", "raise", "ref", "return", "self", "static", "struct", "super",
  "switch", "throw", "trait", "true", "try", "type", "typeof", "undefined", "unsafe",
  "use", "var", "void", "where", "while", "with", "yield",
]);

function highlightCode(rawCode) {
  const text = String(rawCode ?? "");
  const tokenRe =
    /(\/\/[^\n]*|#[^\n]*|\/\*[\s\S]*?\*\/|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`|\b\d+(?:\.\d+)?\b|\b[A-Za-z_][A-Za-z0-9_]*\b)/g;
  let out = "";
  let lastIndex = 0;
  let match;
  while ((match = tokenRe.exec(text)) !== null) {
    if (match.index > lastIndex) {
      out += escapeHtml(text.slice(lastIndex, match.index));
    }
    const tok = match[0];
    const esc = escapeHtml(tok);
    if (tok.startsWith("//") || tok.startsWith("/*") || (tok.startsWith("#") && !tok.startsWith("#["))) {
      out += `<span class="tok-comment">${esc}</span>`;
    } else if (tok.startsWith('"') || tok.startsWith("'") || tok.startsWith("`")) {
      out += `<span class="tok-string">${esc}</span>`;
    } else if (/^\d/.test(tok)) {
      out += `<span class="tok-number">${esc}</span>`;
    } else if (CODE_KEYWORDS.has(tok)) {
      out += `<span class="tok-keyword">${esc}</span>`;
    } else if (/^[A-Z][A-Za-z0-9_]*$/.test(tok)) {
      out += `<span class="tok-type">${esc}</span>`;
    } else {
      out += esc;
    }
    lastIndex = tokenRe.lastIndex;
  }
  if (lastIndex < text.length) {
    out += escapeHtml(text.slice(lastIndex));
  }
  return out;
}

function renderInlineMarkdown(raw) {
  // Extract inline code spans first so formatting inside backticks is untouched.
  const codeSpans = [];
  let s = String(raw ?? "").replace(/`([^`\n]+)`/g, (_, inner) => {
    const idx = codeSpans.length;
    codeSpans.push(`<code>${escapeHtml(inner)}</code>`);
    return `\u0000CODE${idx}\u0000`;
  });

  s = escapeHtml(s);

  // Safe links [label](https://...)
  s = s.replace(/\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/g, (_, label, url) => {
    return `<a href="${url}" target="_blank" rel="noopener noreferrer">${label}</a>`;
  });

  // Bold & italic
  s = s.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  s = s.replace(/(^|[^*])\*([^*\n]+)\*(?!\*)/g, "$1<em>$2</em>");
  s = s.replace(/(^|[^\w])_([^_\n]+)_(?!\w)/g, "$1<em>$2</em>");

  // Restore inline code
  s = s.replace(/\u0000CODE(\d+)\u0000/g, (_, i) => codeSpans[Number(i)] || "");
  return s;
}

function renderMarkdown(markdownText) {
  const src = String(markdownText ?? "").replace(/\r\n/g, "\n");
  if (!src) return "";

  const blocks = [];
  const fenceRe = /```([A-Za-z0-9_+-]*)\n([\s\S]*?)```/g;
  let lastIndex = 0;
  let match;

  while ((match = fenceRe.exec(src)) !== null) {
    if (match.index > lastIndex) {
      blocks.push({ type: "text", content: src.slice(lastIndex, match.index) });
    }
    blocks.push({ type: "code", lang: match[1] || "code", content: match[2] });
    lastIndex = fenceRe.lastIndex;
  }

  // Handle unclosed trailing code fence gracefully during live streaming
  const tail = src.slice(lastIndex);
  const openFence = tail.match(/```([A-Za-z0-9_+-]*)\n([\s\S]*)$/);
  if (openFence) {
    const before = tail.slice(0, openFence.index);
    if (before) blocks.push({ type: "text", content: before });
    blocks.push({ type: "code", lang: openFence[1] || "code", content: openFence[2] });
  } else if (tail) {
    blocks.push({ type: "text", content: tail });
  }

  return blocks
    .map((block) => {
      if (block.type === "code") {
        const cleanCode = block.content.replace(/\n$/, "");
        const encoded = encodeURIComponent(cleanCode);
        return (
          `<div class="code-block">` +
          `<div class="code-head"><span>${escapeHtml(block.lang)}</span>` +
          `<button class="copy-btn" type="button" data-copy-code="${encoded}">Copy</button></div>` +
          `<pre><code>${highlightCode(cleanCode)}</code></pre></div>`
        );
      }
      return renderMarkdownTextBlock(block.content);
    })
    .join("");
}

function renderMarkdownTextBlock(text) {
  const lines = text.split("\n");
  let html = "";
  let inUl = false;
  let inOl = false;
  let paraLines = [];

  const flushPara = () => {
    if (paraLines.length > 0) {
      html += `<p>${paraLines.map((l) => renderInlineMarkdown(l)).join("<br>")}</p>`;
      paraLines = [];
    }
  };
  const closeLists = () => {
    if (inUl) {
      html += "</ul>";
      inUl = false;
    }
    if (inOl) {
      html += "</ol>";
      inOl = false;
    }
  };

  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed) {
      flushPara();
      closeLists();
      continue;
    }

    const heading = line.match(/^(#{1,4})\s+(.+)$/);
    if (heading) {
      flushPara();
      closeLists();
      const lvl = heading[1].length;
      html += `<h${lvl}>${renderInlineMarkdown(heading[2])}</h${lvl}>`;
      continue;
    }

    if (/^[-*_]{3,}$/.test(trimmed)) {
      flushPara();
      closeLists();
      html += "<hr>";
      continue;
    }

    const quote = line.match(/^>\s?(.*)$/);
    if (quote) {
      flushPara();
      closeLists();
      html += `<blockquote>${renderInlineMarkdown(quote[1])}</blockquote>`;
      continue;
    }

    const ul = line.match(/^\s*[-*+]\s+(.+)$/);
    if (ul) {
      flushPara();
      if (inOl) {
        html += "</ol>";
        inOl = false;
      }
      if (!inUl) {
        html += "<ul>";
        inUl = true;
      }
      html += `<li>${renderInlineMarkdown(ul[1])}</li>`;
      continue;
    }

    const ol = line.match(/^\s*\d+[.)]\s+(.+)$/);
    if (ol) {
      flushPara();
      if (inUl) {
        html += "</ul>";
        inUl = false;
      }
      if (!inOl) {
        html += "<ol>";
        inOl = true;
      }
      html += `<li>${renderInlineMarkdown(ol[1])}</li>`;
      continue;
    }

    closeLists();
    paraLines.push(line);
  }

  flushPara();
  closeLists();
  return html;
}

function renderDiffHtml(diffText) {
  const raw = String(diffText ?? "").trimEnd();
  if (!raw) {
    return `<div class="diff-empty">No workspace changes yet.</div>`;
  }
  return raw
    .split("\n")
    .map((line) => {
      let cls = "diff-ctx";
      if (line.startsWith("+++") || line.startsWith("---") || line.startsWith("diff ")) {
        cls = "diff-meta";
      } else if (line.startsWith("@@")) {
        cls = "diff-hunk";
      } else if (line.startsWith("+")) {
        cls = "diff-add";
      } else if (line.startsWith("-")) {
        cls = "diff-del";
      }
      return `<div class="diff-line ${cls}">${escapeHtml(line || " ")}</div>`;
    })
    .join("");
}

// ---------------------------------------------------------------------------
// LocalStorage Persistence (Keys, Config, Sessions)
// ---------------------------------------------------------------------------
function loadStoredMap(key) {
  try {
    const parsed = safeJsonParse(localStorage.getItem(key), {});
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : {};
  } catch {
    return {};
  }
}

function showStorageWarning() {
  const banner = $("storageBanner");
  if (banner) banner.classList.remove("hidden");
  state.storageWarned = true;
}

function saveStoredJson(key, value) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
    return true;
  } catch (err) {
    console.warn("localStorage save failed:", key, err);
    showStorageWarning();
    return false;
  }
}

function getProviderKey(providerId) {
  return (state.localKeys[providerId] || "").trim();
}

function hasServerKey(providerId) {
  return Boolean(state.serverKeys && state.serverKeys[providerId]);
}

function getProviderMeta(providerId) {
  return (
    state.providers.find((p) => p.id === providerId) ||
    FALLBACK_PROVIDERS.find((p) => p.id === providerId) || {
      id: providerId,
      name: providerId,
      dialect: "openai",
      default_model: "",
      models: [],
    }
  );
}

function getActiveModelList(providerId) {
  const fetched = state.fetchedModels[providerId];
  if (Array.isArray(fetched) && fetched.length > 0) {
    return fetched.map((m) => (typeof m === "string" ? m : m.id)).filter(Boolean);
  }
  const meta = getProviderMeta(providerId);
  const models = Array.isArray(meta.models)
    ? meta.models.map((m) => (typeof m === "string" ? m : m.id || m.name)).filter(Boolean)
    : [];
  const def = meta.default_model || meta.defaultModel;
  if (def && !models.includes(def)) models.unshift(def);
  return models;
}

// ---------------------------------------------------------------------------
// Engine Configuration & Status Sync
// ---------------------------------------------------------------------------
function syncEngineConfig() {
  if (!state.engine) return;
  const effort = state.config.reasoning_effort === "max" ? "high" : state.config.reasoning_effort;
  const payload = {
    provider: state.config.provider,
    model: state.config.model,
    reasoning_effort: effort,
    permission_mode: state.config.permission_mode,
    theme: getCurrentTheme(),
  };
  const customUrl = (state.customBaseUrls[state.config.provider] || state.config.base_url || "").trim();
  if (customUrl) {
    payload.base_url = customUrl;
  }
  try {
    const statusRaw = state.engine.set_config(JSON.stringify(payload));
    const parsed = safeJsonParse(statusRaw, null);
    if (parsed) {
      state.status = parsed;
      if (Array.isArray(parsed.todos)) state.todos = parsed.todos;
      if (Array.isArray(parsed.checkpoints)) state.checkpoints = parsed.checkpoints;
    } else {
      refreshEngineStatus();
    }
  } catch (err) {
    console.error("set_config error:", err);
  }
  saveStoredJson(STORAGE_KEYS.config, state.config);
  renderAllControlsAndStatus();
}

function refreshEngineStatus() {
  if (!state.engine) return;
  try {
    const raw = state.engine.status_json();
    const parsed = safeJsonParse(raw, null);
    if (parsed) {
      state.status = parsed;
      if (Array.isArray(parsed.todos)) {
        state.todos = parsed.todos;
      }
      if (Array.isArray(parsed.checkpoints)) {
        state.checkpoints = parsed.checkpoints;
      }
    }
  } catch (err) {
    console.warn("status_json failed:", err);
  }
  renderAllControlsAndStatus();
}

function extractStatusMetrics() {
  const st = state.status || {};
  const usage = st.usage || st.tokens || st.stats || {};

  const promptTokens = Number(
    usage.prompt_tokens ?? usage.input_tokens ?? st.prompt_tokens ?? st.input_tokens ?? 0,
  );
  const cachedTokens = Number(
    usage.cached_tokens ??
      usage.cache_read_tokens ??
      usage.prompt_cache_hit_tokens ??
      st.cached_tokens ??
      0,
  );
  const completionTokens = Number(
    usage.completion_tokens ?? usage.output_tokens ?? st.completion_tokens ?? st.output_tokens ?? 0,
  );
  const reasoningTokens = Number(
    usage.reasoning_tokens ?? st.reasoning_tokens ?? 0,
  );
  const totalTokens = Number(
    usage.total_tokens ?? st.total_tokens ?? promptTokens + completionTokens,
  );

  const contextUsed = Number(
    st.estimated_tokens ?? st.context_tokens ?? st.context_used ?? usage.context_tokens ?? totalTokens,
  );
  const contextLimit = Number(
    st.context_window ?? st.context_limit ?? st.max_context_tokens ?? 128000,
  );
  const contextPct =
    st.context_used_pct != null
      ? Number(st.context_used_pct)
      : st.context_pct != null
        ? Number(st.context_pct)
        : contextLimit > 0
          ? Math.min(100, (contextUsed / contextLimit) * 100)
          : 0;

  const cacheHitPct =
    st.cache_hit_pct != null
      ? Number(st.cache_hit_pct)
      : st.cache_hit_rate != null
        ? Number(st.cache_hit_rate) * 100
        : promptTokens > 0
          ? Math.min(100, (cachedTokens / promptTokens) * 100)
          : 0;

  const costUsd = Number(
    st.total_cost_usd ?? st.estimated_cost_usd ?? st.cost_usd ?? usage.cost_usd ?? usage.estimated_cost_usd ?? 0,
  );
  const turns = Number(
    st.turns ?? st.turn_count ?? st.message_count ?? state.checkpoints.length ?? 0,
  );
  const toolCalls = Number(st.tool_calls ?? st.tool_call_count ?? 0);

  return {
    promptTokens,
    cachedTokens,
    completionTokens,
    reasoningTokens,
    totalTokens,
    contextUsed,
    contextLimit,
    contextPct: Number.isFinite(contextPct) ? Math.max(0, Math.min(100, contextPct)) : 0,
    cacheHitPct: Number.isFinite(cacheHitPct) ? Math.max(0, Math.min(100, cacheHitPct)) : 0,
    costUsd: Number.isFinite(costUsd) ? costUsd : 0,
    turns,
    toolCalls,
  };
}

function renderAllControlsAndStatus() {
  const providerId = state.config.provider;
  const meta = getProviderMeta(providerId);
  const localKey = getProviderKey(providerId);
  const serverKey = hasServerKey(providerId);
  const metrics = extractStatusMetrics();

  // Provider pills & key badges
  $("sbProviderPill").textContent = meta.name || providerId;
  $("topProviderText").textContent = `${providerId} · ${state.config.model || "model"}`;
  $("wModelBadge").textContent = `${providerId} / ${state.config.model || "default"}`;

  const badge = $("keyStatusBadge");
  const dot = $("topKeyDot");
  if (localKey) {
    badge.textContent = "Saved in browser";
    badge.className = "key-badge local";
    dot.className = "key-dot ok";
  } else if (serverKey) {
    badge.textContent = "Server demo key";
    badge.className = "key-badge demo";
    dot.className = "key-dot demo";
  } else {
    badge.textContent = "Key needed";
    badge.className = "key-badge required";
    dot.className = "key-dot missing";
  }

  const mobProviderText = $("mobProviderText");
  if (mobProviderText) mobProviderText.textContent = providerId;
  const mobKeyDot = $("mobKeyDot");
  if (mobKeyDot) mobKeyDot.className = dot.className;

  // Session allow-all indicator
  renderAllowAllNotice();

  // Composer readiness strip
  const readiness = $("composerReadiness");
  const readinessText = $("composerReadinessText");
  const readinessBtn = $("composerReadinessBtn");
  if (readiness && readinessText && readinessBtn) {
    if (!localKey && !serverKey) {
      readiness.classList.remove("hidden");
      readinessText.textContent = `No API key for ${providerId} — add a key to start`;
      readinessBtn.classList.remove("hidden");
      readinessBtn.textContent = "Add key";
    } else if (!localKey && serverKey) {
      readiness.classList.remove("hidden");
      readinessText.textContent = "Using server demo key";
      readinessBtn.classList.add("hidden");
    } else {
      readiness.classList.add("hidden");
    }
  }

  // Model selector sync
  populateModelSelect();

  // Effort & Permission Mode sync
  $("selEffort").value = state.config.reasoning_effort || "high";
  $("selMode").value = state.config.permission_mode || "auto-edit";

  // Bottom status bar (read-only telemetry)
  const modelLabel = state.config.model || providerId;
  const stModelEl = $("stModel");
  stModelEl.textContent = modelLabel;
  stModelEl.setAttribute("aria-label", `Current model: ${modelLabel}`);
  const effortLabel = state.config.reasoning_effort || "high";
  const stEffortEl = $("stEffort");
  stEffortEl.textContent = effortLabel;
  stEffortEl.setAttribute("aria-label", `Reasoning effort: ${effortLabel}`);
  const modeLabel = state.config.permission_mode || "auto-edit";
  const stMode = $("stMode");
  stMode.textContent = modeLabel;
  stMode.className = `st-seg st-mode ${state.config.permission_mode}`;
  stMode.setAttribute("aria-label", `Permission mode: ${modeLabel}`);

  const composer = $("composerBox");
  composer.classList.toggle("yolo", state.config.permission_mode === "yolo");

  // Context & Cost gauges
  const ctxPctRound = Math.round(metrics.contextPct);
  const cachePctRound = Math.round(metrics.cacheHitPct);

  $("ctxPctLabel").textContent = `${ctxPctRound}%`;
  const ctxFill = $("ctxBarFill");
  ctxFill.style.transform = `scaleX(${Math.max(0, Math.min(100, metrics.contextPct)) / 100})`;
  ctxFill.className = `gauge-fill ${metrics.contextPct >= 80 ? "warn" : "sage"}`;
  $("ctxTokensLabel").textContent = `${formatNumber(metrics.contextUsed)} / ${formatNumber(metrics.contextLimit)} tokens`;

  $("cachePctLabel").textContent = `${cachePctRound}%`;
  const cacheFill = $("cacheBarFill");
  if (cacheFill) cacheFill.style.transform = `scaleX(${Math.max(0, Math.min(100, metrics.cacheHitPct)) / 100})`;

  $("sbTotalTokens").textContent = formatNumber(metrics.totalTokens);
  $("sbCostUsd").textContent = formatUsd(metrics.costUsd);
  $("sbTurnsCount").textContent = String(metrics.turns);

  const stCtxEl = $("stCtx");
  stCtxEl.textContent = `${ctxPctRound}% ctx`;
  stCtxEl.setAttribute("aria-label", `Context usage: ${ctxPctRound}%`);
  const stCostEl = $("stCost");
  stCostEl.textContent = formatUsd(metrics.costUsd);
  stCostEl.setAttribute("aria-label", `Estimated cost: ${formatUsd(metrics.costUsd)}`);
  $("mobMeta").textContent = `${ctxPctRound}% · ${formatUsd(metrics.costUsd)}`;

  renderTodos();
}

function populateModelSelect() {
  const sel = $("selModel");
  const customInput = $("customModelInput");
  const providerId = state.config.provider;
  const models = getActiveModelList(providerId);
  const current = state.config.model || "";

  const isCustomProvider = providerId === "custom" && models.length === 0;
  sel.classList.toggle("hidden", isCustomProvider);
  customInput.classList.toggle("hidden", !isCustomProvider);

  if (isCustomProvider) {
    if (customInput.value !== current) customInput.value = current;
    return;
  }

  const list = [...models];
  if (current && !list.includes(current)) {
    list.unshift(current);
  }
  const existingOptions = Array.from(sel.options).map((o) => o.value);
  const same = existingOptions.length === list.length && existingOptions.every((v, i) => v === list[i]);
  if (!same) {
    sel.innerHTML = list
      .map((id) => `<option value="${escapeHtml(id)}">${escapeHtml(id)}</option>`)
      .join("");
  }
  if (current) {
    sel.value = current;
  } else if (list.length > 0) {
    state.config.model = list[0];
    sel.value = list[0];
  }
}

function renderTodos() {
  const listEl = $("todoList");
  const countEl = $("todoCount");
  const items = Array.isArray(state.todos) ? state.todos : [];
  countEl.textContent = String(items.length);

  if (items.length === 0) {
    listEl.innerHTML = `<div class="sb-empty">No active tasks</div>`;
    return;
  }

  listEl.innerHTML = items
    .map((item) => {
      const st = String(item.status || "pending").toLowerCase();
      const done = st === "completed" || st === "done";
      const running = st === "in_progress" || st === "running";
      const mark = done
        ? `<span class="todo-mark done">${iconSvg("check")}</span>`
        : `<span class="todo-mark${running ? " running" : ""}" aria-hidden="true"></span>`;
      const text = item.content || item.text || item.title || "";
      return `<div class="todo-item ${escapeHtml(st)}">${mark}<span>${escapeHtml(text)}</span></div>`;
    })
    .join("");
}

// ---------------------------------------------------------------------------
// Virtual Workspace Explorer (WASM VFS)
// ---------------------------------------------------------------------------
function normalizeFileEntries(raw) {
  const parsed = typeof raw === "string" ? safeJsonParse(raw, []) : raw;
  const arr = Array.isArray(parsed) ? parsed : Array.isArray(parsed?.files) ? parsed.files : [];
  return arr
    .map((entry) => {
      if (typeof entry === "string") {
        return { path: entry, bytes: 0, lines: 0, modified: false, created: false };
      }
      return {
        path: String(entry.path || ""),
        bytes: Number(entry.bytes ?? entry.size ?? 0),
        lines: Number(entry.lines ?? 0),
        modified: Boolean(entry.modified),
        created: Boolean(entry.created),
      };
    })
    .filter((f) => f.path)
    .sort((a, b) => a.path.localeCompare(b.path));
}

function refreshWorkspaceFiles() {
  if (!state.engine) return;
  try {
    state.files = normalizeFileEntries(state.engine.list_files_json());
  } catch (err) {
    console.warn("list_files_json failed:", err);
    state.files = [];
  }
  renderWorkspaceTree();
}

function fileIconForPath() {
  return iconSvg("file");
}

function buildTreeStructure(files) {
  const root = { dirs: new Map(), files: [] };
  for (const file of files) {
    const parts = file.path.split("/");
    let node = root;
    for (let i = 0; i < parts.length - 1; i++) {
      const seg = parts[i];
      if (!node.dirs.has(seg)) {
        node.dirs.set(seg, { dirs: new Map(), files: [] });
      }
      node = node.dirs.get(seg);
    }
    node.files.push({ ...file, name: parts[parts.length - 1] });
  }
  return root;
}

function renderWorkspaceTree() {
  const treeEl = $("fileTree");
  const emptyHint = $("wsEmptyHint");
  const count = state.files.length;
  const dirtyCount = state.files.filter((f) => f.modified || f.created).length;

  $("wsFileCount").textContent = String(count);
  $("topFileCount").textContent = String(count);
  const stWorkspaceEl = $("stWorkspace");
  stWorkspaceEl.textContent = dirtyCount > 0 ? `${count} files (${dirtyCount}*)` : `${count} files`;
  stWorkspaceEl.setAttribute(
    "aria-label",
    `Workspace files: ${count}${dirtyCount > 0 ? ` (${dirtyCount} modified)` : ""}`,
  );

  const tpl = state.templates.find((t) => t.id === state.currentTemplateId);
  const tplLabel = tpl ? tpl.name : "Workspace";
  $("wWorkspaceBadge").textContent = `${count} ${count === 1 ? "file" : "files"} · ${tplLabel}`;

  const modBadge = $("wsModifiedBadge");
  if (dirtyCount > 0) {
    modBadge.textContent = `${dirtyCount} ${dirtyCount === 1 ? "file" : "files"} changed`;
    modBadge.classList.add("dirty");
  } else {
    modBadge.textContent = "No changes";
    modBadge.classList.remove("dirty");
  }

  emptyHint.classList.toggle("hidden", count > 0);
  if (count === 0) {
    treeEl.innerHTML = "";
    return;
  }

  const root = buildTreeStructure(state.files);
  const rows = [];

  const walk = (node, prefix, depth) => {
    const dirNames = Array.from(node.dirs.keys()).sort((a, b) => a.localeCompare(b));
    for (const dirName of dirNames) {
      const fullDir = prefix ? `${prefix}/${dirName}` : dirName;
      const collapsed = state.collapsedDirs.has(fullDir);
      rows.push(
        `<button class="tree-dir-btn" type="button" data-dir="${escapeHtml(fullDir)}" style="padding-left:${8 + depth * 12}px" aria-expanded="${!collapsed}">` +
          `<span class="tree-caret${collapsed ? " collapsed" : ""}" aria-hidden="true"></span>` +
          `<span class="tree-name">${escapeHtml(dirName)}/</span>` +
          `</button>`,
      );
      if (!collapsed) {
        walk(node.dirs.get(dirName), fullDir, depth + 1);
      }
    }

    const sortedFiles = [...node.files].sort((a, b) => a.name.localeCompare(b.name));
    for (const file of sortedFiles) {
      const dirty = file.modified || file.created;
      rows.push(
        `<button class="tree-file-btn" type="button" data-file="${escapeHtml(file.path)}" style="padding-left:${24 + depth * 12}px" title="${escapeHtml(file.path)}">` +
          `<span class="tree-icon" aria-hidden="true">${fileIconForPath(file.path)}</span>` +
          `<span class="tree-name">${escapeHtml(file.name)}</span>` +
          (dirty ? `<span class="tree-mod-dot" title="Modified"></span>` : "") +
          `<span class="tree-size">${formatBytes(file.bytes)}</span>` +
          `</button>`,
      );
    }
  };

  walk(root, "", 0);
  treeEl.innerHTML = rows.join("");
}

function renderTemplateControls() {
  const select = $("wsTemplateSelect");
  const pills = $("wTemplatePills");
  const list = state.templates.length > 0 ? state.templates : FALLBACK_TEMPLATES;

  select.innerHTML = list
    .map(
      (t) =>
        `<option value="${escapeHtml(t.id)}"${t.id === state.currentTemplateId ? " selected" : ""}>${escapeHtml(t.name)} (${t.file_count ?? 0})</option>`,
    )
    .join("");

  pills.innerHTML = list
    .map(
      (t) =>
        `<button class="tpl-pill${t.id === state.currentTemplateId ? " active" : ""}" type="button" data-template="${escapeHtml(t.id)}" title="${escapeHtml(t.description || t.name)}">${escapeHtml(t.name)}</button>`,
    )
    .join("");
}

async function switchTemplate(templateId, skipConfirm = false) {
  if (!state.engine) return;
  const dirtyCount = state.files.filter((f) => f.modified || f.created).length;
  if (!skipConfirm) {
    if (!(await guardActiveTurn("switch workspace templates"))) {
      $("wsTemplateSelect").value = state.currentTemplateId;
      return;
    }
    const tplMeta = state.templates.find((t) => t.id === templateId) || FALLBACK_TEMPLATES.find((t) => t.id === templateId);
    const tplName = tplMeta?.name || templateId;
    const changedNote =
      dirtyCount > 0
        ? `${dirtyCount} changed ${dirtyCount === 1 ? "file" : "files"} will be lost.`
        : "No template diffs are pending, but the current workspace will be replaced.";
    const ok = await openConfirmDialog({
      title: "Switch workspace template?",
      message: `Switch to "${tplName}"? ${changedNote} Download a .zip backup first if you want to keep the current files.`,
      confirmLabel: "Switch template",
      cancelLabel: "Cancel",
      danger: true,
      secondaryLabel: "Download .zip first",
      onSecondary: () => downloadWorkspaceZip(),
    });
    if (!ok) {
      $("wsTemplateSelect").value = state.currentTemplateId;
      return;
    }
  }
  try {
    state.engine.load_template(templateId);
    state.currentTemplateId = templateId;
    state.collapsedDirs.clear();
    refreshWorkspaceFiles();
    renderTemplateControls();
    persistActiveSession();
    const tpl = state.templates.find((t) => t.id === templateId);
    showToast(`Loaded template: ${tpl?.name || templateId}`);
  } catch (err) {
    showToast(`Failed to load template: ${err}`, "err");
  }
}

async function importBrowserFiles(fileList) {
  if (!state.engine || !fileList || fileList.length === 0) return;
  let imported = 0;
  const skipped = { ignoredDir: 0, tooLarge: 0, binary: 0, error: 0 };

  for (const file of Array.from(fileList)) {
    const relPath = (file.webkitRelativePath || file.name || "").replace(/^\/+/, "");
    if (!relPath || relPath.includes("node_modules/") || relPath.startsWith(".git/")) {
      skipped.ignoredDir++;
      continue;
    }
    if (file.size > MAX_UPLOAD_BYTES) {
      skipped.tooLarge++;
      continue;
    }
    try {
      const buf = await file.arrayBuffer();
      const bytes = new Uint8Array(buf);
      // Skip likely binary files (null byte in first 4KB)
      let isBinary = false;
      const checkLen = Math.min(bytes.length, 4096);
      for (let i = 0; i < checkLen; i++) {
        if (bytes[i] === 0) {
          isBinary = true;
          break;
        }
      }
      if (isBinary) {
        skipped.binary++;
        continue;
      }
      const text = new TextDecoder("utf-8", { fatal: false }).decode(bytes);
      state.engine.write_file(relPath, text);
      imported++;
    } catch (err) {
      console.warn("Failed to import", relPath, err);
      skipped.error++;
    }
  }

  refreshWorkspaceFiles();
  persistActiveSession();
  const reasons = [];
  if (skipped.tooLarge) reasons.push(`${skipped.tooLarge} >2MB`);
  if (skipped.binary) reasons.push(`${skipped.binary} binary`);
  if (skipped.ignoredDir) reasons.push(`${skipped.ignoredDir} node_modules/.git`);
  if (skipped.error) reasons.push(`${skipped.error} unreadable`);
  const skippedTotal = skipped.tooLarge + skipped.binary + skipped.ignoredDir + skipped.error;
  const skipNote = skippedTotal ? ` · skipped ${skippedTotal} (${reasons.join(", ")})` : "";
  if (imported > 0) {
    showToast(`Imported ${imported} ${imported === 1 ? "file" : "files"}${skipNote}`);
  } else {
    showToast(`No text files imported${skipNote}`, "warn");
  }
}

async function collectDroppedEntries(dataTransfer) {
  const collected = [];
  const items = dataTransfer.items ? Array.from(dataTransfer.items) : [];

  const readEntry = (entry, prefix = "") =>
    new Promise((resolve) => {
      if (entry.isFile) {
        entry.file(
          (file) => {
            Object.defineProperty(file, "webkitRelativePath", {
              value: prefix ? `${prefix}/${file.name}` : file.name,
              configurable: true,
            });
            collected.push(file);
            resolve();
          },
          () => resolve(),
        );
      } else if (entry.isDirectory) {
        const reader = entry.createReader();
        const dirPath = prefix ? `${prefix}/${entry.name}` : entry.name;
        const readBatch = () => {
          reader.readEntries(
            async (entries) => {
              if (!entries.length) {
                resolve();
                return;
              }
              for (const child of entries) {
                await readEntry(child, dirPath);
              }
              readBatch();
            },
            () => resolve(),
          );
        };
        readBatch();
      } else {
        resolve();
      }
    });

  const hasWebkitEntries = items.some((it) => typeof it.webkitGetAsEntry === "function");
  if (hasWebkitEntries) {
    for (const item of items) {
      const entry = item.webkitGetAsEntry();
      if (entry) await readEntry(entry, "");
    }
  } else if (dataTransfer.files) {
    collected.push(...Array.from(dataTransfer.files));
  }
  return collected;
}

function downloadWorkspaceZip() {
  if (!state.engine) return;
  try {
    const zipBytes = state.engine.export_workspace_zip();
    const blob = new Blob([zipBytes], { type: "application/zip" });
    triggerDownload(blob, "tern-workspace.zip");
    showToast("Downloaded tern-workspace.zip");
  } catch (err) {
    showToast(`ZIP export failed: ${err}`, "err");
  }
}

// ---------------------------------------------------------------------------
// File Viewer / Editor Modal
// ---------------------------------------------------------------------------
function openFileModal(path, initialTab = "edit") {
  if (!state.engine) return;
  let content = "";
  try {
    content = state.engine.read_file(path);
  } catch (err) {
    showToast(`Cannot open ${path}: ${err}`, "err");
    return;
  }

  state.activeFilePath = path;
  state.fileEditorOriginal = content;
  state.fileEditorDirty = false;
  $("fileModalPath").textContent = path;
  $("fileEditorTextarea").value = content;
  updateFileModalStats();
  setFileModalTab(initialTab);
  openModal("fileModal");
}

function renderFileModalTitle() {
  const titleEl = $("fileModalPath");
  if (!titleEl || !state.activeFilePath) return;
  titleEl.textContent = state.fileEditorDirty ? `${state.activeFilePath} • unsaved` : state.activeFilePath;
}

function updateFileModalStats() {
  const val = $("fileEditorTextarea").value;
  const lines = val ? val.split("\n").length : 0;
  const bytes = new TextEncoder().encode(val).length;
  state.fileEditorDirty = val !== state.fileEditorOriginal;
  renderFileModalTitle();
  $("fileModalMeta").textContent = formatBytes(bytes);
  $("fileEditorStats").textContent = `${lines} ${lines === 1 ? "line" : "lines"} · ${formatBytes(bytes)}`;
}

async function attemptCloseFileModal(force = false) {
  if (!force && state.fileEditorDirty) {
    const ok = await openConfirmDialog({
      title: "Discard unsaved changes?",
      message: `You have unsaved edits to ${state.activeFilePath}. Close without saving?`,
      confirmLabel: "Discard & Close",
      cancelLabel: "Keep editing",
      danger: true,
    });
    if (!ok) return;
  }
  state.fileEditorDirty = false;
  closeModal("fileModal");
}

function setFileModalTab(tab) {
  state.activeFileTab = tab;
  const tabMap = {
    edit: $("tabFileEdit"),
    preview: $("tabFilePreview"),
    diff: $("tabFileDiff"),
  };
  for (const [key, btn] of Object.entries(tabMap)) {
    if (!btn) continue;
    const active = key === tab;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-selected", String(active));
    btn.setAttribute("tabindex", active ? "0" : "-1");
  }

  const editor = $("fileEditorTextarea");
  const preview = $("filePreviewCode");
  const diffView = $("fileDiffView");

  editor.classList.toggle("hidden", tab !== "edit");
  preview.classList.toggle("hidden", tab !== "preview");
  diffView.classList.toggle("hidden", tab !== "diff");
  editor.setAttribute("aria-hidden", String(tab !== "edit"));
  preview.setAttribute("aria-hidden", String(tab !== "preview"));
  diffView.setAttribute("aria-hidden", String(tab !== "diff"));

  if (tab === "preview") {
    const lines = editor.value.replace(/\r\n/g, "\n").split("\n");
    preview.innerHTML = lines
      .map(
        (line, idx) =>
          `<div class="code-line"><span class="code-ln">${idx + 1}</span><span class="code-src">${highlightCode(line)}</span></div>`,
      )
      .join("");
  } else if (tab === "diff" && state.engine && state.activeFilePath) {
    let diff = "";
    try {
      diff = state.engine.workspace_diff(state.activeFilePath);
    } catch (err) {
      diff = `Error computing diff: ${err}`;
    }
    diffView.innerHTML = renderDiffHtml(diff);
  }
}

function saveActiveFile() {
  if (!state.engine || !state.activeFilePath) return;
  try {
    const value = $("fileEditorTextarea").value;
    state.engine.write_file(state.activeFilePath, value);
    state.fileEditorOriginal = value;
    state.fileEditorDirty = false;
    renderFileModalTitle();
    refreshWorkspaceFiles();
    persistActiveSession();
    showToast(`Saved ${state.activeFilePath}`);
    if (state.activeFileTab === "diff") {
      setFileModalTab("diff");
    }
  } catch (err) {
    showToast(`Save failed: ${err}`, "err");
  }
}

async function deleteActiveFile() {
  if (!state.engine || !state.activeFilePath) return;
  const path = state.activeFilePath;
  const ok = await openConfirmDialog({
    title: "Delete file?",
    message: `Delete ${path} from the virtual workspace? This cannot be undone.`,
    confirmLabel: "Delete file",
    cancelLabel: "Cancel",
    danger: true,
  });
  if (!ok) return;
  try {
    state.engine.delete_file(path);
    state.fileEditorDirty = false;
    closeModal("fileModal");
    refreshWorkspaceFiles();
    persistActiveSession();
    showToast(`Deleted ${path}`);
  } catch (err) {
    showToast(`Delete failed: ${err}`, "err");
  }
}

// ---------------------------------------------------------------------------
// Transcript Rendering
// ---------------------------------------------------------------------------
function hideWelcome() {
  $("welcome").classList.add("hidden");
}

function showWelcomeIfEmpty() {
  const hasEntries = $("messages").children.length > 0;
  $("welcome").classList.toggle("hidden", hasEntries);
}

function scrollToBottom(force = false) {
  const el = $("transcript");
  if (force || state.autoScroll) {
    el.scrollTop = el.scrollHeight;
  }
}

function appendUserEntry(text, images = [], recordLog = true) {
  hideWelcome();
  const entry = document.createElement("div");
  entry.className = "entry entry-user";

  let html = `<div class="entry-user-row"><span class="u-prompt">›</span><div class="u-text">${escapeHtml(text)}</div></div>`;
  if (images.length > 0) {
    html += `<div class="u-images">${images
      .map((img) => {
        const src = typeof img === "string" ? img : img.dataUrl || img.url || "";
        return `<img class="u-img-thumb" src="${escapeHtml(src)}" alt="Attached image">`;
      })
      .join("")}</div>`;
  }
  entry.innerHTML = html;
  $("messages").appendChild(entry);
  if (recordLog) {
    state.transcriptLog.push({ kind: "user", text, images: images.map((i) => (typeof i === "string" ? i : i.dataUrl)) });
  }
  scrollToBottom(true);
  return entry;
}

function appendAssistantEntry(text, reasoning = "", recordLog = true) {
  hideWelcome();
  if (reasoning) {
    const det = document.createElement("details");
    det.className = "entry entry-reasoning";
    det.innerHTML = `<summary>Thinking (${formatNumber(reasoning.length)} chars)</summary><div class="r-body">${escapeHtml(reasoning)}</div>`;
    $("messages").appendChild(det);
  }
  if (text) {
    const div = document.createElement("div");
    div.className = "entry entry-assistant";
    div.innerHTML = renderMarkdown(text);
    $("messages").appendChild(div);
  }
  if (recordLog && (text || reasoning)) {
    state.transcriptLog.push({ kind: "assistant", text, reasoning });
  }
  scrollToBottom();
}

function appendInfoEntry(text, isError = false, recordLog = false) {
  hideWelcome();
  const div = document.createElement("div");
  div.className = `entry ${isError ? "entry-error" : "entry-info"}`;
  div.textContent = text;
  $("messages").appendChild(div);
  if (recordLog) {
    state.transcriptLog.push({ kind: isError ? "error" : "info", text });
  }
  scrollToBottom();
  return div;
}

function summarizeToolArgs(name, argsObj) {
  if (!argsObj || typeof argsObj !== "object") return "";
  if (argsObj.path) return String(argsObj.path);
  if (argsObj.pattern) return String(argsObj.pattern);
  if (argsObj.url) return String(argsObj.url);
  if (argsObj.query) return String(argsObj.query);
  if (Array.isArray(argsObj.todos)) return `${argsObj.todos.length} todo items`;
  const keys = Object.keys(argsObj);
  if (keys.length === 0) return "";
  return `${keys[0]}=${String(argsObj[keys[0]]).slice(0, 48)}`;
}

function createToolCard(name, summary, status = "running") {
  hideWelcome();
  const card = document.createElement("div");
  card.className = `entry entry-tool ${status}`;

  const headBtn = document.createElement("button");
  headBtn.type = "button";
  headBtn.className = "tool-head";
  headBtn.innerHTML =
    `${iconSvg("tool", "tool-glyph")}` +
    `<span class="tool-name">${escapeHtml(name)}</span>` +
    `<span class="tool-summary">${escapeHtml(summary)}</span>` +
    `<span class="tool-status">${status === "running" ? '<span class="tool-spin"></span> running' : status === "error" ? "error" : "done"}</span>`;

  const body = document.createElement("div");
  body.className = "tool-body hidden";

  headBtn.addEventListener("click", () => {
    body.classList.toggle("hidden");
  });

  card.appendChild(headBtn);
  card.appendChild(body);
  $("messages").appendChild(card);
  scrollToBottom();

  return {
    card,
    setResult(output, isError = false, diff = "") {
      card.className = `entry entry-tool ${isError ? "error" : "done"}`;
      const statusEl = headBtn.querySelector(".tool-status");
      if (statusEl) {
        statusEl.textContent = isError ? "error" : "done";
      }
      let bodyHtml = "";
      if (diff && diff.trim()) {
        bodyHtml += `<div class="diff-viewer">${renderDiffHtml(diff)}</div>`;
      }
      if (output && output.trim()) {
        bodyHtml += `<pre class="tool-out">${escapeHtml(output)}</pre>`;
      }
      body.innerHTML = bodyHtml || `<pre class="tool-out">(no output)</pre>`;
      if (diff && diff.trim()) {
        body.classList.remove("hidden");
      }
      scrollToBottom();
    },
  };
}

// ---------------------------------------------------------------------------
// Live Stream Coalescing via requestAnimationFrame
// ---------------------------------------------------------------------------
function ensureStreamLiveNodes() {
  hideWelcome();
  if (!state.streamLive) {
    state.streamLive = {
      text: "",
      reasoning: "",
      reasoningEl: null,
      reasoningSummaryEl: null,
      reasoningBodyEl: null,
      assistantEl: null,
      lastRenderedLen: 0,
      lastRenderAt: 0,
      renderTimer: null,
    };
  }
  return state.streamLive;
}

function scheduleStreamRender() {
  if (state.rafId != null) return;
  state.rafId = requestAnimationFrame(() => {
    state.rafId = null;
    flushStreamRender(false);
  });
}

function flushStreamRender(isFinal = false) {
  const live = state.streamLive;
  if (!live) return;

  if (live.reasoning) {
    if (!live.reasoningEl) {
      const det = document.createElement("details");
      det.className = "entry entry-reasoning";
      det.open = !isFinal;
      const sum = document.createElement("summary");
      sum.textContent = "Thinking…";
      const body = document.createElement("div");
      body.className = "r-body";
      det.appendChild(sum);
      det.appendChild(body);
      if (live.assistantEl) {
        $("messages").insertBefore(det, live.assistantEl);
      } else {
        $("messages").appendChild(det);
      }
      live.reasoningEl = det;
      live.reasoningSummaryEl = sum;
      live.reasoningBodyEl = body;
    }
    live.reasoningBodyEl.textContent = live.reasoning;
    live.reasoningSummaryEl.textContent = isFinal
      ? `Thinking (${formatNumber(live.reasoning.length)} chars)`
      : `Thinking… (${formatNumber(live.reasoning.length)} chars)`;
    if (isFinal) {
      live.reasoningEl.open = false;
    }
  }

  if (live.text) {
    if (!live.assistantEl) {
      const div = document.createElement("div");
      div.className = "entry entry-assistant";
      $("messages").appendChild(div);
      live.assistantEl = div;
    }
    if (isFinal) {
      live.assistantEl.innerHTML = renderMarkdown(live.text);
      live.lastRenderedLen = live.text.length;
      live.lastRenderAt = performance.now();
    } else if (live.lastRenderedLen !== live.text.length) {
      const now = performance.now();
      const elapsed = now - (live.lastRenderAt || 0);
      if (elapsed >= 150) {
        live.assistantEl.innerHTML = renderMarkdown(live.text) + '<span class="caret"></span>';
        live.lastRenderedLen = live.text.length;
        live.lastRenderAt = now;
      } else if (!live.renderTimer) {
        live.renderTimer = setTimeout(() => {
          if (!state.streamLive) return;
          state.streamLive.renderTimer = null;
          scheduleStreamRender();
        }, Math.max(16, 150 - elapsed));
      }
    }
  }

  scrollToBottom();
}

function finalizeStreamLive() {
  if (state.rafId != null) {
    cancelAnimationFrame(state.rafId);
    state.rafId = null;
  }
  if (!state.streamLive) return;
  if (state.streamLive.renderTimer) {
    clearTimeout(state.streamLive.renderTimer);
    state.streamLive.renderTimer = null;
  }
  flushStreamRender(true);
  if (state.streamLive.text || state.streamLive.reasoning) {
    state.transcriptLog.push({
      kind: "assistant",
      text: state.streamLive.text,
      reasoning: state.streamLive.reasoning,
    });
  }
  state.streamLive = null;
}

// ---------------------------------------------------------------------------
// Inline Tool Approval Flow
// ---------------------------------------------------------------------------
function shouldPromptApproval(toolName) {
  if (state.allowAllSession) return false;
  const mode = state.config.permission_mode;
  if (mode === "yolo") return false;
  if (READ_ONLY_TOOLS.has(toolName)) return false;
  if (mode === "auto-edit") {
    return DESTRUCTIVE_TOOLS.has(toolName);
  }
  // mode === "ask"
  return MUTATING_TOOLS.has(toolName) || toolName === "web_fetch";
}

function buildPreviewDiff(toolName, argsObj) {
  if (!state.engine || !argsObj || !argsObj.path) return "";
  try {
    if (toolName === "write" || toolName === "write_file") {
      const content = String(argsObj.content ?? "");
      const lines = content.split("\n").slice(0, 40);
      return `+++ b/${argsObj.path}\n` + lines.map((l) => `+${l}`).join("\n");
    }
    if (toolName === "edit" || toolName === "edit_file") {
      const oldLines = String(argsObj.old_string ?? "").split("\n").map((l) => `-${l}`);
      const newLines = String(argsObj.new_string ?? "").split("\n").map((l) => `+${l}`);
      return `--- a/${argsObj.path}\n+++ b/${argsObj.path}\n${oldLines.join("\n")}\n${newLines.join("\n")}`;
    }
    if (toolName === "delete_file" || toolName === "delete") {
      return `--- a/${argsObj.path}\n+++ /dev/null\n-(file will be deleted from virtual workspace)`;
    }
  } catch (_) {}
  return "";
}

function renderAllowAllNotice() {
  const el = $("allowAllNotice");
  if (!el) return;
  el.classList.toggle("hidden", !state.allowAllSession);
}

function requestUserApproval(toolName, argsObj, diffText = "") {
  return new Promise((resolve) => {
    state.pendingApproval = { resolve };
    state.approvalReturnFocus =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const banner = $("approval");
    const titleTextEl = $("apprTitleText");
    if (titleTextEl) titleTextEl.textContent = `Approval required · ${toolName}`;
    $("apprDetail").textContent = summarizeToolArgs(toolName, argsObj) || JSON.stringify(argsObj || {});
    $("apprReason").textContent =
      state.config.permission_mode === "ask"
        ? "Permission mode is set to 'ask'. Review this operation before executing."
        : "Destructive operation requires confirmation in 'auto-edit' mode.";

    const diffEl = $("apprDiff");
    const preview = diffText || buildPreviewDiff(toolName, argsObj);
    if (preview) {
      diffEl.innerHTML = renderDiffHtml(preview);
      diffEl.classList.remove("hidden");
    } else {
      diffEl.classList.add("hidden");
      diffEl.innerHTML = "";
    }

    banner.classList.remove("hidden");
    const live = $("liveStatus");
    if (live) live.textContent = `Approval required: ${toolName}`;
    scrollToBottom(true);
    const allowBtn = $("btnApprAllow");
    if (allowBtn) {
      try { allowBtn.focus(); } catch (_) {}
    }
  });
}

function resolvePendingApproval(decision) {
  const pending = state.pendingApproval;
  const wasVisible = !$("approval").classList.contains("hidden");
  const returnFocus = state.approvalReturnFocus;
  state.approvalReturnFocus = null;
  state.pendingApproval = null;
  $("approval").classList.add("hidden");
  if (wasVisible && returnFocus && document.contains(returnFocus) && !returnFocus.closest("[inert]")) {
    try { returnFocus.focus(); } catch (_) {}
  }
  if (!pending) return;

  if (decision === "yolo") {
    state.allowAllSession = true;
    renderAllowAllNotice();
    showToast("Allow All enabled for this session", "warn");
    pending.resolve(true);
  } else {
    pending.resolve(decision === "allow");
  }
}

function resetAllowAllToAsk() {
  state.allowAllSession = false;
  state.config.permission_mode = "ask";
  if (state.engine) {
    syncEngineConfig();
  } else {
    renderAllControlsAndStatus();
  }
  renderAllowAllNotice();
  showToast("Permission mode: ask");
}

// ---------------------------------------------------------------------------
// Local Auth (Cloudflare deployment password) UI & Flow
// ---------------------------------------------------------------------------
function setAuthError(message = "") {
  const el = $("authError");
  if (!el) return;
  const input = $("authPasswordInput");
  if (message) {
    el.textContent = message;
    el.hidden = false;
    if (input) {
      input.setAttribute("aria-invalid", "true");
      input.setAttribute("aria-describedby", "authError");
    }
  } else {
    el.textContent = "";
    el.hidden = true;
    if (input) {
      input.removeAttribute("aria-invalid");
      input.removeAttribute("aria-describedby");
    }
  }
}

function showAuthUnavailable(message) {
  state.authAvailable = false;
  state.authUnavailable = true;
  const overlay = $("authOverlay");
  if (!overlay) return;
  if (overlay.hidden) state.authReturnFocus = document.activeElement;
  overlay.hidden = false;
  const signOut = $("signOutBtn");
  if (signOut) signOut.hidden = true;
  const msg = $("authUnavailableMsg");
  if (msg) msg.textContent = message || "Unable to verify sign-in status. The server may be unreachable.";
  const panel = $("authUnavailable");
  if (panel) panel.classList.remove("hidden");
  const form = $("authForm");
  if (form) form.classList.add("hidden");
  setAuthError("");
  updateInertState();
  const retry = $("authRetryBtn");
  if (retry) setTimeout(() => { try { retry.focus(); } catch (_) {} }, 40);
}

function hideAuthUnavailable() {
  state.authUnavailable = false;
  const panel = $("authUnavailable");
  if (panel) panel.classList.add("hidden");
  const form = $("authForm");
  if (form) form.classList.remove("hidden");
}

function openAuthOverlay(message = "") {
  const overlay = $("authOverlay");
  if (!overlay) return;
  if (overlay.hidden) state.authReturnFocus = document.activeElement;
  overlay.hidden = false;
  hideAuthUnavailable();
  const signOut = $("signOutBtn");
  if (signOut) signOut.hidden = true;
  setAuthError(message);
  updateInertState();
  const input = $("authPasswordInput");
  if (input) {
    setTimeout(() => {
      try {
        input.focus();
      } catch (_) {}
    }, 40);
  }
}

function closeAuthOverlay() {
  const overlay = $("authOverlay");
  if (!overlay) return;
  const wasOpen = !overlay.hidden;
  overlay.hidden = true;
  hideAuthUnavailable();
  setAuthError("");
  const input = $("authPasswordInput");
  if (input && input.type !== "password") input.type = "password";
  const toggle = $("authToggleVisibility");
  if (toggle) {
    toggle.textContent = "Show";
    toggle.setAttribute("aria-label", "Show password");
    toggle.setAttribute("aria-pressed", "false");
  }
  updateInertState();
  if (wasOpen) {
    const ret = state.authReturnFocus;
    state.authReturnFocus = null;
    if (ret && document.contains(ret) && !ret.closest("[inert]")) {
      try { ret.focus(); } catch (_) {}
    }
  }
}

function syncAuthUi() {
  if (state.authUnavailable) return;
  if (state.authEnabled && !state.authenticated) {
    openAuthOverlay();
    return;
  }
  closeAuthOverlay();
  const signOut = $("signOutBtn");
  if (signOut) signOut.hidden = !(state.authEnabled && state.authenticated);
}

async function checkAuthStatus() {
  try {
    const resp = await fetch("/api/auth/status", {
      method: "GET",
      credentials: "same-origin",
      cache: "no-store",
    });
    if (!resp.ok) {
      showAuthUnavailable(`Could not verify sign-in status (HTTP ${resp.status}). Check the server and retry.`);
      return false;
    }
    const data = await resp.json().catch(() => null);
    if (!data || typeof data !== "object") {
      showAuthUnavailable("Sign-in status response was invalid. Retry to check again.");
      return false;
    }
    state.authAvailable = true;
    state.authUnavailable = false;
    state.authEnabled = Boolean(data.auth_enabled);
    state.authenticated = data.authenticated !== false;
    hideAuthUnavailable();
    syncAuthUi();
    return true;
  } catch (err) {
    console.warn("Auth status check failed:", err);
    showAuthUnavailable("Can't reach the server to verify sign-in status. Check your connection and retry.");
    return false;
  }
}

async function handleAuthLogin(e) {
  if (e) e.preventDefault();
  const input = $("authPasswordInput");
  const btn = $("authSubmitBtn");
  if (!input || !btn || btn.disabled) return;

  const password = input.value;
  if (!password) {
    setAuthError("Enter the deployment password.");
    input.focus();
    return;
  }

  const originalLabel = btn.textContent || "Sign in";
  btn.disabled = true;
  btn.textContent = "Signing in…";
  setAuthError("");

  try {
    const resp = await fetch("/api/auth/login", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      credentials: "same-origin",
      body: JSON.stringify({ password }),
    });
    const data = await resp.json().catch(() => ({}));

    if (resp.ok) {
      input.value = "";
      setAuthError("");
      state.authEnabled = data.auth_enabled !== false;
      state.authenticated = true;
      state.authUnavailable = false;
      closeAuthOverlay();
      const signOut = $("signOutBtn");
      if (signOut) signOut.hidden = !(state.authEnabled && state.authenticated);
      showToast("Signed in");
      if (!state.wasmReady) {
        await initializeApp();
      }
      await fetchHealth();
      renderAllControlsAndStatus();
      return;
    }

    if (resp.status === 429) {
      const secs = data.retry_after_sec;
      const base = data.error || "Too many sign-in attempts.";
      setAuthError(secs != null ? `${base} Try again in ${secs}s.` : base);
    } else if (resp.status === 401) {
      setAuthError(data.error || "Incorrect password.");
    } else {
      setAuthError(data.error || `Sign in failed (HTTP ${resp.status}).`);
    }
    input.select();
    input.focus();
  } catch (err) {
    setAuthError("Unable to reach the server. Please try again.");
    input.select();
    input.focus();
  } finally {
    btn.disabled = false;
    btn.textContent = originalLabel;
  }
}

async function handleSignOut({ clearBrowserData = false } = {}) {
  stopStreaming();
  try {
    await fetch("/api/auth/logout", {
      method: "POST",
      credentials: "same-origin",
    });
  } catch (err) {
    console.warn("Logout request failed:", err);
  }
  state.authEnabled = true;
  state.authenticated = false;
  state.serverKeys = {};
  if (clearBrowserData) {
    for (const key of [
      STORAGE_KEYS.apiKeys,
      STORAGE_KEYS.baseUrls,
      STORAGE_KEYS.sessions,
      STORAGE_KEYS.activeSessionId,
      STORAGE_KEYS.config,
    ]) {
      try { localStorage.removeItem(key); } catch (_) {}
    }
    state.localKeys = {};
    state.customBaseUrls = {};
    state.providerDrafts = {};
    state.sessions = [];
    state.activeSessionId = null;
    state.transcriptLog = [];
    state.checkpoints = [];
    state.todos = [];
    state.allowAllSession = false;
    state.pendingFollowUp = null;
    state.files = [];
    if (state.engine) {
      try {
        state.engine.clear_history();
        state.engine.load_template("empty");
      } catch (_) {}
      refreshWorkspaceFiles();
    }
    $("messages").innerHTML = "";
    showWelcomeIfEmpty();
  }
  const signOut = $("signOutBtn");
  if (signOut) signOut.hidden = true;
  const input = $("authPasswordInput");
  if (input) input.value = "";
  openAuthOverlay("");
  renderAllControlsAndStatus();
  showToast(clearBrowserData ? "Signed out and cleared browser data" : "Signed out");
}

function toggleAuthPasswordVisibility() {
  const input = $("authPasswordInput");
  const toggle = $("authToggleVisibility");
  if (!input || !toggle) return;
  const show = input.type === "password";
  input.type = show ? "text" : "password";
  toggle.textContent = show ? "Hide" : "Show";
  toggle.setAttribute("aria-label", show ? "Hide password" : "Show password");
  toggle.setAttribute("aria-pressed", show ? "true" : "false");
  input.focus();
}

async function handleAuthRequiredResponse(resp) {
  if (!resp || resp.status !== 401) return false;
  let data = null;
  try {
    data = await resp.clone().json();
  } catch (_) {
    return false;
  }
  if (!data || data.auth_required !== true) return false;
  state.authEnabled = true;
  state.authenticated = false;
  const signOut = $("signOutBtn");
  if (signOut) signOut.hidden = true;
  openAuthOverlay("Session expired. Please sign in again.");
  return true;
}

// ---------------------------------------------------------------------------
// Cloudflare Worker Proxy Helpers
// ---------------------------------------------------------------------------
async function fetchHealth() {
  try {
    const resp = await fetch("/api/health", { method: "GET", credentials: "same-origin" });
    if (!resp.ok) return;
    const data = await resp.json();
    if (data && typeof data.server_keys === "object") {
      state.serverKeys = data.server_keys;
    } else {
      state.serverKeys = {};
    }
    renderAllControlsAndStatus();
  } catch (err) {
    console.warn("Health check skipped/failed:", err);
  }
}

async function fetchModelsForProvider(providerId, overrides = {}) {
  const headers = { "Content-Type": "application/json" };
  const key = overrides.key != null ? String(overrides.key).trim() : getProviderKey(providerId);
  if (key) headers["X-Tern-Api-Key"] = key;

  const body = { provider: providerId };
  const baseUrl =
    overrides.baseUrl != null
      ? String(overrides.baseUrl).trim()
      : (state.customBaseUrls[providerId] || "").trim();
  if (baseUrl) body.base_url = baseUrl;

  const resp = await fetch("/api/proxy/models", {
    method: "POST",
    headers,
    credentials: "same-origin",
    body: JSON.stringify(body),
  });
  if (await handleAuthRequiredResponse(resp)) {
    throw new Error("Session expired. Please sign in again.");
  }
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok) {
    throw new Error(data.error || `HTTP ${resp.status}`);
  }
  const models = Array.isArray(data.models) ? data.models : [];
  state.fetchedModels[providerId] = models;
  if (providerId === state.config.provider) {
    populateModelSelect();
  }
  return models;
}

async function executeProxyWebFetch(url, maxChars = 16000) {
  const resp = await fetch("/api/proxy/fetch", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    credentials: "same-origin",
    body: JSON.stringify({ url, max_chars: maxChars }),
  });
  if (await handleAuthRequiredResponse(resp)) {
    return { ok: false, text: "Session expired. Please sign in again." };
  }
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok) {
    return {
      ok: false,
      text: `web_fetch failed (${resp.status}): ${data.error || resp.statusText}`,
    };
  }
  const header = [
    `URL: ${data.final_url || data.url || url}`,
    `Status: ${data.status ?? 200}`,
    data.content_type ? `Content-Type: ${data.content_type}` : "",
    data.truncated ? `Truncated: true` : "",
  ]
    .filter(Boolean)
    .join(" | ");
  return {
    ok: true,
    text: `${header}\n\n${data.content || ""}`,
  };
}

// ---------------------------------------------------------------------------
// Core Agent Turn & Streaming Loop
// ---------------------------------------------------------------------------
function setStreamingUI(active, statusText = "") {
  state.isStreaming = active;
  $("composerBox").classList.toggle("streaming", active);
  $("btnSend").classList.toggle("hidden", active);
  $("btnStop").classList.toggle("hidden", !active);
  const live = $("liveStatus");
  live.classList.toggle("busy", active);
  live.innerHTML = active
    ? `<span class="tool-spin"></span><span>${escapeHtml(statusText || "Streaming response…")}</span>`
    : escapeHtml(statusText);
}

function stopStreaming() {
  state.pendingFollowUp = null;
  if (state.abortController) {
    state.abortController.abort();
    state.abortController = null;
  }
  if (state.pendingApproval) {
    resolvePendingApproval("deny");
  }
}

async function guardActiveTurn(actionLabel) {
  if (!state.isStreaming && !state.pendingApproval) return true;
  const ok = await openConfirmDialog({
    title: "Stop active turn?",
    message: `A turn is still running. Stop it and ${actionLabel}?`,
    confirmLabel: "Stop & continue",
    cancelLabel: "Keep running",
    danger: true,
  });
  if (!ok) return false;
  stopStreaming();
  state.pendingFollowUp = null;
  const approval = $("approval");
  if (approval) approval.classList.add("hidden");
  await new Promise((r) => setTimeout(r, 0));
  return true;
}

function processSseEvents(events) {
  if (!Array.isArray(events)) return;
  for (const ev of events) {
    if (!ev || typeof ev !== "object") continue;
    const type = ev.type || ev.kind || ev.event || "";

    if (type === "text_delta" || type === "TextDelta" || type === "content_delta" || typeof ev.text_delta === "string") {
      const delta = ev.delta ?? ev.text ?? ev.text_delta ?? "";
      if (delta) {
        const live = ensureStreamLiveNodes();
        live.text += delta;
        scheduleStreamRender();
      }
    } else if (
      type === "reasoning_delta" ||
      type === "ReasoningDelta" ||
      type === "thinking_delta" ||
      typeof ev.reasoning_delta === "string"
    ) {
      const delta = ev.delta ?? ev.text ?? ev.reasoning_delta ?? "";
      if (delta) {
        const live = ensureStreamLiveNodes();
        live.reasoning += delta;
        scheduleStreamRender();
      }
    } else if (type === "tool_call_start" || type === "tool_call_delta") {
      const toolName = ev.name || ev.tool_name || "tool";
      setStreamingUI(true, `Preparing tool call: ${toolName}…`);
    } else if (type === "usage") {
      refreshEngineStatus();
    } else if (type === "error") {
      appendInfoEntry(ev.message || ev.error || "Stream error", true, true);
    }
  }
}

function clearComposerInput(expectedText = null) {
  const input = $("input");
  if (input && (expectedText == null || input.value.trim() === String(expectedText).trim())) {
    input.value = "";
    autoResizeInput();
  }
  state.attachments = [];
  renderAttachmentBar();
  closeSlashMenu();
}

async function sendUserMessage(rawText) {
  if (!state.wasmReady || !state.engine) {
    showToast("Engine is not ready yet.", "err");
    return;
  }

  const text = String(rawText ?? "").trim();
  const images = [...state.attachments];
  if (!text && images.length === 0) return;

  if (state.isStreaming) {
    if (text.startsWith("/") && images.length === 0) {
      showToast("Finish or stop the current response before running a slash command.", "warn");
      return;
    }
    if (state.pendingFollowUp) {
      showToast("One follow-up is already queued — wait for it to send.", "warn");
      return;
    }
    state.pendingFollowUp = { text, images };
    setStreamingUI(true, "Queued 1 follow-up — will send when this turn ends");
    showToast("Queued 1 follow-up");
    return;
  }

  if (text.startsWith("/") && images.length === 0) {
    clearComposerInput(rawText);
    await handleSlashCommand(text);
    return;
  }

  // Ensure an API key or server demo key is available before touching the draft
  const providerId = state.config.provider;
  if (!getProviderKey(providerId) && !hasServerKey(providerId)) {
    appendInfoEntry(
      `No API key configured for ${providerId}. Add your own API key (saved only in this browser) or switch to a provider with a Cloudflare demo key.`,
      true,
    );
    showToast(`No API key configured for ${providerId}`, "warn");
    openProviderModal(providerId);
    return;
  }

  // Key is ready — now clear attachments & input
  clearComposerInput(rawText);

  appendUserEntry(text, images, true);

  // Auto-name untitled session from first user message
  const activeSession = state.sessions.find((s) => s.id === state.activeSessionId);
  if (activeSession && activeSession.title === "Untitled session" && text) {
    activeSession.title = text.slice(0, 48) + (text.length > 48 ? "…" : "");
    $("activeSessionTitle").textContent = activeSession.title;
  }

  let turnData;
  try {
    const imagesPayload = images.length > 0 ? JSON.stringify(images.map((i) => i.dataUrl)) : "";
    const rawTurn = state.engine.begin_user_turn(text, imagesPayload);
    turnData = safeJsonParse(rawTurn, {});
  } catch (err) {
    appendInfoEntry(`Engine error starting turn: ${err}`, true, true);
    return;
  }

  if (turnData.checkpoint_id != null) {
    const cpId = String(turnData.checkpoint_id);
    const exists = state.checkpoints.some((c) => String(c.id) === cpId);
    if (!exists) {
      state.checkpoints.push({
        id: cpId,
        summary: text.slice(0, 72),
        timestamp: new Date().toISOString(),
      });
    }
  }

  await runAgentStepLoop(turnData.step_request || null);
}

async function runAgentStepLoop(initialStepRequest) {
  let nextStep = initialStepRequest;
  setStreamingUI(true, "Connecting to model…");

  try {
    for (let step = 0; step < MAX_AGENT_STEPS; step++) {
      if (!nextStep) {
        const rawReq = state.engine.next_step_request_json();
        nextStep = safeJsonParse(rawReq, null);
      }
      if (!nextStep) break;

      const controller = new AbortController();
      state.abortController = controller;

      const reqProvider = nextStep.provider || state.config.provider;
      const headers = { "Content-Type": "application/json" };
      const apiKey = getProviderKey(reqProvider);
      if (apiKey) headers["X-Tern-Api-Key"] = apiKey;

      setStreamingUI(true, `Streaming from ${reqProvider} (${state.config.model})…`);

      let resp;
      try {
        resp = await fetch("/api/proxy/chat", {
          method: "POST",
          headers,
          credentials: "same-origin",
          body: JSON.stringify(nextStep),
          signal: controller.signal,
        });
      } catch (err) {
        if (err && err.name === "AbortError") {
          finalizeStreamLive();
          appendInfoEntry("Generation stopped.", false, true);
          break;
        }
        throw err;
      }

      if (await handleAuthRequiredResponse(resp)) {
        finalizeStreamLive();
        appendInfoEntry("Session expired. Please sign in again.", true, true);
        break;
      }

      if (!resp.ok) {
        const errText = await resp.text().catch(() => resp.statusText);
        const parsedErr = safeJsonParse(errText, null);
        const msg = parsedErr?.error?.message || parsedErr?.error || errText || `HTTP ${resp.status}`;
        finalizeStreamLive();
        appendInfoEntry(`Proxy error (${resp.status}): ${msg}`, true, true);
        break;
      }

      // Stream SSE chunks into WASM parser
      const reader = resp.body.getReader();
      const decoder = new TextDecoder("utf-8");
      try {
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          if (value && value.byteLength > 0) {
            const chunk = decoder.decode(value, { stream: true });
            const eventsRaw = state.engine.feed_sse_chunk(chunk);
            const events = safeJsonParse(eventsRaw, []);
            processSseEvents(events);
          }
        }
        const remainder = decoder.decode();
        if (remainder) {
          const events = safeJsonParse(state.engine.feed_sse_chunk(remainder), []);
          processSseEvents(events);
        }
      } catch (err) {
        if (err && err.name === "AbortError") {
          finalizeStreamLive();
          appendInfoEntry("Generation stopped.", false, true);
          break;
        }
        throw err;
      } finally {
        state.abortController = null;
      }

      finalizeStreamLive();

      // Finish stream in WASM engine
      const finishRaw = state.engine.finish_stream();
      const finish = safeJsonParse(finishRaw, { action: "done" });
      if (finish.status) {
        state.status = finish.status;
        if (Array.isArray(finish.status.todos)) state.todos = finish.status.todos;
      } else {
        refreshEngineStatus();
      }
      renderAllControlsAndStatus();

      if (finish.action !== "tool_calls" || !Array.isArray(finish.calls) || finish.calls.length === 0) {
        break;
      }

      // Execute each tool call returned by the model
      for (const call of finish.calls) {
        const callId = call.id || call.call_id || "";
        const toolName = call.name || "";
        const argsJson =
          typeof call.arguments === "string"
            ? call.arguments
            : typeof call.arguments_json === "string"
              ? call.arguments_json
              : JSON.stringify(call.arguments || {});
        const argsObj = safeJsonParse(argsJson, {});
        const summary = call.summary || summarizeToolArgs(toolName, argsObj);
        const card = createToolCard(toolName, summary, "running");

        setStreamingUI(true, `Running tool: ${toolName}…`);

        const needsAppr = state.allowAllSession
          ? false
          : typeof call.needs_approval === "boolean"
            ? call.needs_approval || shouldPromptApproval(toolName)
            : shouldPromptApproval(toolName);

        let approved = !needsAppr;
        if (!approved) {
          setStreamingUI(true, `Waiting for approval: ${toolName}…`);
          approved = await requestUserApproval(toolName, argsObj, call.preview_diff || "");
          if (!approved) {
            const denyMsg = "Tool execution denied by user.";
            state.engine.record_tool_result(callId, toolName, denyMsg, true);
            card.setResult(denyMsg, true);
            state.transcriptLog.push({ kind: "tool", name: toolName, summary, output: denyMsg, isError: true });
            continue;
          }
        }

        let execRes = safeJsonParse(
          state.engine.execute_tool_call(callId, toolName, argsJson, true),
          {},
        );

        // If engine explicitly asks for approval even when client didn't preemptively ask
        if (
          !state.allowAllSession &&
          (execRes.needs_approval || execRes.action === "needs_approval" || execRes.status === "needs_approval")
        ) {
          setStreamingUI(true, `Waiting for approval: ${toolName}…`);
          const ok = await requestUserApproval(toolName, argsObj, execRes.diff || call.preview_diff || "");
          if (!ok) {
            const denyMsg = "Tool execution denied by user.";
            state.engine.record_tool_result(callId, toolName, denyMsg, true);
            card.setResult(denyMsg, true);
            state.transcriptLog.push({ kind: "tool", name: toolName, summary, output: denyMsg, isError: true });
            continue;
          }
          execRes = safeJsonParse(
            state.engine.execute_tool_call(callId, toolName, argsJson, true),
            {},
          );
        }

        // Handle delegated web_fetch via Cloudflare Worker /api/proxy/fetch
        const webFetchDelegation =
          execRes.delegate_web_fetch ||
          (execRes.status === "delegate_web_fetch" ||
          execRes.action === "delegate_web_fetch" ||
          execRes.kind === "delegate_web_fetch" ||
          execRes.type === "delegate_web_fetch"
            ? execRes
            : null);

        if (webFetchDelegation) {
          const targetUrl = webFetchDelegation.url || argsObj.url || "";
          const maxChars = Number(webFetchDelegation.max_chars || argsObj.max_chars || 16000);
          setStreamingUI(true, `Fetching ${targetUrl} via Worker proxy…`);
          const fetched = await executeProxyWebFetch(targetUrl, maxChars);
          const recRaw = state.engine.record_tool_result(callId, "web_fetch", fetched.text, !fetched.ok);
          const rec = safeJsonParse(recRaw, {});
          if (rec.status) state.status = rec.status;
          card.setResult(fetched.text, !fetched.ok);
          state.transcriptLog.push({
            kind: "tool",
            name: toolName,
            summary,
            output: fetched.text,
            isError: !fetched.ok,
          });
          continue;
        }

        const output = String(execRes.output ?? execRes.result ?? "");
        const isError = Boolean(execRes.is_error ?? execRes.error);
        const diff = String(execRes.diff ?? "");

        card.setResult(output, isError, diff);
        state.transcriptLog.push({
          kind: "tool",
          name: toolName,
          summary,
          output,
          diff,
          isError,
        });

        if (toolName === "todo") {
          if (Array.isArray(argsObj.todos)) {
            state.todos = argsObj.todos;
          }
          refreshEngineStatus();
        }
        if (
          MUTATING_TOOLS.has(toolName) ||
          (Array.isArray(execRes.files_changed) && execRes.files_changed.length > 0)
        ) {
          refreshWorkspaceFiles();
        }
      }

      nextStep = null;
      refreshEngineStatus();
    }
  } catch (err) {
    finalizeStreamLive();
    appendInfoEntry(`Unexpected error: ${err?.message || err}`, true, true);
  } finally {
    state.abortController = null;
    refreshWorkspaceFiles();
    refreshEngineStatus();
    persistActiveSession();
    const queued = state.pendingFollowUp;
    state.pendingFollowUp = null;
    if (queued) {
      const input = $("input");
      if (input && input.value.trim() === queued.text) {
        input.value = "";
        autoResizeInput();
      }
      state.attachments = queued.images || [];
      renderAttachmentBar();
      setStreamingUI(false, "Sending queued follow-up…");
      setTimeout(() => {
        sendUserMessage(queued.text);
      }, 60);
    } else {
      setStreamingUI(false, "Response complete");
    }
  }
}

// ---------------------------------------------------------------------------
// Slash Commands & Autocomplete
// ---------------------------------------------------------------------------
function getSlashList() {
  return state.slashCommands.length > 0 ? state.slashCommands : FALLBACK_SLASH_COMMANDS;
}

function closeSlashMenu() {
  const menu = $("slashMenu");
  if (menu) menu.classList.add("hidden");
  const input = $("input");
  if (input) {
    input.setAttribute("aria-expanded", "false");
    input.removeAttribute("aria-activedescendant");
  }
  state.slashMatches = [];
}

function updateSlashMenu() {
  const val = $("input").value;
  const menu = $("slashMenu");
  const input = $("input");
  if (!val.startsWith("/") || val.includes("\n") || val.includes(" ")) {
    closeSlashMenu();
    return;
  }

  const query = val.toLowerCase();
  const matches = getSlashList().filter((cmd) => {
    const name = (cmd.name || cmd.command || "").toLowerCase();
    return name.startsWith(query);
  });

  if (matches.length === 0) {
    closeSlashMenu();
    return;
  }

  state.slashMatches = matches;
  if (state.slashIndex >= matches.length) state.slashIndex = 0;

  menu.innerHTML = matches
    .map((cmd, idx) => {
      const name = cmd.name || cmd.command || "";
      const active = idx === state.slashIndex ? " active" : "";
      return (
        `<div class="slash-row${active}" id="slash-opt-${idx}" data-slash-idx="${idx}" role="option" aria-selected="${idx === state.slashIndex}">` +
        `<span class="slash-marker" aria-hidden="true"></span>` +
        `<span class="slash-cmd">${escapeHtml(name)}</span>` +
        `<span class="slash-desc">${escapeHtml(cmd.description || "")}</span>` +
        `</div>`
      );
    })
    .join("");
  menu.classList.remove("hidden");
  if (input) {
    input.setAttribute("aria-expanded", "true");
    input.setAttribute("aria-activedescendant", `slash-opt-${state.slashIndex}`);
  }
}

function acceptSlashSelection(executeImmediately = false) {
  const chosen = state.slashMatches[state.slashIndex];
  if (!chosen) return false;
  const name = chosen.name || chosen.command || "";
  const input = $("input");
  closeSlashMenu();

  if (executeImmediately) {
    input.value = "";
    autoResizeInput();
    handleSlashCommand(name);
  } else {
    input.value = `${name} `;
    input.focus();
    autoResizeInput();
  }
  return true;
}

async function handleSlashCommand(raw) {
  const parts = raw.trim().split(/\s+/);
  const cmd = parts[0].toLowerCase();
  const arg = parts.slice(1).join(" ").trim();

  switch (cmd) {
    case "/help":
      openHelpModal();
      return;
    case "/clear":
      await clearConversation();
      return;
    case "/compact":
      compactConversation();
      return;
    case "/model":
      if (arg) {
        state.config.model = arg;
        syncEngineConfig();
        appendInfoEntry(`Switched model to ${arg}`);
      } else {
        $("selModel").focus();
        openProviderModal(state.config.provider);
      }
      return;
    case "/provider":
      if (arg && state.providers.some((p) => p.id === arg.toLowerCase())) {
        applySelectedProvider(arg.toLowerCase());
        appendInfoEntry(`Switched provider to ${arg.toLowerCase()}`);
      } else {
        openProviderModal(state.config.provider);
      }
      return;
    case "/mode":
    case "/permission":
      if (["ask", "auto-edit", "yolo"].includes(arg)) {
        if (arg === "yolo" && state.config.permission_mode !== "yolo") {
          const ok = await confirmEnableYolo();
          if (!ok) return;
        }
        state.config.permission_mode = arg;
        if (arg === "ask") state.allowAllSession = false;
        syncEngineConfig();
        appendInfoEntry(`Permission mode set to ${arg}`);
      } else {
        await cyclePermissionMode();
      }
      return;
    case "/theme":
      if (arg === "light" || arg === "dark") {
        applyTheme(arg);
      } else {
        toggleTheme();
      }
      appendInfoEntry(`Theme set to ${getCurrentTheme()}`);
      return;
    case "/diff":
      if (arg) {
        openFileModal(arg, "diff");
      } else {
        openDiffModal("diff");
      }
      return;
    case "/rewind":
      if (arg) {
        rewindToCheckpoint(arg);
      } else {
        openDiffModal("checkpoints");
      }
      return;
    case "/undo":
      undoLastTurn();
      return;
    case "/export":
      exportTranscript(arg.toLowerCase() === "html" ? "html" : "md");
      return;
    case "/stats":
      openStatsModal();
      return;
    case "/sessions":
      openSessionsModal();
      return;
    case "/files":
      toggleFilesPane();
      return;
    case "/template":
      if (arg) {
        switchTemplate(arg);
      } else {
        const ids = state.templates.map((t) => t.id).join(", ");
        appendInfoEntry(`Available templates: ${ids}. Usage: /template <id>`);
      }
      return;
    case "/download":
      downloadWorkspaceZip();
      return;
    default:
      appendInfoEntry(`Unknown command: ${cmd}. Type /help for available commands.`, true);
  }
}

async function clearConversation() {
  if (!state.engine) return;
  const metrics = extractStatusMetrics();
  const turns = metrics.turns || state.transcriptLog.filter((e) => e.kind === "user").length;
  const cpCount = state.checkpoints.length;
  const ok = await openConfirmDialog({
    title: "Clear conversation?",
    message: `Clear ${turns} ${turns === 1 ? "turn" : "turns"} and ${cpCount} ${cpCount === 1 ? "checkpoint" : "checkpoints"} from this session? Workspace files stay intact.`,
    confirmLabel: "Clear chat",
    cancelLabel: "Cancel",
    danger: true,
  });
  if (!ok) return;
  try {
    state.engine.clear_history();
  } catch (err) {
    showToast(`Clear failed: ${err}`, "err");
    return;
  }
  state.transcriptLog = [];
  state.checkpoints = [];
  state.todos = [];
  $("messages").innerHTML = "";
  showWelcomeIfEmpty();
  refreshEngineStatus();
  persistActiveSession();
  showToast("Cleared conversation");
}

function compactConversation() {
  if (!state.engine) return;
  try {
    const res = state.engine.compact_now();
    const parsed = safeJsonParse(res, null);
    refreshEngineStatus();
    const note =
      parsed?.summary ||
      parsed?.message ||
      (parsed?.before_messages != null
        ? `Compacted context: ${parsed.before_messages} → ${parsed.after_messages} msgs (${formatNumber(parsed.before_tokens)} → ${formatNumber(parsed.after_tokens)} tokens).`
        : "Conversation context compacted.");
    appendInfoEntry(note, false, true);
    showToast("Context compacted");
  } catch (err) {
    appendInfoEntry(`Compact failed: ${err}`, true);
  }
}

function undoLastTurn() {
  if (!state.engine) return;
  try {
    state.engine.undo_last_turn();
    rebuildTranscriptFromEngineHistory();
    refreshWorkspaceFiles();
    refreshEngineStatus();
    persistActiveSession();
    showToast("Undid last turn");
  } catch (err) {
    showToast(`Undo failed: ${err}`, "warn");
  }
}

async function rewindToCheckpoint(checkpointId) {
  if (!state.engine) return;
  const idStr = String(checkpointId);
  const cp = state.checkpoints.find((c) => String(c.id) === idStr);
  const summary = cp?.summary || cp?.preview || "Turn snapshot";
  const ok = await openConfirmDialog({
    title: "Rewind to checkpoint?",
    message: `Rewind to checkpoint ${idStr} (${summary})? Conversation messages and file changes after this checkpoint will be reverted.`,
    confirmLabel: "Rewind",
    cancelLabel: "Cancel",
    danger: true,
  });
  if (!ok) return;
  try {
    state.engine.rewind_to_checkpoint(idStr);
    rebuildTranscriptFromEngineHistory();
    refreshWorkspaceFiles();
    refreshEngineStatus();
    persistActiveSession();
    closeModal("diffModal");
    showToast(`Rewound to checkpoint ${idStr}`);
  } catch (err) {
    showToast(`Rewind failed: ${err}`, "err");
  }
}

function exportTranscript(format = "md") {
  if (!state.engine) return;
  try {
    const out = state.engine.export_session(format);
    const mime = format === "html" ? "text/html;charset=utf-8" : "text/markdown;charset=utf-8";
    const ext = format === "html" ? "html" : "md";
    triggerDownload(new Blob([out], { type: mime }), `tern-session.${ext}`);
    showToast(`Exported tern-session.${ext}`);
  } catch (err) {
    showToast(`Export failed: ${err}`, "err");
  }
}

function rebuildTranscriptFromEngineHistory() {
  if (!state.engine) return;
  $("messages").innerHTML = "";
  state.transcriptLog = [];
  const raw = state.engine.history_json();
  const parsed = safeJsonParse(raw, []);
  const messages = Array.isArray(parsed) ? parsed : Array.isArray(parsed?.messages) ? parsed.messages : [];

  for (const msg of messages) {
    const role = String(msg.role || "").toLowerCase();
    const text =
      typeof msg.content === "string"
        ? msg.content
        : Array.isArray(msg.content)
          ? msg.content
              .map((p) => (typeof p === "string" ? p : p.text || ""))
              .filter(Boolean)
              .join("\n")
          : "";
    const reasoning = msg.reasoning || msg.reasoning_content || "";

    if (role === "user") {
      appendUserEntry(text, [], true);
    } else if (role === "assistant") {
      if (text || reasoning) {
        appendAssistantEntry(text, reasoning, true);
      }
    } else if (role === "tool") {
      const card = createToolCard(msg.name || "tool", msg.tool_call_id || "", Boolean(msg.is_error) ? "error" : "done");
      card.setResult(text, Boolean(msg.is_error));
      state.transcriptLog.push({
        kind: "tool",
        name: msg.name || "tool",
        summary: msg.tool_call_id || "",
        output: text,
        isError: Boolean(msg.is_error),
      });
    }
  }
  showWelcomeIfEmpty();
}

function renderTranscriptFromLog(logEntries) {
  $("messages").innerHTML = "";
  state.transcriptLog = [];
  for (const item of logEntries || []) {
    if (item.kind === "user") {
      appendUserEntry(item.text || "", item.images || [], true);
    } else if (item.kind === "assistant") {
      appendAssistantEntry(item.text || "", item.reasoning || "", true);
    } else if (item.kind === "tool") {
      const card = createToolCard(item.name || "tool", item.summary || "", item.isError ? "error" : "done");
      card.setResult(item.output || "", Boolean(item.isError), item.diff || "");
      state.transcriptLog.push(item);
    } else if (item.kind === "info" || item.kind === "error") {
      appendInfoEntry(item.text || "", item.kind === "error", true);
    }
  }
  showWelcomeIfEmpty();
}

// ---------------------------------------------------------------------------
// Multi-Session Persistence (localStorage["tern-wasm-sessions"])
// ---------------------------------------------------------------------------
function loadSessionsStore() {
  try {
    const arr = safeJsonParse(localStorage.getItem(STORAGE_KEYS.sessions), []);
    return Array.isArray(arr) ? arr : [];
  } catch {
    return [];
  }
}

function saveSessionsStore() {
  saveStoredJson(STORAGE_KEYS.sessions, state.sessions);
  if (state.activeSessionId) {
    try {
      localStorage.setItem(STORAGE_KEYS.activeSessionId, state.activeSessionId);
    } catch (err) {
      console.warn("localStorage save failed:", STORAGE_KEYS.activeSessionId, err);
      showStorageWarning();
    }
  }
}

function createNewSessionRecord(title = "Untitled session") {
  const id = `sess_${Date.now()}_${Math.random().toString(36).slice(2, 7)}`;
  const rec = {
    id,
    title,
    updatedAt: Date.now(),
    provider: state.config.provider,
    model: state.config.model,
    templateId: state.currentTemplateId,
    messageCount: 0,
    stateJson: state.engine ? state.engine.save_state_json() : "",
    checkpoints: [],
    transcriptLog: [],
  };
  state.sessions.unshift(rec);
  state.activeSessionId = id;
  $("activeSessionTitle").textContent = rec.title;
  saveSessionsStore();
  return rec;
}

function persistActiveSession() {
  if (!state.engine) return;
  let rec = state.sessions.find((s) => s.id === state.activeSessionId);
  if (!rec) {
    rec = createNewSessionRecord();
  }
  try {
    rec.stateJson = state.engine.save_state_json();
  } catch (err) {
    console.warn("save_state_json failed:", err);
  }
  rec.updatedAt = Date.now();
  rec.provider = state.config.provider;
  rec.model = state.config.model;
  rec.templateId = state.currentTemplateId;
  rec.messageCount = state.transcriptLog.filter((e) => e.kind === "user" || e.kind === "assistant").length;
  rec.checkpoints = state.checkpoints.slice(-40);
  rec.transcriptLog = state.transcriptLog.slice(-120);
  $("activeSessionTitle").textContent = rec.title;
  saveSessionsStore();
}

async function switchSession(sessionId, skipGuard = false) {
  if (!state.engine) return;
  const target = state.sessions.find((s) => s.id === sessionId);
  if (!target) return;
  if (target.id === state.activeSessionId) {
    closeModal("sessionsModal");
    return;
  }
  if (!skipGuard && !(await guardActiveTurn("switch sessions"))) return;

  persistActiveSession();
  state.activeSessionId = target.id;
  try {
    if (target.stateJson) {
      state.engine.load_state_json(target.stateJson);
    }
  } catch (err) {
    showToast(`Failed to restore session state: ${err}`, "err");
  }

  state.currentTemplateId = target.templateId || state.currentTemplateId;
  state.allowAllSession = false;
  state.pendingFollowUp = null;
  state.checkpoints = Array.isArray(target.checkpoints) ? [...target.checkpoints] : [];

  if (Array.isArray(target.transcriptLog) && target.transcriptLog.length > 0) {
    renderTranscriptFromLog(target.transcriptLog);
  } else {
    rebuildTranscriptFromEngineHistory();
  }

  $("activeSessionTitle").textContent = target.title;
  refreshWorkspaceFiles();
  renderTemplateControls();
  syncEngineConfig();
  saveSessionsStore();
  closeModal("sessionsModal");
  showToast(`Switched to "${target.title}"`);
}

async function startFreshSession(skipGuard = false) {
  if (!state.engine) return;
  if (!skipGuard && !(await guardActiveTurn("start a new session"))) return;
  persistActiveSession();
  state.engine.clear_history();
  state.transcriptLog = [];
  state.checkpoints = [];
  state.todos = [];
  state.allowAllSession = false;
  state.pendingFollowUp = null;
  $("messages").innerHTML = "";
  showWelcomeIfEmpty();
  createNewSessionRecord("Untitled session");
  refreshEngineStatus();
  closeModal("sessionsModal");
  showToast("Started new session");
}

function openSessionsModal() {
  persistActiveSession();
  renderSessionsModalList();
  openModal("sessionsModal");
}

function renderSessionsModalList() {
  const listEl = $("sessionsList");
  if (state.sessions.length === 0) {
    listEl.innerHTML = `<div class="sb-empty">No saved sessions yet.</div>`;
    return;
  }

  listEl.innerHTML = state.sessions
    .map((s) => {
      const isActive = s.id === state.activeSessionId;
      const dateStr = new Date(s.updatedAt || Date.now()).toLocaleString();
      return (
        `<div class="session-row${isActive ? " active" : ""}">` +
        `<div class="session-info">` +
        `<div class="session-title">${escapeHtml(s.title)}${isActive ? ' <span class="mini-tag local">active</span>' : ""}</div>` +
        `<div class="session-meta">${escapeHtml(s.provider || "")} · ${escapeHtml(s.model || "")} · ${s.messageCount || 0} msgs · ${escapeHtml(dateStr)}</div>` +
        `</div>` +
        `<div class="session-actions">` +
        (!isActive ? `<button class="cli-btn small ok" type="button" data-sess-switch="${escapeHtml(s.id)}">Open</button>` : "") +
        `<button class="cli-btn small" type="button" data-sess-rename="${escapeHtml(s.id)}">Rename</button>` +
        `<button class="cli-btn small no" type="button" data-sess-delete="${escapeHtml(s.id)}">Delete</button>` +
        `</div></div>`
      );
    })
    .join("");
}

// ---------------------------------------------------------------------------
// Provider & BYOK API Key Modal
// ---------------------------------------------------------------------------
function saveProviderDraft(providerId) {
  if (!providerId) return;
  const keyInput = $("providerKeyInput");
  const urlInput = $("providerBaseUrlInput");
  if (!keyInput || !urlInput) return;
  state.providerDrafts[providerId] = {
    key: keyInput.value.trim(),
    baseUrl: urlInput.value.trim(),
  };
}

function getProviderDraft(providerId) {
  if (state.providerDrafts[providerId]) return state.providerDrafts[providerId];
  return {
    key: getProviderKey(providerId),
    baseUrl: state.customBaseUrls[providerId] || "",
  };
}

function openProviderModal(providerId = state.config.provider) {
  const modal = $("providerModal");
  if (modal && !modal.classList.contains("hidden")) {
    saveProviderDraft(state.selectedModalProvider);
  }
  state.selectedModalProvider = providerId || state.config.provider;
  renderProviderModal();
  openModal("providerModal");
}

function formatProviderType(dialect) {
  return dialect === "anthropic" ? "Anthropic API" : "OpenAI-compatible";
}

function renderProviderModal() {
  const selectedId = state.selectedModalProvider;
  const list = state.providers.length > 0 ? state.providers : FALLBACK_PROVIDERS;
  const primaryIds = new Set();
  const primaryProviders = [];

  for (const p of list) {
    if (primaryProviders.length >= 4) break;
    if (getProviderKey(p.id) || hasServerKey(p.id)) {
      primaryProviders.push(p);
      primaryIds.add(p.id);
    }
  }
  for (const id of ["deepseek", "openai", "claude", "openrouter"]) {
    if (primaryProviders.length >= 4) break;
    if (primaryIds.has(id)) continue;
    const p = list.find((item) => item.id === id);
    if (p) {
      primaryProviders.push(p);
      primaryIds.add(id);
    }
  }
  for (const p of list) {
    if (primaryProviders.length >= 4) break;
    if (!primaryIds.has(p.id)) {
      primaryProviders.push(p);
      primaryIds.add(p.id);
    }
  }
  const otherProviders = list.filter((p) => !primaryIds.has(p.id));

  const renderCard = (p) => {
    const hasLocal = Boolean(getProviderKey(p.id));
    const hasDemo = hasServerKey(p.id);
    const isSel = p.id === selectedId;
    return (
      `<button class="provider-card${isSel ? " selected" : ""}" type="button" data-pick-provider="${escapeHtml(p.id)}">` +
      `<div class="provider-card-name">${escapeHtml(p.name || p.id)}</div>` +
      `<div class="provider-card-sub">${escapeHtml(p.id)} · ${escapeHtml(formatProviderType(p.dialect))}</div>` +
      `<div class="provider-badges">` +
      (hasLocal ? `<span class="mini-tag local">Saved</span>` : "") +
      (hasDemo ? `<span class="mini-tag demo">Demo ready</span>` : "") +
      `</div></button>`
    );
  };

  $("providerGrid").innerHTML = primaryProviders.map(renderCard).join("");
  $("providerMoreGrid").innerHTML = otherProviders.map(renderCard).join("");

  const moreWrap = $("providerMoreWrap");
  $("providerMoreSummary").textContent = `Other providers (${otherProviders.length})`;
  moreWrap.hidden = otherProviders.length === 0;
  if (otherProviders.some((p) => p.id === selectedId)) {
    moreWrap.open = true;
  }

  const meta = getProviderMeta(selectedId);
  const localKey = getProviderKey(selectedId);
  const demoKey = hasServerKey(selectedId);

  $("cfgProviderName").textContent = meta.name || selectedId;
  $("cfgProviderMeta").textContent = `${meta.id} · ${formatProviderType(meta.dialect)}`;

  const statusEl = $("cfgProviderStatus");
  if (localKey) {
    statusEl.textContent = "API key saved";
    statusEl.className = "key-badge local";
  } else if (demoKey) {
    statusEl.textContent = "Demo key ready";
    statusEl.className = "key-badge demo";
  } else {
    statusEl.textContent = "API key needed";
    statusEl.className = "key-badge required";
  }

  const draft = getProviderDraft(selectedId);
  $("cfgAdvancedWrap").open = selectedId === "custom" || Boolean(draft.baseUrl);
  $("providerKeyInput").value = draft.key || "";
  $("providerKeyInput").type = "password";
  $("btnToggleKeyVis").textContent = "Show";
  $("providerBaseUrlInput").value = draft.baseUrl || "";
  $("providerTestStatus").textContent = "";
}

function applySelectedProvider(providerId) {
  const meta = getProviderMeta(providerId);
  state.config.provider = providerId;
  const models = getActiveModelList(providerId);
  state.config.model = meta.default_model || meta.defaultModel || models[0] || state.config.model;
  state.config.base_url = state.customBaseUrls[providerId] || "";
  syncEngineConfig();
}

// ---------------------------------------------------------------------------
// Diff & Checkpoints Modal, Stats SVG Modal, Help Modal
// ---------------------------------------------------------------------------
function openDiffModal(tab = "diff") {
  setDiffModalTab(tab);
  openModal("diffModal");
}

function setDiffModalTab(tab) {
  const tabDiff = $("tabModalDiff");
  const tabCp = $("tabModalCheckpoints");
  tabDiff.classList.toggle("active", tab === "diff");
  tabCp.classList.toggle("active", tab === "checkpoints");
  tabDiff.setAttribute("aria-selected", String(tab === "diff"));
  tabCp.setAttribute("aria-selected", String(tab === "checkpoints"));
  tabDiff.setAttribute("tabindex", tab === "diff" ? "0" : "-1");
  tabCp.setAttribute("tabindex", tab === "checkpoints" ? "0" : "-1");

  const diffEl = $("modalDiffContent");
  const cpEl = $("modalCheckpointsList");
  diffEl.classList.toggle("hidden", tab !== "diff");
  cpEl.classList.toggle("hidden", tab !== "checkpoints");
  diffEl.setAttribute("aria-hidden", String(tab !== "diff"));
  cpEl.setAttribute("aria-hidden", String(tab !== "checkpoints"));

  if (tab === "diff" && state.engine) {
    let fullDiff = "";
    try {
      fullDiff = state.engine.workspace_diff("");
    } catch (err) {
      fullDiff = `Diff error: ${err}`;
    }
    diffEl.innerHTML = renderDiffHtml(fullDiff);
    diffEl.dataset.rawDiff = fullDiff;
  } else if (tab === "checkpoints") {
    refreshEngineStatus();
    renderCheckpointsList();
  }
}

function renderCheckpointsList() {
  const el = $("modalCheckpointsList");
  if (!state.checkpoints.length) {
    el.innerHTML = `<div class="diff-empty">No turn checkpoints recorded yet. Send a message to create a rewindable checkpoint.</div>`;
    return;
  }
  el.innerHTML = [...state.checkpoints]
    .reverse()
    .map((cp) => {
      const ts = cp.timestamp ? new Date(cp.timestamp).toLocaleTimeString() : "";
      const summary = cp.summary || cp.preview || "Turn snapshot";
      return (
        `<div class="checkpoint-row">` +
        `<div class="cp-info">` +
        `<div class="cp-title">Checkpoint ${escapeHtml(String(cp.id))}</div>` +
        `<div class="cp-meta">${escapeHtml(summary)}${ts ? ` · ${escapeHtml(ts)}` : ""}</div>` +
        `</div>` +
        `<button class="cli-btn small warn" type="button" data-rewind-id="${escapeHtml(String(cp.id))}">Rewind</button>` +
        `</div>`
      );
    })
    .join("");
}

function buildSvgRing(pct, colorVar) {
  const clamped = Math.max(0, Math.min(100, Number(pct) || 0));
  const size = 74;
  const r = size / 2 - 6;
  const c = 2 * Math.PI * r;
  const dash = (clamped / 100) * c;
  const cx = size / 2;
  return (
    `<div class="ring-wrap">` +
    `<svg width="${size}" height="${size}" viewBox="0 0 ${size} ${size}" aria-hidden="true">` +
    `<circle cx="${cx}" cy="${cx}" r="${r}" fill="none" stroke="var(--border)" stroke-width="6"/>` +
    `<circle cx="${cx}" cy="${cx}" r="${r}" fill="none" stroke="var(${colorVar})" stroke-width="6" stroke-linecap="round" ` +
    `stroke-dasharray="${dash.toFixed(2)} ${(c - dash).toFixed(2)}" transform="rotate(-90 ${cx} ${cx})"/>` +
    `</svg><div class="ring-label">${Math.round(clamped)}%</div></div>`
  );
}

function openStatsModal() {
  refreshEngineStatus();
  const m = extractStatusMetrics();

  $("statsRings").innerHTML =
    `<div class="ring-card">${buildSvgRing(m.contextPct, m.contextPct >= 80 ? "--amber" : "--sage")}` +
    `<div><div class="ring-title">Context window</div><div class="ring-sub">${formatNumber(m.contextUsed)} / ${formatNumber(m.contextLimit)} tokens</div></div></div>` +
    `<div class="ring-card">${buildSvgRing(m.cacheHitPct, "--accent")}` +
    `<div><div class="ring-title">Prompt cache hit</div><div class="ring-sub">${formatNumber(m.cachedTokens)} cached tokens</div></div></div>`;

  $("statsKpis").innerHTML =
    `<div class="kpi-card"><div class="kpi-label">Total tokens</div><div class="kpi-value">${formatNumber(m.totalTokens)}</div></div>` +
    `<div class="kpi-card"><div class="kpi-label">Est. cost</div><div class="kpi-value accent">${formatUsd(m.costUsd)}</div></div>` +
    `<div class="kpi-card"><div class="kpi-label">Turns</div><div class="kpi-value sage">${m.turns}</div></div>` +
    `<div class="kpi-card"><div class="kpi-label">Tool calls</div><div class="kpi-value blue">${m.toolCalls}</div></div>`;

  const maxTok = Math.max(1, m.promptTokens, m.cachedTokens, m.completionTokens, m.reasoningTokens);
  const bars = [
    { label: "Prompt input", val: m.promptTokens, cls: "blue" },
    { label: "Prompt cache hits", val: m.cachedTokens, cls: "reasoning" },
    { label: "Completion output", val: m.completionTokens, cls: "sage" },
    { label: "Reasoning tokens", val: m.reasoningTokens, cls: "amber" },
  ];

  $("statsBreakdown").innerHTML =
    `<div class="sb-head">Token breakdown</div>` +
    bars
      .map((b) => {
        const w = b.val > 0 ? Math.max(2, (b.val / maxTok) * 100) : 0;
        return (
          `<div class="hbar-row">` +
          `<div class="hbar-head"><span>${b.label}</span><span>${formatNumber(b.val)}</span></div>` +
          `<div class="hbar-track"><div class="hbar-fill ${b.cls}" style="width:${w.toFixed(1)}%"></div></div>` +
          `</div>`
        );
      })
      .join("");

  openModal("statsModal");
}

function openHelpModal() {
  const list = getSlashList();
  $("helpCmdList").innerHTML = list
    .map(
      (c) =>
        `<div class="help-cmd-row"><span class="help-cmd-name">${escapeHtml(c.name || c.command)}</span><span class="help-cmd-desc">${escapeHtml(c.description || "")}</span></div>`,
    )
    .join("");
  openModal("helpModal");
}

// ---------------------------------------------------------------------------
// Confirm / Prompt Dialog & Modal Helpers
// ---------------------------------------------------------------------------
const modalReturnFocus = new Map();
const modalStack = [];

function getFocusable(root) {
  if (!root) return [];
  return Array.from(
    root.querySelectorAll(
      'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
    ),
  ).filter((el) => !el.hidden && !el.closest(".hidden") && el.getClientRects().length > 0);
}

function updateInertState() {
  const app = $("app");
  const authOverlay = $("authOverlay");
  const authOpen = Boolean(authOverlay && !authOverlay.hidden);
  const topModal = modalStack[modalStack.length - 1] || null;
  if (app) app.inert = Boolean(topModal) || authOpen;
  document.querySelectorAll(".modal-backdrop").forEach((el) => {
    const isOpen = !el.classList.contains("hidden");
    el.inert = isOpen && (authOpen || el.id !== topModal);
  });
}

function openModal(id) {
  const el = $(id);
  if (!el) return;
  modalReturnFocus.set(id, document.activeElement);
  el.classList.remove("hidden");
  const idx = modalStack.indexOf(id);
  if (idx >= 0) modalStack.splice(idx, 1);
  modalStack.push(id);
  updateInertState();
  const focusables = getFocusable(el);
  const target = focusables[0] || el;
  if (target && typeof target.focus === "function") {
    try { target.focus(); } catch (_) {}
  }
}

function closeModal(id) {
  const el = $(id);
  if (!el || el.classList.contains("hidden")) return;
  el.classList.add("hidden");
  const idx = modalStack.indexOf(id);
  if (idx >= 0) modalStack.splice(idx, 1);
  updateInertState();
  const ret = modalReturnFocus.get(id);
  modalReturnFocus.delete(id);
  if (ret && document.contains(ret) && !ret.closest("[inert]")) {
    try { ret.focus(); } catch (_) {}
  } else if (modalStack.length > 0) {
    const topEl = $(modalStack[modalStack.length - 1]);
    const focusables = getFocusable(topEl);
    if (focusables[0]) {
      try { focusables[0].focus(); } catch (_) {}
    }
  }
}

function openConfirmDialog(options = {}) {
  const {
    title = "Confirm",
    message = "",
    confirmLabel = "Confirm",
    cancelLabel = "Cancel",
    danger = false,
    secondaryLabel = null,
    onSecondary = null,
    secondaryResolves = false,
    inputLabel = null,
    inputValue = "",
    inputPlaceholder = "",
  } = options;
  return new Promise((resolve) => {
    if (state.confirmResolver) {
      const prev = state.confirmResolver;
      state.confirmResolver = null;
      prev(null);
    }
    state.confirmResolver = resolve;
    state.confirmInputMode = inputLabel != null;
    $("confirmDialogTitle").textContent = title;
    $("confirmDialogMessage").textContent = message || "";
    const wrap = $("confirmInputWrap");
    const input = $("confirmDialogInput");
    if (state.confirmInputMode) {
      wrap.classList.remove("hidden");
      $("confirmDialogInputLabel").textContent = inputLabel;
      input.value = inputValue || "";
      input.placeholder = inputPlaceholder || "";
    } else {
      wrap.classList.add("hidden");
      input.value = "";
    }
    const ok = $("confirmDialogOk");
    ok.textContent = confirmLabel;
    ok.className = `cli-btn ${danger ? "no" : "ok"}`;
    $("confirmDialogCancel").textContent = cancelLabel;
    const sec = $("confirmDialogSecondary");
    if (secondaryLabel) {
      sec.textContent = secondaryLabel;
      sec.classList.remove("hidden");
      sec.onclick = async () => {
        try {
          if (onSecondary) await onSecondary();
        } catch (err) {
          console.warn("Secondary confirm action failed:", err);
        }
        if (secondaryResolves) settleConfirmDialog("secondary");
      };
    } else {
      sec.classList.add("hidden");
      sec.onclick = null;
    }
    openModal("confirmDialog");
    setTimeout(() => {
      try {
        if (state.confirmInputMode) {
          input.focus();
          input.select();
        } else {
          ok.focus();
        }
      } catch (_) {}
    }, 20);
  });
}

function openPromptDialog(options = {}) {
  return openConfirmDialog({
    title: options.title || "Enter value",
    message: options.message || "",
    confirmLabel: options.confirmLabel || "Save",
    cancelLabel: options.cancelLabel || "Cancel",
    inputLabel: options.inputLabel || "Value",
    inputValue: options.inputValue || "",
    inputPlaceholder: options.inputPlaceholder || "",
  }).then((value) => (typeof value === "string" && value.trim() ? value.trim() : null));
}

function settleConfirmDialog(value) {
  const resolve = state.confirmResolver;
  state.confirmResolver = null;
  const dialog = $("confirmDialog");
  if (dialog && !dialog.classList.contains("hidden")) {
    closeModal("confirmDialog");
  }
  if (resolve) resolve(value);
}

function closeAnyOpenModal() {
  const authOverlay = $("authOverlay");
  if (authOverlay && !authOverlay.hidden) return false;
  const top = modalStack[modalStack.length - 1];
  if (!top) return false;
  if (top === "confirmDialog") {
    settleConfirmDialog(null);
    return true;
  }
  if (top === "fileModal") {
    attemptCloseFileModal();
    return true;
  }
  closeModal(top);
  return true;
}

function isMobileViewport() {
  return window.matchMedia("(max-width: 900px)").matches;
}

function syncDrawerAria() {
  const app = $("app");
  if (!app) return;
  const mobile = isMobileViewport();
  const filesOpen = mobile ? app.classList.contains("drawer-files") : !app.classList.contains("files-hidden");
  const sidebarOpen = mobile ? app.classList.contains("drawer-sidebar") : !app.classList.contains("sidebar-hidden");
  const paneFiles = $("paneFiles");
  const paneSidebar = $("paneSidebar");
  if (paneFiles) paneFiles.inert = mobile && !filesOpen;
  if (paneSidebar) paneSidebar.inert = mobile && !sidebarOpen;
  for (const id of ["btnToggleFiles", "mobFilesBtn"]) {
    const el = $(id);
    if (el) el.setAttribute("aria-expanded", String(filesOpen));
  }
  for (const id of ["btnToggleSidebar", "mobSidebarBtn"]) {
    const el = $(id);
    if (el) el.setAttribute("aria-expanded", String(sidebarOpen));
  }
}

function closeMobileDrawers() {
  const app = $("app");
  app.classList.remove("drawer-files", "drawer-sidebar");
  syncDrawerAria();
}

function toggleFilesPane() {
  const app = $("app");
  if (isMobileViewport()) {
    const opening = !app.classList.contains("drawer-files");
    closeMobileDrawers();
    if (opening) app.classList.add("drawer-files");
  } else {
    app.classList.toggle("files-hidden");
  }
  syncDrawerAria();
}

function toggleSidebarPane() {
  const app = $("app");
  if (isMobileViewport()) {
    const opening = !app.classList.contains("drawer-sidebar");
    closeMobileDrawers();
    if (opening) app.classList.add("drawer-sidebar");
  } else {
    app.classList.toggle("sidebar-hidden");
  }
  syncDrawerAria();
}

function confirmEnableYolo() {
  return openConfirmDialog({
    title: "Enable YOLO mode?",
    message: "With yolo enabled, file edits and destructive tools will run without approval prompts. Continue only if you trust the workspace and model.",
    confirmLabel: "Enable YOLO",
    cancelLabel: "Cancel",
    danger: true,
  });
}

async function cyclePermissionMode() {
  const order = ["ask", "auto-edit", "yolo"];
  const idx = order.indexOf(state.config.permission_mode);
  const next = order[(idx + 1) % order.length];
  if (next === "yolo" && state.config.permission_mode !== "yolo") {
    const ok = await confirmEnableYolo();
    if (!ok) return;
  }
  state.config.permission_mode = next;
  if (next === "ask") state.allowAllSession = false;
  syncEngineConfig();
  showToast(`Permission mode: ${state.config.permission_mode}`, state.config.permission_mode === "yolo" ? "warn" : "ok");
}

// ---------------------------------------------------------------------------
// Image Attachments & Composer Auto-Resize
// ---------------------------------------------------------------------------
function renderAttachmentBar() {
  const bar = $("attachBar");
  if (state.attachments.length === 0) {
    bar.classList.add("hidden");
    bar.innerHTML = "";
    return;
  }
  bar.classList.remove("hidden");
  bar.innerHTML = state.attachments
    .map(
      (att, idx) =>
        `<span class="attach-chip"><img src="${escapeHtml(att.dataUrl)}" alt="">` +
        `<span>${escapeHtml(att.name)}</span>` +
        `<button type="button" data-rm-attach="${idx}" aria-label="Remove attachment">${iconSvg("x")}</button></span>`,
    )
    .join("");
}

function addImageFiles(files) {
  for (const file of Array.from(files || [])) {
    if (!file.type.startsWith("image/")) continue;
    const reader = new FileReader();
    reader.onload = () => {
      if (typeof reader.result === "string") {
        state.attachments.push({
          name: file.name || `image-${state.attachments.length + 1}.png`,
          dataUrl: reader.result,
          mimeType: file.type,
        });
        renderAttachmentBar();
      }
    };
    reader.readAsDataURL(file);
  }
}

function autoResizeInput() {
  if (state.resizeRaf != null) return;
  state.resizeRaf = requestAnimationFrame(() => {
    state.resizeRaf = null;
    const ta = $("input");
    if (!ta) return;
    ta.style.height = "auto";
    ta.style.height = `${Math.min(ta.scrollHeight, window.innerHeight * 0.28)}px`;
  });
}

// ---------------------------------------------------------------------------
// Event Listeners Wiring
// ---------------------------------------------------------------------------
function wireEvents() {
  window.addEventListener("beforeunload", (e) => {
    if (state.fileEditorDirty || state.isStreaming || Boolean(state.pendingApproval)) {
      e.preventDefault();
      e.returnValue = "";
    }
  });

  // Layout toggles & mobile drawers
  $("btnToggleFiles").addEventListener("click", toggleFilesPane);
  $("btnCloseFiles").addEventListener("click", toggleFilesPane);
  $("mobFilesBtn").addEventListener("click", toggleFilesPane);
  $("btnToggleSidebar").addEventListener("click", toggleSidebarPane);
  $("btnCloseSidebar").addEventListener("click", toggleSidebarPane);
  $("mobSidebarBtn").addEventListener("click", toggleSidebarPane);
  $("drawerBackdrop").addEventListener("click", closeMobileDrawers);

  // Theme toggles
  $("btnToggleTheme").addEventListener("click", toggleTheme);
  $("btnTopTheme").addEventListener("click", toggleTheme);
  $("mobThemeBtn").addEventListener("click", toggleTheme);

  // Mobile provider shortcut & storage recovery
  $("mobProviderBtn").addEventListener("click", () => openProviderModal(state.config.provider));
  $("btnStorageDownload").addEventListener("click", downloadWorkspaceZip);
  $("composerReadinessBtn").addEventListener("click", () => openProviderModal(state.config.provider));

  // Local auth overlay & sign-out
  $("authForm").addEventListener("submit", handleAuthLogin);
  $("authToggleVisibility").addEventListener("click", toggleAuthPasswordVisibility);
  $("authRetryBtn").addEventListener("click", async () => {
    const ok = await checkAuthStatus();
    if (!ok) return;
    if (!state.authEnabled || state.authenticated) {
      closeAuthOverlay();
      await initializeApp();
    }
  });
  $("signOutBtn").addEventListener("click", async () => {
    const choice = await openConfirmDialog({
      title: "Sign out?",
      message:
        "Sign out of this browser. Choose whether to also clear local API keys, saved sessions, and workspace data from this browser (recommended on shared machines).",
      confirmLabel: "Sign out & clear browser data",
      cancelLabel: "Cancel",
      danger: true,
      secondaryLabel: "Sign out (keep data)",
      secondaryResolves: true,
    });
    if (choice === true) {
      await handleSignOut({ clearBrowserData: true });
    } else if (choice === "secondary") {
      await handleSignOut({ clearBrowserData: false });
    }
  });

  // Workspace Explorer toolbar & tree
  $("btnNewFile").addEventListener("click", () => {
    $("newFilePath").value = "";
    $("newFileContent").value = "";
    openModal("newFileModal");
    setTimeout(() => $("newFilePath").focus(), 40);
  });
  $("btnUploadFiles").addEventListener("click", () => $("fileUploadInput").click());
  $("btnUploadDir").addEventListener("click", () => $("dirUploadInput").click());
  $("fileUploadInput").addEventListener("change", (e) => {
    importBrowserFiles(e.target.files);
    e.target.value = "";
  });
  $("dirUploadInput").addEventListener("change", (e) => {
    importBrowserFiles(e.target.files);
    e.target.value = "";
  });
  $("btnDownloadZip").addEventListener("click", downloadWorkspaceZip);
  $("btnWsDiff").addEventListener("click", () => openDiffModal("diff"));
  $("wsTemplateSelect").addEventListener("change", (e) => switchTemplate(e.target.value));

  // Drag & drop upload zone
  const dropZone = $("wsDropZone");
  let dragDepth = 0;
  dropZone.addEventListener("dragenter", (e) => {
    e.preventDefault();
    dragDepth++;
    dropZone.classList.add("drag-over");
  });
  dropZone.addEventListener("dragover", (e) => {
    e.preventDefault();
  });
  dropZone.addEventListener("dragleave", (e) => {
    e.preventDefault();
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) dropZone.classList.remove("drag-over");
  });
  dropZone.addEventListener("drop", async (e) => {
    e.preventDefault();
    dragDepth = 0;
    dropZone.classList.remove("drag-over");
    const dropped = await collectDroppedEntries(e.dataTransfer);
    await importBrowserFiles(dropped);
  });

  // File tree click delegation
  $("fileTree").addEventListener("click", (e) => {
    const dirBtn = e.target.closest("[data-dir]");
    if (dirBtn) {
      const dir = dirBtn.dataset.dir;
      if (state.collapsedDirs.has(dir)) state.collapsedDirs.delete(dir);
      else state.collapsedDirs.add(dir);
      renderWorkspaceTree();
      return;
    }
    const fileBtn = e.target.closest("[data-file]");
    if (fileBtn) {
      openFileModal(fileBtn.dataset.file, "edit");
    }
  });

  // Hero template pills & quick prompts
  $("wTemplatePills").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-template]");
    if (btn) switchTemplate(btn.dataset.template);
  });
  $("wQuickPrompts").addEventListener("click", (e) => {
    const chip = e.target.closest("[data-prompt]");
    if (!chip) return;
    $("input").value = chip.dataset.prompt;
    autoResizeInput();
    $("input").focus();
  });
  $("btnWelcomeStart").addEventListener("click", async () => {
    const prompt = $("btnWelcomeStart").dataset.prompt || "";
    const inputEl = $("input");
    const current = inputEl.value.trim();
    if (current && current !== prompt) {
      const ok = await openConfirmDialog({
        title: "Replace draft?",
        message: "Your current message will be replaced with the starter prompt.",
        confirmLabel: "Replace",
      });
      if (!ok) return;
    }
    inputEl.value = prompt;
    autoResizeInput();
    inputEl.focus();
    const providerId = state.config.provider;
    if (getProviderKey(providerId) || hasServerKey(providerId)) {
      await sendUserMessage(prompt);
    } else {
      showToast("Add a key to run this prompt", "warn");
    }
  });

  // Copy code button delegation inside transcript
  $("messages").addEventListener("click", async (e) => {
    const copyBtn = e.target.closest("[data-copy-code]");
    if (!copyBtn) return;
    const code = decodeURIComponent(copyBtn.dataset.copyCode || "");
    try {
      await navigator.clipboard.writeText(code);
      copyBtn.textContent = "Copied";
      copyBtn.classList.add("copied");
      setTimeout(() => {
        copyBtn.textContent = "Copy";
        copyBtn.classList.remove("copied");
      }, 1400);
    } catch {
      showToast("Clipboard permission denied", "warn");
    }
  });

  // Transcript scroll & jump to latest
  const transcript = $("transcript");
  transcript.addEventListener("scroll", () => {
    if (state.scrollRaf != null) return;
    state.scrollRaf = requestAnimationFrame(() => {
      state.scrollRaf = null;
      const dist = transcript.scrollHeight - transcript.scrollTop - transcript.clientHeight;
      state.autoScroll = dist < 48;
      const show = !state.autoScroll && $("messages").children.length > 0;
      if (state.jumpVisible !== show) {
        state.jumpVisible = show;
        $("jumpBtn").classList.toggle("show", show);
      }
    });
  });
  $("jumpBtn").addEventListener("click", () => {
    state.autoScroll = true;
    scrollToBottom(true);
    state.jumpVisible = false;
    $("jumpBtn").classList.remove("show");
  });

  // Approval banner buttons
  $("btnApprAllow").addEventListener("click", () => resolvePendingApproval("allow"));
  $("btnApprAllowAll").addEventListener("click", async () => {
    const ok = await openConfirmDialog({
      title: "Allow all for this session?",
      message:
        "Allow all tool calls for the rest of this session without asking? You can reset to Ask at any time.",
      confirmLabel: "Allow all",
      cancelLabel: "Cancel",
      danger: true,
    });
    if (ok) {
      resolvePendingApproval("yolo");
    } else if (state.pendingApproval) {
      const allowBtn = $("btnApprAllow");
      if (allowBtn) {
        try { allowBtn.focus(); } catch (_) {}
      }
    }
  });
  $("btnApprDeny").addEventListener("click", () => resolvePendingApproval("deny"));
  $("btnResetAllowAll").addEventListener("click", resetAllowAllToAsk);

  // Composer input, paste images, slash navigation, Send / Stop
  const input = $("input");
  $("composerBox").addEventListener("click", (e) => {
    if (e.target === $("composerBox")) input.focus();
  });
  input.addEventListener("input", () => {
    autoResizeInput();
    updateSlashMenu();
  });
  input.addEventListener("keydown", (e) => {
    const slashOpen = !$("slashMenu").classList.contains("hidden") && state.slashMatches.length > 0;
    if (slashOpen) {
      if (e.key === "ArrowDown") {
        e.preventDefault();
        state.slashIndex = (state.slashIndex + 1) % state.slashMatches.length;
        updateSlashMenu();
        return;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        state.slashIndex = (state.slashIndex - 1 + state.slashMatches.length) % state.slashMatches.length;
        updateSlashMenu();
        return;
      }
      if (e.key === "Tab") {
        e.preventDefault();
        acceptSlashSelection(false);
        return;
      }
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        acceptSlashSelection(true);
        return;
      }
      if (e.key === "Escape") {
        e.preventDefault();
        closeSlashMenu();
        return;
      }
    }

    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      const val = input.value;
      sendUserMessage(val);
    }
  });
  input.addEventListener("paste", (e) => {
    const files = e.clipboardData?.files;
    if (files && files.length > 0) {
      const imgs = Array.from(files).filter((f) => f.type.startsWith("image/"));
      if (imgs.length > 0) {
        e.preventDefault();
        addImageFiles(imgs);
      }
    }
  });

  $("slashMenu").addEventListener("click", (e) => {
    const row = e.target.closest("[data-slash-idx]");
    if (!row) return;
    state.slashIndex = Number(row.dataset.slashIdx);
    acceptSlashSelection(true);
  });

  $("btnAttachImage").addEventListener("click", () => $("imageInput").click());
  $("imageInput").addEventListener("change", (e) => {
    addImageFiles(e.target.files);
    e.target.value = "";
  });
  $("attachBar").addEventListener("click", (e) => {
    const rm = e.target.closest("[data-rm-attach]");
    if (!rm) return;
    state.attachments.splice(Number(rm.dataset.rmAttach), 1);
    renderAttachmentBar();
  });

  $("btnSend").addEventListener("click", () => {
    const val = input.value;
    sendUserMessage(val);
  });
  $("btnStop").addEventListener("click", stopStreaming);

  // Sidebar & top-strip controls
  $("selModel").addEventListener("change", (e) => {
    state.config.model = e.target.value;
    syncEngineConfig();
  });
  $("customModelInput").addEventListener("change", (e) => {
    state.config.model = e.target.value.trim();
    syncEngineConfig();
  });
  $("selEffort").addEventListener("change", (e) => {
    state.config.reasoning_effort = e.target.value;
    syncEngineConfig();
  });
  $("selMode").addEventListener("change", async (e) => {
    const next = e.target.value;
    if (next === "yolo" && state.config.permission_mode !== "yolo") {
      const ok = await confirmEnableYolo();
      if (!ok) {
        e.target.value = state.config.permission_mode || "auto-edit";
        return;
      }
    }
    state.config.permission_mode = next;
    if (next === "ask") state.allowAllSession = false;
    syncEngineConfig();
  });
  $("btnRefreshModels").addEventListener("click", async () => {
    const btn = $("btnRefreshModels");
    btn.disabled = true;
    try {
      const list = await fetchModelsForProvider(state.config.provider);
      showToast(`Loaded ${list.length} models for ${state.config.provider}`);
    } catch (err) {
      showToast(`Model refresh failed: ${err.message}`, "warn");
    } finally {
      btn.disabled = false;
    }
  });

  $("btnOpenProviders").addEventListener("click", () => openProviderModal(state.config.provider));
  $("topProviderPill").addEventListener("click", () => openProviderModal(state.config.provider));

  $("btnOpenStats").addEventListener("click", openStatsModal);
  $("btnCompact").addEventListener("click", compactConversation);
  $("btnOpenDiff").addEventListener("click", () => openDiffModal("diff"));
  $("btnUndoTurn").addEventListener("click", undoLastTurn);
  $("btnOpenSessions").addEventListener("click", openSessionsModal);
  $("activeSessionTitle").addEventListener("click", openSessionsModal);
  $("btnQuickNewSession").addEventListener("click", startFreshSession);
  $("btnExportMd").addEventListener("click", () => exportTranscript("md"));
  $("btnExportHtml").addEventListener("click", () => exportTranscript("html"));
  $("btnOpenHelp").addEventListener("click", openHelpModal);
  $("btnClearChat").addEventListener("click", clearConversation);

  // Modal 1: File Editor / Viewer
  $("tabFileEdit").addEventListener("click", () => setFileModalTab("edit"));
  $("tabFilePreview").addEventListener("click", () => setFileModalTab("preview"));
  $("tabFileDiff").addEventListener("click", () => setFileModalTab("diff"));
  $("fileEditorTextarea").addEventListener("input", updateFileModalStats);
  $("btnFileSave").addEventListener("click", saveActiveFile);
  $("btnFileDelete").addEventListener("click", deleteActiveFile);
  $("btnFileCopy").addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText($("fileEditorTextarea").value);
      showToast("Copied file contents");
    } catch {
      showToast("Copy failed", "warn");
    }
  });
  $("btnFileClose").addEventListener("click", () => attemptCloseFileModal());
  $("btnFileCloseX").addEventListener("click", () => attemptCloseFileModal());

  // Modal 2: New File
  $("btnCreateFile").addEventListener("click", () => {
    if (!state.engine) return;
    const path = $("newFilePath").value.trim();
    if (!path) {
      showToast("Enter a relative file path", "warn");
      return;
    }
    try {
      state.engine.write_file(path, $("newFileContent").value);
      closeModal("newFileModal");
      refreshWorkspaceFiles();
      persistActiveSession();
      showToast(`Created ${path}`);
    } catch (err) {
      showToast(`Invalid path: ${err}`, "err");
    }
  });
  $("btnCancelNewFile").addEventListener("click", () => closeModal("newFileModal"));
  $("btnNewFileCloseX").addEventListener("click", () => closeModal("newFileModal"));

  // Modal 3: Providers & API Keys
  $("providerModal").addEventListener("click", (e) => {
    const card = e.target.closest("[data-pick-provider]");
    if (!card) return;
    const nextId = card.dataset.pickProvider;
    if (nextId === state.selectedModalProvider) return;
    saveProviderDraft(state.selectedModalProvider);
    state.selectedModalProvider = nextId;
    renderProviderModal();
  });
  $("btnToggleKeyVis").addEventListener("click", () => {
    const inp = $("providerKeyInput");
    const showing = inp.type === "text";
    inp.type = showing ? "password" : "text";
    $("btnToggleKeyVis").textContent = showing ? "Show" : "Hide";
  });
  $("btnClearKey").addEventListener("click", () => {
    const id = state.selectedModalProvider;
    delete state.localKeys[id];
    saveStoredJson(STORAGE_KEYS.apiKeys, state.localKeys);
    state.providerDrafts[id] = { key: "", baseUrl: $("providerBaseUrlInput").value.trim() };
    renderProviderModal();
    renderAllControlsAndStatus();
    showToast(`Cleared local key for ${id}`);
  });
  $("btnTestProvider").addEventListener("click", async () => {
    const id = state.selectedModalProvider;
    const key = $("providerKeyInput").value.trim();
    const baseUrl = $("providerBaseUrlInput").value.trim();
    state.providerDrafts[id] = { key, baseUrl };
    const btn = $("btnTestProvider");
    const statusEl = $("providerTestStatus");
    if (btn.disabled) return;
    btn.disabled = true;
    btn.textContent = "Fetching…";
    statusEl.textContent = "Fetching…";
    try {
      const models = await fetchModelsForProvider(id, { key, baseUrl });
      statusEl.textContent = `Found ${models.length} models`;
    } catch (err) {
      statusEl.textContent = `${err.message}`;
    } finally {
      btn.disabled = false;
      btn.textContent = "Fetch models";
    }
  });
  $("btnApplyProvider").addEventListener("click", () => {
    const id = state.selectedModalProvider;
    const key = $("providerKeyInput").value.trim();
    const baseUrl = $("providerBaseUrlInput").value.trim();
    if (key) state.localKeys[id] = key;
    else delete state.localKeys[id];
    if (baseUrl) state.customBaseUrls[id] = baseUrl;
    else delete state.customBaseUrls[id];
    state.providerDrafts[id] = { key, baseUrl };
    saveStoredJson(STORAGE_KEYS.apiKeys, state.localKeys);
    saveStoredJson(STORAGE_KEYS.baseUrls, state.customBaseUrls);
    applySelectedProvider(id);
    closeModal("providerModal");
    renderAllControlsAndStatus();
    showToast(key ? `Saved & using ${id}` : `Using ${id} (no local key)`);
  });
  $("btnProviderCloseX").addEventListener("click", () => closeModal("providerModal"));

  // Modal 4: Sessions
  $("btnModalNewSession").addEventListener("click", startFreshSession);
  $("btnSessExportMd").addEventListener("click", () => exportTranscript("md"));
  $("btnSessExportHtml").addEventListener("click", () => exportTranscript("html"));
  $("btnSessionsCloseX").addEventListener("click", () => closeModal("sessionsModal"));
  $("sessionsList").addEventListener("click", async (e) => {
    const sw = e.target.closest("[data-sess-switch]");
    if (sw) {
      await switchSession(sw.dataset.sessSwitch);
      return;
    }
    const ren = e.target.closest("[data-sess-rename]");
    if (ren) {
      const s = state.sessions.find((item) => item.id === ren.dataset.sessRename);
      if (!s) return;
      openPromptDialog({
        title: "Rename session",
        message: "Give this saved session a new name.",
        inputLabel: "Session name",
        inputValue: s.title,
        confirmLabel: "Rename",
      }).then((next) => {
        if (!next) return;
        s.title = next;
        if (s.id === state.activeSessionId) $("activeSessionTitle").textContent = s.title;
        saveSessionsStore();
        renderSessionsModalList();
      });
      return;
    }
    const del = e.target.closest("[data-sess-delete]");
    if (del) {
      const id = del.dataset.sessDelete;
      const target = state.sessions.find((item) => item.id === id);
      const ok = await openConfirmDialog({
        title: "Delete saved session?",
        message: `Delete "${target?.title || "this session"}" from this browser? This cannot be undone.`,
        confirmLabel: "Delete session",
        cancelLabel: "Cancel",
        danger: true,
      });
      if (!ok) return;
      if (id === state.activeSessionId) {
        if (!(await guardActiveTurn("delete this session"))) return;
      }
      state.sessions = state.sessions.filter((item) => item.id !== id);
      saveSessionsStore();
      if (id === state.activeSessionId) {
        if (state.sessions.length > 0) {
          await switchSession(state.sessions[0].id, true);
        } else {
          await startFreshSession(true);
        }
      } else {
        renderSessionsModalList();
      }
    }
  });

  // Modal 5: Diff & Checkpoints
  $("tabModalDiff").addEventListener("click", () => setDiffModalTab("diff"));
  $("tabModalCheckpoints").addEventListener("click", () => setDiffModalTab("checkpoints"));
  $("btnModalUndo").addEventListener("click", () => {
    undoLastTurn();
    setDiffModalTab("diff");
  });
  $("btnCopyFullDiff").addEventListener("click", async () => {
    const raw = $("modalDiffContent").dataset.rawDiff || "";
    try {
      await navigator.clipboard.writeText(raw);
      showToast("Copied unified diff");
    } catch {
      showToast("Copy failed", "warn");
    }
  });
  $("modalCheckpointsList").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-rewind-id]");
    if (btn) rewindToCheckpoint(btn.dataset.rewindId);
  });
  $("btnDiffClose").addEventListener("click", () => closeModal("diffModal"));
  $("btnDiffCloseX").addEventListener("click", () => closeModal("diffModal"));

  // Modal 6 & 7: Stats & Help
  $("btnStatsClose").addEventListener("click", () => closeModal("statsModal"));
  $("btnStatsCloseX").addEventListener("click", () => closeModal("statsModal"));
  $("btnHelpClose").addEventListener("click", () => closeModal("helpModal"));
  $("btnHelpCloseX").addEventListener("click", () => closeModal("helpModal"));

  // Shared confirm / prompt dialog buttons
  $("confirmDialogOk").addEventListener("click", () => {
    if (state.confirmInputMode) {
      const value = $("confirmDialogInput").value.trim();
      if (!value) {
        $("confirmDialogInput").focus();
        return;
      }
      settleConfirmDialog(value);
    } else {
      settleConfirmDialog(true);
    }
  });
  $("confirmDialogCancel").addEventListener("click", () => settleConfirmDialog(null));
  $("confirmDialogInput").addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      $("confirmDialogOk").click();
    }
  });

  // Modal tab keyboard navigation
  const wireTablist = (modalId, tabIds, activate) => {
    const modal = $(modalId);
    const tablist = modal?.querySelector(".modal-tabs");
    if (!tablist) return;
    tablist.addEventListener("keydown", (e) => {
      const idx = tabIds.indexOf(document.activeElement?.id);
      if (idx < 0) return;
      let nextIdx = idx;
      if (e.key === "ArrowRight") nextIdx = (idx + 1) % tabIds.length;
      else if (e.key === "ArrowLeft") nextIdx = (idx - 1 + tabIds.length) % tabIds.length;
      else if (e.key === "Home") nextIdx = 0;
      else if (e.key === "End") nextIdx = tabIds.length - 1;
      else return;
      e.preventDefault();
      const tab = tabIds[nextIdx];
      activate(tab);
      $(tab)?.focus();
    });
  };
  wireTablist("fileModal", ["tabFileEdit", "tabFilePreview", "tabFileDiff"], (tabId) => {
    setFileModalTab(tabId === "tabFileEdit" ? "edit" : tabId === "tabFilePreview" ? "preview" : "diff");
  });
  wireTablist("diffModal", ["tabModalDiff", "tabModalCheckpoints"], (tabId) => {
    setDiffModalTab(tabId === "tabModalDiff" ? "diff" : "checkpoints");
  });

  // Backdrop click to dismiss any modal (routed through cleanup)
  document.querySelectorAll(".modal-backdrop").forEach((backdrop) => {
    backdrop.addEventListener("click", (e) => {
      if (e.target !== backdrop) return;
      if (backdrop.id === "confirmDialog") settleConfirmDialog(null);
      else if (backdrop.id === "fileModal") attemptCloseFileModal();
      else closeModal(backdrop.id);
    });
  });

  window.addEventListener("resize", syncDrawerAria);

  // Global keyboard shortcuts
  window.addEventListener("keydown", (e) => {
    const approvalEl = $("approval");
    if (
      approvalEl &&
      !approvalEl.classList.contains("hidden") &&
      modalStack.length === 0 &&
      !e.ctrlKey &&
      !e.metaKey &&
      !e.altKey
    ) {
      const active = document.activeElement;
      const inApproval = Boolean(active && approvalEl.contains(active));
      const inField = Boolean(
        active &&
          active.closest &&
          active.closest('input, textarea, select, [contenteditable="true"]'),
      );
      if (inApproval || !inField) {
        const key = e.key;
        if (key === "a" || key === "A") {
          e.preventDefault();
          resolvePendingApproval("allow");
          return;
        }
        if (key === "d" || key === "D" || key === "Escape") {
          e.preventDefault();
          resolvePendingApproval("deny");
          return;
        }
      }
    }
    if (e.key === "Tab") {
      const authOverlay = $("authOverlay");
      const authOpen = Boolean(authOverlay && !authOverlay.hidden);
      const topId = authOpen ? "authOverlay" : modalStack[modalStack.length - 1];
      const dialog = topId ? $(topId) : null;
      if (dialog) {
        const focusables = getFocusable(dialog);
        if (focusables.length > 0) {
          const first = focusables[0];
          const last = focusables[focusables.length - 1];
          if (e.shiftKey && (document.activeElement === first || !dialog.contains(document.activeElement))) {
            e.preventDefault();
            last.focus();
            return;
          }
          if (!e.shiftKey && (document.activeElement === last || !dialog.contains(document.activeElement))) {
            e.preventDefault();
            first.focus();
            return;
          }
        }
      }
    }
    if ((e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey) {
      if (e.key.toLowerCase() === "e") {
        e.preventDefault();
        toggleFilesPane();
        return;
      }
      if (e.key.toLowerCase() === "b") {
        e.preventDefault();
        toggleSidebarPane();
        return;
      }
    }
    if (e.key === "Escape") {
      if (closeAnyOpenModal()) return;
      if (state.isStreaming) {
        stopStreaming();
      } else {
        closeMobileDrawers();
      }
    }
  });
}

// ---------------------------------------------------------------------------
// Boot Sequence
// ---------------------------------------------------------------------------
function setEngineReadyUi(ready) {
  const input = $("input");
  const send = $("btnSend");
  const attach = $("btnAttachImage");
  if (input) {
    input.disabled = !ready;
    input.placeholder = ready
      ? "Ask tern to read, edit, or build…"
      : "Engine not ready…";
    if (ready) input.removeAttribute("aria-disabled");
    else input.setAttribute("aria-disabled", "true");
  }
  if (send) send.disabled = !ready;
  if (attach) attach.disabled = !ready;
}

function renderBootError(err) {
  const main = document.querySelector("main.pane-main");
  if (!main) return;
  main.querySelector(".boot-error-panel")?.remove();
  const panel = document.createElement("div");
  panel.className = "boot-error-panel";
  panel.setAttribute("role", "alert");
  const detail = String(err && err.stack ? err.stack : err?.message || err || "Unknown error");
  panel.innerHTML =
    `<h2 class="boot-error-title">tern couldn't start</h2>` +
    `<p class="boot-error-msg">The in-browser coding engine failed to load, so chat is paused. Check your connection and reload the page to try again.</p>` +
    `<div class="boot-error-actions"><button type="button" class="cli-btn ok" id="bootReloadBtn">Reload</button></div>` +
    `<details><summary>Technical details</summary><pre class="boot-error-details">${escapeHtml(detail)}</pre></details>`;
  const transcript = $("transcript");
  if (transcript && transcript.parentNode === main) main.insertBefore(panel, transcript);
  else main.appendChild(panel);
  const reloadBtn = panel.querySelector("#bootReloadBtn");
  if (reloadBtn) reloadBtn.addEventListener("click", () => location.reload());
  const rt = $("stRuntime");
  if (rt) {
    rt.textContent = "Engine unavailable";
    rt.classList.add("err");
  }
  $("liveStatus").textContent = "Engine failed to load. Reload to try again.";
  setEngineReadyUi(false);
}

async function initializeApp() {
  if (state.booted || state.initializing) return;
  state.initializing = true;
  try {
    await init();

    // Inject WASM default theme CSS layer
    if (typeof TernWasmEngine.default_theme_css === "function") {
      injectWasmThemeLayer(TernWasmEngine.default_theme_css(getCurrentTheme()));
    }

    // Load metadata from WASM and normalize provider / slash-command shapes
    state.version = typeof TernWasmEngine.version === "function" ? TernWasmEngine.version() : "wasm";
    const providersParsed = safeJsonParse(TernWasmEngine.providers_json(), FALLBACK_PROVIDERS);
    state.providers = (Array.isArray(providersParsed) && providersParsed.length > 0 ? providersParsed : FALLBACK_PROVIDERS).map((p) => ({
      ...p,
      id: p.id || p.name,
      name: p.display_name || p.name || p.id,
    }));

    const templatesParsed = safeJsonParse(TernWasmEngine.starter_templates_json(), FALLBACK_TEMPLATES);
    state.templates = Array.isArray(templatesParsed) && templatesParsed.length > 0 ? templatesParsed : FALLBACK_TEMPLATES;

    const slashParsed = safeJsonParse(TernWasmEngine.slash_commands_json(), []);
    const mergedSlash = new Map();
    for (const c of FALLBACK_SLASH_COMMANDS) {
      mergedSlash.set(c.name, c);
    }
    if (Array.isArray(slashParsed)) {
      for (const c of slashParsed) {
        const rawName = String(c.name || c.command || "").trim();
        if (!rawName) continue;
        const slashName = rawName.startsWith("/") ? rawName : `/${rawName}`;
        mergedSlash.set(slashName, { name: slashName, description: c.description || "" });
      }
    }
    state.slashCommands = Array.from(mergedSlash.values());

    state.engine = new TernWasmEngine();
    state.wasmReady = true;

    $("wVer").textContent = `v${state.version}`;
    $("mobVer").textContent = `v${state.version}`;
    $("stRuntime").textContent = `Browser v${state.version}`;
    $("stRuntime").classList.remove("err");
    $("wRuntimeBadge").textContent = `Browser engine v${state.version}`;

    // Restore last active session or initialize a fresh starter template
    let savedActiveId = null;
    try {
      savedActiveId = localStorage.getItem(STORAGE_KEYS.activeSessionId);
    } catch (_) {}

    const activeSess = state.sessions.find((s) => s.id === savedActiveId) || state.sessions[0] || null;

    if (activeSess && activeSess.stateJson) {
      state.activeSessionId = activeSess.id;
      try {
        state.engine.load_state_json(activeSess.stateJson);
      } catch (err) {
        console.warn("Failed to restore saved WASM state, loading default template:", err);
        state.engine.load_template(state.currentTemplateId);
      }
      state.currentTemplateId = activeSess.templateId || "ts-web";
      state.checkpoints = Array.isArray(activeSess.checkpoints) ? [...activeSess.checkpoints] : [];
      $("activeSessionTitle").textContent = activeSess.title;
      if (Array.isArray(activeSess.transcriptLog) && activeSess.transcriptLog.length > 0) {
        renderTranscriptFromLog(activeSess.transcriptLog);
      } else {
        rebuildTranscriptFromEngineHistory();
      }
    } else {
      const defaultTpl =
        state.templates.find((t) => t.id === "ts-web")?.id ||
        state.templates.find((t) => t.id !== "empty")?.id ||
        state.templates[0]?.id ||
        "ts-web";
      state.currentTemplateId = defaultTpl;
      state.engine.load_template(defaultTpl);
      createNewSessionRecord("Untitled session");
    }

    await fetchHealth();

    // If saved provider has no key, default gracefully to one with a server demo key if available
    if (!getProviderKey(state.config.provider) && !hasServerKey(state.config.provider)) {
      const demoProvider = state.providers.find((p) => hasServerKey(p.id));
      if (demoProvider) {
        state.config.provider = demoProvider.id;
        state.config.model =
          demoProvider.default_model ||
          demoProvider.defaultModel ||
          getActiveModelList(demoProvider.id)[0] ||
          state.config.model;
      }
    }

    renderTemplateControls();
    refreshWorkspaceFiles();
    syncEngineConfig();
    setEngineReadyUi(true);
    syncDrawerAria();
    state.booted = true;
  } catch (err) {
    console.error("WASM boot failed:", err);
    state.providers = FALLBACK_PROVIDERS;
    state.templates = FALLBACK_TEMPLATES;
    state.slashCommands = FALLBACK_SLASH_COMMANDS;
    renderTemplateControls();
    renderAllControlsAndStatus();
    renderBootError(err);
  } finally {
    state.initializing = false;
  }
}

async function boot() {
  applyTheme(getCurrentTheme());
  state.localKeys = loadStoredMap(STORAGE_KEYS.apiKeys);
  state.customBaseUrls = loadStoredMap(STORAGE_KEYS.baseUrls);
  const savedConfig = loadStoredMap(STORAGE_KEYS.config);
  state.config = { ...state.config, ...savedConfig };
  state.sessions = loadSessionsStore();

  wireEvents();
  syncDrawerAria();
  setEngineReadyUi(false);
  const rt = $("stRuntime");
  if (rt) rt.textContent = "Checking sign-in…";

  // Defer loading the WASM module until auth succeeds (or auth is disabled)
  const authOk = await checkAuthStatus();
  if (authOk && (!state.authEnabled || state.authenticated)) {
    await initializeApp();
  } else if (authOk) {
    if (rt) rt.textContent = "Sign in to start";
  } else {
    if (rt) rt.textContent = "Auth check failed";
  }
}

boot();
