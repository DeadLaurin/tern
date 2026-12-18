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
  { name: "/provider", description: "Open provider & BYOK key settings (/provider <id>)" },
  { name: "/mode", description: "Switch permission mode: ask | auto-edit | yolo" },
  { name: "/diff", description: "Inspect workspace unified diff (/diff [path])" },
  { name: "/rewind", description: "Rewind to a turn checkpoint (/rewind [id])" },
  { name: "/undo", description: "Undo the last conversation turn & file changes" },
  { name: "/export", description: "Export transcript (/export md | html)" },
  { name: "/stats", description: "Open SVG token & cost telemetry modal" },
  { name: "/sessions", description: "Manage saved browser sessions" },
  { name: "/files", description: "Toggle the Virtual Workspace Explorer rail" },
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
  activeFilePath: null,
  activeFileTab: "edit",
  selectedModalProvider: "deepseek",
  slashMatches: [],
  slashIndex: 0,
  autoScroll: true,
  toastTimer: null,
  rafId: null,
  streamLive: null, // { text, reasoning, assistantEl, bodyEl, reasoningEl, reasoningBodyEl }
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
  if (btn) btn.textContent = normalized === "light" ? "Theme: Light" : "Theme: Dark";
  const topBtn = $("btnTopTheme");
  if (topBtn) topBtn.textContent = normalized === "light" ? "☀" : "◐";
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

