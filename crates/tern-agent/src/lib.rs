//! `tern-agent` — tern's model-agnostic agent loop.
//!
//! Rust port of Go's `internal/agent`. The loop is deliberately small and
//! explicit: it builds a stable request prefix (system prompt + tool
//! definitions + append-only history), streams a response, runs tool calls
//! under the permission engine, checkpoints file mutations, and persists every
//! message to the session transcript. Context compaction keeps long sessions
//! inside the model window while remaining reversible on disk.
//!
//! # Modules
//!
//! * [`events`] — the JSON event envelope emitted by the loop.
//! * [`prompt`] — the stable system prompt and dynamic initial context.
//! * [`model_guidance`] — static, model-specific prompt guidance.
//! * [`compact`] — token estimation and reversible compaction helpers.
//! * [`adapters`] — `web_fetch`, `web_search`, MCP, and extension tools.
//! * [`agent`] — [`Agent`], [`AgentOptions`], [`TurnResult`], and friends.
//!
//! # Example
//!
//! ```no_run
//! # async fn run() -> Result<(), tern_agent::AgentError> {
//! use std::sync::Arc;
//! use tern_agent::{Agent, AgentOptions};
//! use tern_provider::MockProvider;
//! use tern_tools::Registry;
//! use tokio_util::sync::CancellationToken;
//!
//! let provider = Arc::new(MockProvider::new());
//! let agent = Agent::new(
//!     AgentOptions::default()
//!         .with_provider(provider)
//!         .with_registry(Registry::new())
//!         .with_work_dir("."),
//! );
//! # let _ = &agent;
//! # let _ = CancellationToken::new();
//! # Ok(())
//! # }
//! ```

pub mod adapters;
pub mod agent;
pub mod compact;
pub mod events;
pub mod model_guidance;
pub mod prompt;

pub use adapters::{
    ExtensionToolAdapter, McpTool, SkillTool, TOOL_SKILL, TOOL_WEB_FETCH, TOOL_WEB_SEARCH,
    WebFetchTool, WebSearch, WebSearchTool, register_extension_tools, register_mcp_tools,
    register_skill_tool, register_web_tools,
};
pub use agent::{
    Agent, AgentError, AgentOptions, ApprovalHandler, ApprovalRequest, EventHandler,
    MAX_TOOL_CALL_INDEX, StopReason, TurnResult,
};
pub use compact::{
    COMPACT_MIN_TOOL_CHARS, COMPACT_TAIL_MESSAGES, COMPACT_TRANSCRIPT_MESSAGE_CHARS,
    COMPACTION_SYSTEM_PROMPT, CompactResult, PRUNED_TOOL_OUTPUT_MARKER, cache_hit_rate,
    cheap_prune, estimate_tokens, format_transcript, prune_compacted_tool_outputs,
    safe_compact_keep_from, truncate_chars, usage_diff,
};
pub use events::{CompactInfo, Event, EventType};
pub use model_guidance::{
    DEEPSEEK_FLASH_PLAYBOOK, MODEL_GUIDANCE_SEPARATOR, effective_default_system_prompt,
    is_deepseek_flash, model_optimization_guidance,
};
pub use prompt::{
    SYSTEM_PROMPT, active_model_skill, active_model_skill_body, compose_user_message,
    default_system_prompt, environment_block, has_image_parts, load_skill, project_instructions,
    skill_index,
};