function saveStoredJson(key, value) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
    return true;
  } catch (err) {
    console.warn("localStorage save failed:", key, err);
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
    badge.textContent = "Local key set";
    badge.className = "key-badge local";
    dot.className = "key-dot ok";
  } else if (serverKey) {
    badge.textContent = "Cloudflare demo key";
    badge.className = "key-badge demo";
    dot.className = "key-dot demo";
  } else {
    badge.textContent = "Key required";
    badge.className = "key-badge required";
    dot.className = "key-dot missing";
  }

  // Model selector sync
  populateModelSelect();

  // Effort & Permission Mode sync
  $("selEffort").value = state.config.reasoning_effort || "high";
  $("selMode").value = state.config.permission_mode || "auto-edit";

  // Bottom status bar
  $("stModel").textContent = state.config.model || providerId;
  $("stEffort").textContent = state.config.reasoning_effort || "high";
  const stMode = $("stMode");
  stMode.textContent = state.config.permission_mode || "auto-edit";
  stMode.className = `st-seg click st-mode ${state.config.permission_mode}`;

  const composer = $("composerBox");
  composer.classList.toggle("yolo", state.config.permission_mode === "yolo");

  // Context & Cost gauges
  const ctxPctRound = Math.round(metrics.contextPct);
  const cachePctRound = Math.round(metrics.cacheHitPct);

  $("ctxPctLabel").textContent = `${ctxPctRound}%`;
  const ctxFill = $("ctxBarFill");
  ctxFill.style.width = `${metrics.contextPct.toFixed(1)}%`;
  ctxFill.className = `gauge-fill ${metrics.contextPct >= 80 ? "warn" : "sage"}`;
  $("ctxTokensLabel").textContent = `${formatNumber(metrics.contextUsed)} / ${formatNumber(metrics.contextLimit)} tokens`;

  $("cachePctLabel").textContent = `${cachePctRound}%`;
  $("cacheBarFill").style.width = `${metrics.cacheHitPct.toFixed(1)}%`;

  $("sbTotalTokens").textContent = formatNumber(metrics.totalTokens);
  $("sbCostUsd").textContent = formatUsd(metrics.costUsd);
  $("sbTurnsCount").textContent = String(metrics.turns);

  $("stCtx").textContent = `${ctxPctRound}% ctx`;
  $("stCost").textContent = formatUsd(metrics.costUsd);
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
    listEl.innerHTML = `<div class="sb-empty">No active tasks yet.</div>`;
    return;
  }

  listEl.innerHTML = items
    .map((item) => {
      const st = String(item.status || "pending").toLowerCase();
      const mark =
        st === "completed" || st === "done"
          ? "✓"
          : st === "in_progress" || st === "running"
            ? "◐"
            : "○";
      const text = item.content || item.text || item.title || "";
      return `<div class="todo-item ${escapeHtml(st)}"><span class="todo-mark">${mark}</span><span>${escapeHtml(text)}</span></div>`;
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

function fileIconForPath(path) {
  const ext = path.split(".").pop()?.toLowerCase() || "";
  if (["ts", "tsx", "js", "jsx", "mjs"].includes(ext)) return "◈";
  if (["rs"].includes(ext)) return "⚙";
  if (["py"].includes(ext)) return "◇";
  if (["json", "toml", "yaml", "yml"].includes(ext)) return "◫";
  if (["html", "css", "svg"].includes(ext)) return "◎";
  if (["md", "txt"].includes(ext)) return "≡";
  return "·";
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
  $("stWorkspace").textContent = dirtyCount > 0 ? `${count} files (${dirtyCount}*)` : `${count} files`;

  const tpl = state.templates.find((t) => t.id === state.currentTemplateId);
  const tplLabel = tpl ? tpl.name : "Virtual VFS";
  $("wWorkspaceBadge").textContent = `${count} ${count === 1 ? "file" : "files"} · ${tplLabel}`;

  const modBadge = $("wsModifiedBadge");
  if (dirtyCount > 0) {
    modBadge.textContent = `${dirtyCount} modified ${dirtyCount === 1 ? "file" : "files"}`;
    modBadge.classList.add("dirty");
  } else {
    modBadge.textContent = "Clean workspace";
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
        `<button class="tree-dir-btn" type="button" data-dir="${escapeHtml(fullDir)}" style="padding-left:${6 + depth * 12}px" role="treeitem" aria-expanded="${!collapsed}">` +
          `<span class="tree-caret">${collapsed ? "▸" : "▾"}</span>` +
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
        `<button class="tree-file-btn" type="button" data-file="${escapeHtml(file.path)}" style="padding-left:${18 + depth * 12}px" role="treeitem" title="${escapeHtml(file.path)}">` +
          `<span class="tree-icon">${fileIconForPath(file.path)}</span>` +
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

function switchTemplate(templateId, skipConfirm = false) {
  if (!state.engine) return;
  const hasDirty = state.files.some((f) => f.modified || f.created);
  if (!skipConfirm && hasDirty) {
    const ok = window.confirm("Switching templates replaces the current virtual workspace files. Continue?");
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
  let skipped = 0;

  for (const file of Array.from(fileList)) {
    const relPath = (file.webkitRelativePath || file.name || "").replace(/^\/+/, "");
    if (!relPath || relPath.includes("node_modules/") || relPath.startsWith(".git/")) {
      skipped++;
      continue;
    }
    if (file.size > MAX_UPLOAD_BYTES) {
      skipped++;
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
        skipped++;
        continue;
      }
      const text = new TextDecoder("utf-8", { fatal: false }).decode(bytes);
      state.engine.write_file(relPath, text);
      imported++;
    } catch (err) {
      console.warn("Failed to import", relPath, err);
      skipped++;
    }
  }

  refreshWorkspaceFiles();
  persistActiveSession();
  if (imported > 0) {
    showToast(`Imported ${imported} ${imported === 1 ? "file" : "files"}${skipped ? ` (${skipped} skipped)` : ""}`);
  } else {
    showToast("No text files imported", "warn");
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
  $("fileModalPath").textContent = path;
  $("fileEditorTextarea").value = content;
  updateFileModalStats();
  setFileModalTab(initialTab);
  openModal("fileModal");
}

function updateFileModalStats() {
  const val = $("fileEditorTextarea").value;
  const lines = val ? val.split("\n").length : 0;
  const bytes = new TextEncoder().encode(val).length;
  $("fileModalMeta").textContent = formatBytes(bytes);
  $("fileEditorStats").textContent = `${lines} ${lines === 1 ? "line" : "lines"} · ${formatBytes(bytes)}`;
}

function setFileModalTab(tab) {
  state.activeFileTab = tab;
  $("tabFileEdit").classList.toggle("active", tab === "edit");
  $("tabFilePreview").classList.toggle("active", tab === "preview");
  $("tabFileDiff").classList.toggle("active", tab === "diff");
  $("tabFileEdit").setAttribute("aria-selected", String(tab === "edit"));
  $("tabFilePreview").setAttribute("aria-selected", String(tab === "preview"));
  $("tabFileDiff").setAttribute("aria-selected", String(tab === "diff"));

  const editor = $("fileEditorTextarea");
  const preview = $("filePreviewCode");
  const diffView = $("fileDiffView");

  editor.classList.toggle("hidden", tab !== "edit");
  preview.classList.toggle("hidden", tab !== "preview");
  diffView.classList.toggle("hidden", tab !== "diff");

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
    state.engine.write_file(state.activeFilePath, $("fileEditorTextarea").value);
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

function deleteActiveFile() {
  if (!state.engine || !state.activeFilePath) return;
  const path = state.activeFilePath;
  if (!window.confirm(`Delete ${path} from the virtual workspace?`)) return;
  try {
    state.engine.delete_file(path);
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
    `<span class="tool-glyph">⚙</span>` +
    `<span class="tool-name">${escapeHtml(name)}</span>` +
    `<span class="tool-summary">${escapeHtml(summary)}</span>` +
    `<span class="tool-status">${status === "running" ? '<span class="tool-spin"></span> running' : status === "error" ? "✗ error" : "✓"}</span>`;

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
        statusEl.textContent = isError ? "✗ error" : "✓";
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
    live.assistantEl.innerHTML = renderMarkdown(live.text) + (isFinal ? "" : '<span class="caret"></span>');
  }

  scrollToBottom();
}

function finalizeStreamLive() {
  if (state.rafId != null) {
    cancelAnimationFrame(state.rafId);
    state.rafId = null;
  }
  if (!state.streamLive) return;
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

function requestUserApproval(toolName, argsObj, diffText = "") {
  return new Promise((resolve) => {
    state.pendingApproval = { resolve };
    const banner = $("approval");
    $("apprHead").textContent = `⚠ Approval required · ${toolName}`;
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
    scrollToBottom(true);
  });
}

function resolvePendingApproval(decision) {
  const pending = state.pendingApproval;
  state.pendingApproval = null;
  $("approval").classList.add("hidden");
  if (!pending) return;

  if (decision === "yolo") {
    state.config.permission_mode = "yolo";
    syncEngineConfig();
    showToast("Switched permission mode to YOLO", "warn");
    pending.resolve(true);
  } else {
    pending.resolve(decision === "allow");
  }
}

// ---------------------------------------------------------------------------
// Local Auth (Cloudflare deployment password) UI & Flow
// ---------------------------------------------------------------------------
function setAuthError(message = "") {
  const el = $("authError");
  if (!el) return;
  if (message) {
    el.textContent = message;
    el.hidden = false;
  } else {
    el.textContent = "";
    el.hidden = true;
  }
}

function openAuthOverlay(message = "") {
  const overlay = $("authOverlay");
  if (!overlay) return;
  overlay.hidden = false;
  const signOut = $("signOutBtn");
  if (signOut) signOut.hidden = true;
  setAuthError(message);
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
  if (overlay) overlay.hidden = true;
  setAuthError("");
  const input = $("authPasswordInput");
  if (input && input.type !== "password") input.type = "password";
  const toggle = $("authToggleVisibility");
  if (toggle) {
    toggle.textContent = "Show";
    toggle.setAttribute("aria-label", "Show password");
    toggle.setAttribute("aria-pressed", "false");
  }
}

function syncAuthUi() {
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
    if (!resp.ok) return;
    const data = await resp.json().catch(() => null);
    if (!data || typeof data !== "object") return;
    state.authEnabled = Boolean(data.auth_enabled);
    state.authenticated = data.authenticated !== false;
    syncAuthUi();
  } catch (err) {
    console.warn("Auth status check failed:", err);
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
      closeAuthOverlay();
      const signOut = $("signOutBtn");
      if (signOut) signOut.hidden = !(state.authEnabled && state.authenticated);
      showToast("Signed in");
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

async function handleSignOut() {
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
  const signOut = $("signOutBtn");
  if (signOut) signOut.hidden = true;
  const input = $("authPasswordInput");
  if (input) input.value = "";
  openAuthOverlay("");
  renderAllControlsAndStatus();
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

async function fetchModelsForProvider(providerId) {
  const headers = { "Content-Type": "application/json" };
  const key = getProviderKey(providerId);
  if (key) headers["X-Tern-Api-Key"] = key;

  const body = { provider: providerId };
  const baseUrl = (state.customBaseUrls[providerId] || "").trim();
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
  if (state.abortController) {
    state.abortController.abort();
    state.abortController = null;
  }
  if (state.pendingApproval) {
    resolvePendingApproval("deny");
  }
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

async function sendUserMessage(rawText) {
  if (!state.wasmReady || !state.engine) {
    showToast("WASM engine is not initialized yet.", "err");
    return;
  }
  if (state.isStreaming) {
    showToast("Wait for the current response or click Stop.", "warn");
    return;
  }

  const text = rawText.trim();
  const images = [...state.attachments];
  if (!text && images.length === 0) return;

  if (text.startsWith("/") && images.length === 0) {
    await handleSlashCommand(text);
    return;
  }

  // Ensure an API key or server demo key is available
  const providerId = state.config.provider;
  if (!getProviderKey(providerId) && !hasServerKey(providerId)) {
    appendInfoEntry(
      `No API key configured for ${providerId}. Add your local BYOK key (stored only in your browser) or switch to a provider with a Cloudflare demo key.`,
      true,
    );
    openProviderModal(providerId);
    return;
  }

  // Clear attachments & input
  state.attachments = [];
  renderAttachmentBar();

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

        const needsAppr =
          typeof call.needs_approval === "boolean"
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
        if (execRes.needs_approval || execRes.action === "needs_approval" || execRes.status === "needs_approval") {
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
    setStreamingUI(false, "");
    refreshWorkspaceFiles();
    refreshEngineStatus();
    persistActiveSession();
  }
}

// ---------------------------------------------------------------------------
// Slash Commands & Autocomplete
// ---------------------------------------------------------------------------
function getSlashList() {
  return state.slashCommands.length > 0 ? state.slashCommands : FALLBACK_SLASH_COMMANDS;
}

function updateSlashMenu() {
  const val = $("input").value;
  const menu = $("slashMenu");
  if (!val.startsWith("/") || val.includes("\n") || val.includes(" ")) {
    menu.classList.add("hidden");
    state.slashMatches = [];
    return;
  }

  const query = val.toLowerCase();
  const matches = getSlashList().filter((cmd) => {
    const name = (cmd.name || cmd.command || "").toLowerCase();
    return name.startsWith(query);
  });

  if (matches.length === 0) {
    menu.classList.add("hidden");
    state.slashMatches = [];
    return;
  }

  state.slashMatches = matches;
  if (state.slashIndex >= matches.length) state.slashIndex = 0;

  menu.innerHTML = matches
    .map((cmd, idx) => {
      const name = cmd.name || cmd.command || "";
      const active = idx === state.slashIndex ? " active" : "";
      return (
        `<div class="slash-row${active}" data-slash-idx="${idx}" role="option" aria-selected="${idx === state.slashIndex}">` +
        `<span class="slash-marker">${idx === state.slashIndex ? "▸" : ""}</span>` +
        `<span class="slash-cmd">${escapeHtml(name)}</span>` +
        `<span class="slash-desc">${escapeHtml(cmd.description || "")}</span>` +
        `</div>`
      );
    })
    .join("");
  menu.classList.remove("hidden");
}

function acceptSlashSelection(executeImmediately = false) {
  const chosen = state.slashMatches[state.slashIndex];
  if (!chosen) return false;
  const name = chosen.name || chosen.command || "";
  const input = $("input");
  $("slashMenu").classList.add("hidden");
  state.slashMatches = [];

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
      clearConversation();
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
        state.config.permission_mode = arg;
        syncEngineConfig();
        appendInfoEntry(`Permission mode set to ${arg}`);
      } else {
        cyclePermissionMode();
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

function clearConversation() {
  if (!state.engine) return;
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

function rewindToCheckpoint(checkpointId) {
  if (!state.engine) return;
  const idStr = String(checkpointId);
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
    } catch (_) {}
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

function switchSession(sessionId) {
  if (!state.engine) return;
  const target = state.sessions.find((s) => s.id === sessionId);
  if (!target) return;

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

function startFreshSession() {
  if (!state.engine) return;
  persistActiveSession();
  state.engine.clear_history();
  state.transcriptLog = [];
  state.checkpoints = [];
  state.todos = [];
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
function openProviderModal(providerId = state.config.provider) {
  state.selectedModalProvider = providerId || state.config.provider;
  renderProviderModal();
  openModal("providerModal");
}

function renderProviderModal() {
  const grid = $("providerGrid");
  const selectedId = state.selectedModalProvider;
  const list = state.providers.length > 0 ? state.providers : FALLBACK_PROVIDERS;

  grid.innerHTML = list
    .map((p) => {
      const hasLocal = Boolean(getProviderKey(p.id));
      const hasDemo = hasServerKey(p.id);
      const isSel = p.id === selectedId;
      return (
        `<button class="provider-card${isSel ? " selected" : ""}" type="button" data-pick-provider="${escapeHtml(p.id)}">` +
        `<div class="provider-card-name">${escapeHtml(p.name || p.id)}</div>` +
        `<div class="provider-card-sub">${escapeHtml(p.id)} · ${escapeHtml(p.dialect || "openai")}</div>` +
        `<div class="provider-badges">` +
        (hasLocal ? `<span class="mini-tag local">Local key</span>` : "") +
        (hasDemo ? `<span class="mini-tag demo">Cloudflare demo</span>` : "") +
        (!hasLocal && !hasDemo ? `<span class="mini-tag">BYOK</span>` : "") +
        `</div></button>`
      );
    })
    .join("");

  const meta = getProviderMeta(selectedId);
  const localKey = getProviderKey(selectedId);
  const demoKey = hasServerKey(selectedId);

  $("cfgProviderName").textContent = meta.name || selectedId;
  $("cfgProviderMeta").textContent = `${meta.id} · ${meta.dialect || "openai"}`;

  const statusEl = $("cfgProviderStatus");
  if (localKey) {
    statusEl.textContent = "Local key saved";
    statusEl.className = "key-badge local";
  } else if (demoKey) {
    statusEl.textContent = "Cloudflare demo key available";
    statusEl.className = "key-badge demo";
  } else {
    statusEl.textContent = "BYOK key required";
    statusEl.className = "key-badge required";
  }

  $("providerKeyInput").value = localKey;
  $("providerKeyInput").type = "password";
  $("btnToggleKeyVis").textContent = "Show";
  $("providerBaseUrlInput").value = state.customBaseUrls[selectedId] || "";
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
  $("tabModalDiff").classList.toggle("active", tab === "diff");
  $("tabModalCheckpoints").classList.toggle("active", tab === "checkpoints");
  $("tabModalDiff").setAttribute("aria-selected", String(tab === "diff"));
  $("tabModalCheckpoints").setAttribute("aria-selected", String(tab === "checkpoints"));

  const diffEl = $("modalDiffContent");
  const cpEl = $("modalCheckpointsList");
  diffEl.classList.toggle("hidden", tab !== "diff");
  cpEl.classList.toggle("hidden", tab !== "checkpoints");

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
    `<div><div class="ring-title">Context Window</div><div class="ring-sub">${formatNumber(m.contextUsed)} / ${formatNumber(m.contextLimit)} tokens</div></div></div>` +
    `<div class="ring-card">${buildSvgRing(m.cacheHitPct, "--accent")}` +
    `<div><div class="ring-title">Prompt Cache Hit</div><div class="ring-sub">${formatNumber(m.cachedTokens)} cached tokens</div></div></div>`;

  $("statsKpis").innerHTML =
    `<div class="kpi-card"><div class="kpi-label">Total Tokens</div><div class="kpi-value">${formatNumber(m.totalTokens)}</div></div>` +
    `<div class="kpi-card"><div class="kpi-label">Est. Cost</div><div class="kpi-value accent">${formatUsd(m.costUsd)}</div></div>` +
    `<div class="kpi-card"><div class="kpi-label">Turns</div><div class="kpi-value sage">${m.turns}</div></div>` +
    `<div class="kpi-card"><div class="kpi-label">Tool Calls</div><div class="kpi-value blue">${m.toolCalls}</div></div>`;

  const maxTok = Math.max(1, m.promptTokens, m.cachedTokens, m.completionTokens, m.reasoningTokens);
  const bars = [
    { label: "Prompt / Input", val: m.promptTokens, cls: "blue" },
    { label: "Prompt Cache Hits", val: m.cachedTokens, cls: "reasoning" },
    { label: "Completion / Output", val: m.completionTokens, cls: "sage" },
    { label: "Reasoning Tokens", val: m.reasoningTokens, cls: "amber" },
  ];

  $("statsBreakdown").innerHTML =
    `<div class="sb-head">TOKEN BREAKDOWN</div>` +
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
// Modal & Drawer Helpers
// ---------------------------------------------------------------------------
function openModal(id) {
  $(id)?.classList.remove("hidden");
}

function closeModal(id) {
  $(id)?.classList.add("hidden");
}

function closeAnyOpenModal() {
  const ids = ["fileModal", "newFileModal", "providerModal", "sessionsModal", "diffModal", "statsModal", "helpModal"];
  for (const id of ids) {
    const el = $(id);
    if (el && !el.classList.contains("hidden")) {
      el.classList.add("hidden");
      return true;
    }
  }
  return false;
}

function isMobileViewport() {
  return window.matchMedia("(max-width: 900px)").matches;
}

function closeMobileDrawers() {
  const app = $("app");
  app.classList.remove("drawer-files", "drawer-sidebar");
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
}

function cyclePermissionMode() {
  const order = ["ask", "auto-edit", "yolo"];
  const idx = order.indexOf(state.config.permission_mode);
  state.config.permission_mode = order[(idx + 1) % order.length];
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
        `<button type="button" data-rm-attach="${idx}" aria-label="Remove attachment">✕</button></span>`,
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
  const ta = $("input");
  ta.style.height = "auto";
  ta.style.height = `${Math.min(ta.scrollHeight, window.innerHeight * 0.28)}px`;
}

// ---------------------------------------------------------------------------
// Event Listeners Wiring
// ---------------------------------------------------------------------------
function wireEvents() {
  // Layout toggles & mobile drawers
  $("btnToggleFiles").addEventListener("click", toggleFilesPane);
  $("btnCloseFiles").addEventListener("click", toggleFilesPane);
  $("mobFilesBtn").addEventListener("click", toggleFilesPane);
  $("btnToggleSidebar").addEventListener("click", toggleSidebarPane);
  $("btnCloseSidebar").addEventListener("click", toggleSidebarPane);
  $("mobSidebarBtn").addEventListener("click", toggleSidebarPane);
  $("drawerBackdrop").addEventListener("click", closeMobileDrawers);
  $("stWorkspace").addEventListener("click", toggleFilesPane);

  // Theme toggles
  $("btnToggleTheme").addEventListener("click", toggleTheme);
  $("btnTopTheme").addEventListener("click", toggleTheme);

  // Local auth overlay & sign-out
  $("authForm").addEventListener("submit", handleAuthLogin);
  $("authToggleVisibility").addEventListener("click", toggleAuthPasswordVisibility);
  $("signOutBtn").addEventListener("click", handleSignOut);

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
    const dist = transcript.scrollHeight - transcript.scrollTop - transcript.clientHeight;
    state.autoScroll = dist < 48;
    $("jumpBtn").classList.toggle("show", !state.autoScroll && $("messages").children.length > 0);
  });
  $("jumpBtn").addEventListener("click", () => {
    state.autoScroll = true;
    scrollToBottom(true);
    $("jumpBtn").classList.remove("show");
  });

  // Approval banner buttons
  $("btnApprAllow").addEventListener("click", () => resolvePendingApproval("allow"));
  $("btnApprYolo").addEventListener("click", () => resolvePendingApproval("yolo"));
  $("btnApprDeny").addEventListener("click", () => resolvePendingApproval("deny"));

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
        $("slashMenu").classList.add("hidden");
        return;
      }
    }

    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      const val = input.value;
      input.value = "";
      autoResizeInput();
      $("slashMenu").classList.add("hidden");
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
    input.value = "";
    autoResizeInput();
    $("slashMenu").classList.add("hidden");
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
  $("selMode").addEventListener("change", (e) => {
    state.config.permission_mode = e.target.value;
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
  $("stModel").addEventListener("click", () => openProviderModal(state.config.provider));
  $("stEffort").addEventListener("click", () => $("selEffort").focus());
  $("stMode").addEventListener("click", cyclePermissionMode);
  $("stCtx").addEventListener("click", openStatsModal);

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
  $("btnFileClose").addEventListener("click", () => closeModal("fileModal"));
  $("btnFileCloseX").addEventListener("click", () => closeModal("fileModal"));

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

  // Modal 3: Providers & BYOK Keys
  $("providerGrid").addEventListener("click", (e) => {
    const card = e.target.closest("[data-pick-provider]");
    if (!card) return;
    state.selectedModalProvider = card.dataset.pickProvider;
    renderProviderModal();
  });
  $("btnToggleKeyVis").addEventListener("click", () => {
    const inp = $("providerKeyInput");
    const showing = inp.type === "text";
    inp.type = showing ? "password" : "text";
    $("btnToggleKeyVis").textContent = showing ? "Show" : "Hide";
  });
  $("btnSaveKey").addEventListener("click", () => {
    const id = state.selectedModalProvider;
    const key = $("providerKeyInput").value.trim();
    const baseUrl = $("providerBaseUrlInput").value.trim();
    if (key) state.localKeys[id] = key;
    else delete state.localKeys[id];
    if (baseUrl) state.customBaseUrls[id] = baseUrl;
    else delete state.customBaseUrls[id];
    saveStoredJson(STORAGE_KEYS.apiKeys, state.localKeys);
    saveStoredJson(STORAGE_KEYS.baseUrls, state.customBaseUrls);
    renderProviderModal();
    if (id === state.config.provider) syncEngineConfig();
    showToast(key ? `Saved local key for ${id}` : `Updated settings for ${id}`);
  });
  $("btnClearKey").addEventListener("click", () => {
    const id = state.selectedModalProvider;
    delete state.localKeys[id];
    saveStoredJson(STORAGE_KEYS.apiKeys, state.localKeys);
    $("providerKeyInput").value = "";
    renderProviderModal();
    renderAllControlsAndStatus();
    showToast(`Cleared local key for ${id}`);
  });
  $("btnTestProvider").addEventListener("click", async () => {
    const id = state.selectedModalProvider;
    const key = $("providerKeyInput").value.trim();
    const baseUrl = $("providerBaseUrlInput").value.trim();
    if (key) {
      state.localKeys[id] = key;
      saveStoredJson(STORAGE_KEYS.apiKeys, state.localKeys);
    }
    if (baseUrl) {
      state.customBaseUrls[id] = baseUrl;
      saveStoredJson(STORAGE_KEYS.baseUrls, state.customBaseUrls);
    }
    $("providerTestStatus").textContent = "Fetching models…";
    try {
      const models = await fetchModelsForProvider(id);
      $("providerTestStatus").textContent = `✓ Found ${models.length} models`;
      renderProviderModal();
    } catch (err) {
      $("providerTestStatus").textContent = `✗ ${err.message}`;
    }
  });
  $("btnApplyProvider").addEventListener("click", () => {
    const id = state.selectedModalProvider;
    const key = $("providerKeyInput").value.trim();
    const baseUrl = $("providerBaseUrlInput").value.trim();
    if (key) {
      state.localKeys[id] = key;
      saveStoredJson(STORAGE_KEYS.apiKeys, state.localKeys);
    }
    if (baseUrl) {
      state.customBaseUrls[id] = baseUrl;
      saveStoredJson(STORAGE_KEYS.baseUrls, state.customBaseUrls);
    }
    applySelectedProvider(id);
    closeModal("providerModal");
    showToast(`Active provider: ${id}`);
  });
  $("btnProviderCloseX").addEventListener("click", () => closeModal("providerModal"));

  // Modal 4: Sessions
  $("btnModalNewSession").addEventListener("click", startFreshSession);
  $("btnSessExportMd").addEventListener("click", () => exportTranscript("md"));
  $("btnSessExportHtml").addEventListener("click", () => exportTranscript("html"));
  $("btnSessionsCloseX").addEventListener("click", () => closeModal("sessionsModal"));
  $("sessionsList").addEventListener("click", (e) => {
    const sw = e.target.closest("[data-sess-switch]");
    if (sw) {
      switchSession(sw.dataset.sessSwitch);
      return;
    }
    const ren = e.target.closest("[data-sess-rename]");
    if (ren) {
      const s = state.sessions.find((item) => item.id === ren.dataset.sessRename);
      if (!s) return;
      const next = window.prompt("Rename session:", s.title);
      if (next && next.trim()) {
        s.title = next.trim();
        if (s.id === state.activeSessionId) $("activeSessionTitle").textContent = s.title;
        saveSessionsStore();
        renderSessionsModalList();
      }
      return;
    }
    const del = e.target.closest("[data-sess-delete]");
    if (del) {
      const id = del.dataset.sessDelete;
      if (!window.confirm("Delete this saved session?")) return;
      state.sessions = state.sessions.filter((item) => item.id !== id);
      saveSessionsStore();
      if (id === state.activeSessionId) {
        if (state.sessions.length > 0) {
          switchSession(state.sessions[0].id);
        } else {
          startFreshSession();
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

  // Backdrop click to dismiss any modal
  document.querySelectorAll(".modal-backdrop").forEach((backdrop) => {
    backdrop.addEventListener("click", (e) => {
      if (e.target === backdrop) backdrop.classList.add("hidden");
    });
  });

  // Global keyboard shortcuts
  window.addEventListener("keydown", (e) => {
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
async function boot() {
  applyTheme(getCurrentTheme());
  state.localKeys = loadStoredMap(STORAGE_KEYS.apiKeys);
  state.customBaseUrls = loadStoredMap(STORAGE_KEYS.baseUrls);
  const savedConfig = loadStoredMap(STORAGE_KEYS.config);
  state.config = { ...state.config, ...savedConfig };
  state.sessions = loadSessionsStore();

  wireEvents();

  // Fetch Cloudflare Worker auth status & health / demo key availability in parallel
  const authPromise = checkAuthStatus();
  const healthPromise = fetchHealth();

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
    $("stRuntime").textContent = `WASM v${state.version}`;
    $("wRuntimeBadge").textContent = `Rust/WASM v${state.version}`;

    // Restore last active session or initialize a fresh starter template
    let savedActiveId = null;
    try {
      savedActiveId = localStorage.getItem(STORAGE_KEYS.activeSessionId);
    } catch (_) {}

    const activeSess =
      state.sessions.find((s) => s.id === savedActiveId) || state.sessions[0] || null;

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

    await Promise.all([healthPromise, authPromise]);

    // If saved provider has no key, default gracefully to one with a server demo key if available
    if (!getProviderKey(state.config.provider) && !hasServerKey(state.config.provider)) {
      const demoProvider = state.providers.find((p) => hasServerKey(p.id));
      if (demoProvider) {
        state.config.provider = demoProvider.id;
        state.config.model = demoProvider.default_model || demoProvider.defaultModel || getActiveModelList(demoProvider.id)[0] || state.config.model;
      }
    }

    renderTemplateControls();
    refreshWorkspaceFiles();
    syncEngineConfig();
  } catch (err) {
    console.error("WASM boot failed:", err);
    state.providers = FALLBACK_PROVIDERS;
    state.templates = FALLBACK_TEMPLATES;
    state.slashCommands = FALLBACK_SLASH_COMMANDS;
    renderTemplateControls();
    renderAllControlsAndStatus();
    const rt = $("stRuntime");
    rt.textContent = "WASM unavailable";
    rt.classList.add("err");
    $("liveStatus").textContent =
      "WASM module ./pkg/tern_wasm.js failed to load. Build tern-wasm with wasm-pack to enable the in-browser engine.";
  }
}

boot();
