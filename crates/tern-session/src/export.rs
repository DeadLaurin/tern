//! Markdown and HTML transcript exporters.
//!
//! Ported from Go's `internal/session/export.go`. Both exporters render the
//! replayed (post-compaction) transcript, tool calls, fenced reasoning, and
//! linked sub-agent transcripts. The HTML export is self-contained: the style
//! sheet is inlined and every dynamic value is escaped.

use std::fmt::Write as _;

use tern_provider::Message;

use crate::session::{SUB_MARKER, Session, SessionError, SessionMeta, SubagentLink};
use tern_provider::Usage;

/// View model shared by both exporters.
struct ExportData {
    meta: SessionMeta,
    name: String,
    messages: Vec<ExportMessage>,
    subagents: Vec<ExportSubagent>,
    total_usage: Usage,
    total_cost: f64,
    created_at: String,
}

struct ExportMessage {
    role: String,
    content: String,
    reasoning: String,
    tool_call_id: String,
    external: bool,
    tool_calls: Vec<ExportToolCall>,
}

struct ExportToolCall {
    id: String,
    name: String,
    arguments: String,
}

struct ExportSubagent {
    link: SubagentLink,
    meta: SessionMeta,
    messages: Vec<ExportMessage>,
    usage: Usage,
    cost_usd: f64,
}

impl Session {
    /// Renders a readable Markdown transcript, including tool calls, fenced
    /// reasoning and linked sub-agent transcripts.
    pub fn export_markdown(&self) -> Result<String, SessionError> {
        Ok(render_markdown(&self.export_data()?))
    }

    /// Renders a self-contained, escaped HTML transcript.
    ///
    /// Reasoning and sub-agent transcripts are collapsible `<details>`
    /// blocks.
    pub fn export_html(&self) -> Result<String, SessionError> {
        Ok(render_html(&self.export_data()?))
    }

    fn export_data(&self) -> Result<ExportData, SessionError> {
        let meta = self.meta().clone();
        let (messages, flags) = self.replay_messages_with_flags();
        let (total_usage, total_cost) = self.total_usage();
        let created_at = meta
            .created_at
            .map(|timestamp| timestamp.format("%Y-%m-%d %H:%M:%S %Z").to_string())
            .unwrap_or_default();

        let mut data = ExportData {
            name: self.name(),
            messages: to_export_messages(&messages, &flags),
            subagents: Vec::new(),
            total_usage,
            total_cost,
            created_at,
            meta,
        };

        let links = self.subagents();
        for child in self.list_children()? {
            let (child_messages, child_flags) = child.replay_messages_with_flags();
            let (child_usage, child_cost) = child.usage();
            let agent_id = child
                .id()
                .strip_prefix(&format!("{}{SUB_MARKER}", data.meta.id))
                .unwrap_or(child.id())
                .to_string();
            let mut link = links
                .iter()
                .find(|link| link.agent_id == agent_id)
                .cloned()
                .unwrap_or_default();
            if link.agent_id.is_empty() {
                link.agent_id = agent_id;
            }
            data.subagents.push(ExportSubagent {
                link,
                meta: child.meta().clone(),
                messages: to_export_messages(&child_messages, &child_flags),
                usage: child_usage,
                cost_usd: child_cost,
            });
        }
        Ok(data)
    }
}

fn to_export_messages(messages: &[Message], flags: &[bool]) -> Vec<ExportMessage> {
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| ExportMessage {
            role: message.role.as_str().to_string(),
            content: message_content(message),
            reasoning: message.reasoning_content.clone(),
            tool_call_id: message.tool_call_id.clone(),
            external: flags.get(index).copied().unwrap_or(false),
            tool_calls: message
                .tool_calls
                .iter()
                .map(|call| ExportToolCall {
                    id: call.id.clone(),
                    name: call.function.name.clone(),
                    arguments: call.function.arguments.clone(),
                })
                .collect(),
        })
        .collect()
}

/// Renders text plus any multimodal text parts.
fn message_content(message: &Message) -> String {
    if message.parts.is_empty() {
        return message.content.clone();
    }
    let mut parts = Vec::new();
    for part in &message.parts {
        if !part.text.is_empty() {
            parts.push(part.text.clone());
        } else if let Some(image) = &part.image_url
            && !image.url.is_empty()
        {
            parts.push(format!("[image]({})", image.url));
        }
    }
    parts.join("\n\n")
}

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

fn render_markdown(data: &ExportData) -> String {
    let mut out = String::new();
    let title = title_of(data);

    let _ = writeln!(out, "# {title}\n");
    let _ = writeln!(out, "- **Session:** `{}`", data.meta.id);
    if !data.meta.model.is_empty() {
        let _ = writeln!(out, "- **Model:** `{}`", data.meta.model);
    }
    if !data.meta.work_dir.is_empty() {
        let _ = writeln!(out, "- **Working directory:** `{}`", data.meta.work_dir);
    }
    if !data.meta.parent_session_id.is_empty() {
        let _ = writeln!(
            out,
            "- **Parent session:** `{}`",
            data.meta.parent_session_id
        );
    }
    if !data.meta.parent_tool_call_id.is_empty() {
        let _ = writeln!(
            out,
            "- **Parent tool call:** `{}`",
            data.meta.parent_tool_call_id
        );
    }
    if !data.meta.agent_type.is_empty() {
        let _ = writeln!(out, "- **Agent type:** `{}`", data.meta.agent_type);
    }
    if !data.created_at.is_empty() {
        let _ = writeln!(out, "- **Created:** {}", data.created_at);
    }
    let _ = writeln!(
        out,
        "- **Usage:** {} prompt / {} completion / {} total tokens ({:.6} USD)",
        data.total_usage.prompt_tokens,
        data.total_usage.completion_tokens,
        data.total_usage.total_tokens,
        data.total_cost
    );
    out.push('\n');

    if !data.meta.system_prompt.trim().is_empty() {
        out.push_str("## System prompt\n\n");
        out.push_str(&fence(&data.meta.system_prompt, "text"));
        out.push('\n');
    }

    out.push_str("## Transcript\n\n");
    for message in &data.messages {
        write_markdown_message(&mut out, message);
    }

    if !data.subagents.is_empty() {
        out.push_str("## Sub-agents\n\n");
        for subagent in &data.subagents {
            write_markdown_subagent(&mut out, subagent);
        }
    }
    out
}

fn write_markdown_message(out: &mut String, message: &ExportMessage) {
    let role = if message.role.is_empty() {
        "message"
    } else {
        &message.role
    };
    let mut chars = role.chars();
    let label = match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => role.to_string(),
    };
    let _ = write!(out, "### {label}");
    if message.external {
        out.push_str(" (external)");
    }
    out.push_str("\n\n");

    if !message.reasoning.trim().is_empty() {
        out.push_str("<details>\n<summary>Reasoning</summary>\n\n");
        out.push_str(&fence(&message.reasoning, "text"));
        out.push_str("\n</details>\n\n");
    }
    if !message.content.trim().is_empty() {
        out.push_str(&message.content);
        out.push_str("\n\n");
    }
    if !message.tool_call_id.is_empty() {
        let _ = writeln!(out, "_Tool call: `{}`_\n", message.tool_call_id);
    }
    for call in &message.tool_calls {
        let _ = write!(out, "**Tool call:** `{}`", call.name);
        if !call.id.is_empty() {
            let _ = write!(out, " (`{}`)", call.id);
        }
        out.push_str("\n\n");
        let arguments = if call.arguments.trim().is_empty() {
            "{}"
        } else {
            &call.arguments
        };
        out.push_str(&fence(arguments, "json"));
        out.push('\n');
    }
}

fn write_markdown_subagent(out: &mut String, subagent: &ExportSubagent) {
    let title = if subagent.link.description.is_empty() {
        &subagent.link.agent_id
    } else {
        &subagent.link.description
    };
    let _ = writeln!(
        out,
        "### Sub-agent `{}` — {}\n",
        subagent.link.agent_id, title
    );
    if !subagent.link.agent_type.is_empty() {
        let _ = writeln!(out, "- **Type:** `{}`", subagent.link.agent_type);
    }
    if !subagent.link.parent_tool_call_id.is_empty() {
        let _ = writeln!(
            out,
            "- **Parent tool call:** `{}`",
            subagent.link.parent_tool_call_id
        );
    }
    if !subagent.link.status.is_empty() {
        let _ = writeln!(out, "- **Status:** {}", subagent.link.status);
    }
    if subagent.link.duration_ms > 0 {
        let _ = writeln!(out, "- **Duration:** {} ms", subagent.link.duration_ms);
    }
    let _ = writeln!(
        out,
        "- **Usage:** {} total tokens ({:.6} USD)",
        subagent.usage.total_tokens, subagent.cost_usd
    );
    if !subagent.link.summary.is_empty() {
        let _ = writeln!(out, "- **Summary:** {}", subagent.link.summary);
    }
    out.push('\n');
    if !subagent.meta.system_prompt.trim().is_empty() {
        out.push_str("<details>\n<summary>System prompt</summary>\n\n");
        out.push_str(&fence(&subagent.meta.system_prompt, "text"));
        out.push_str("\n</details>\n\n");
    }
    for message in &subagent.messages {
        write_markdown_message(out, message);
    }
}

/// Wraps text in a fenced code block, extending the fence when the body itself
/// contains backticks.
fn fence(text: &str, language: &str) -> String {
    let mut marker = String::from("```");
    while text.contains(&marker) {
        marker.push('`');
    }
    format!("{marker}{language}\n{text}\n{marker}\n")
}

// ---------------------------------------------------------------------------
// HTML
// ---------------------------------------------------------------------------

fn title_of(data: &ExportData) -> &str {
    if data.name.is_empty() {
        &data.meta.id
    } else {
        &data.name
    }
}

fn render_html(data: &ExportData) -> String {
    let title = escape_html(title_of(data));
    let mut out = String::new();
    out.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    let _ = writeln!(out, "<title>{title}</title>");
    let _ = writeln!(out, "<style>{EXPORT_CSS}</style>");
    out.push_str("</head>\n<body>\n<main>\n");
    let _ = writeln!(out, "<h1>{title}</h1>");
    out.push_str("<dl class=\"meta\">\n");
    let _ = writeln!(
        out,
        "<dt>Session</dt><dd><code>{}</code></dd>",
        escape_html(&data.meta.id)
    );
    push_meta_row(&mut out, "Model", &data.meta.model);
    push_meta_row(&mut out, "Working directory", &data.meta.work_dir);
    push_meta_row(&mut out, "Parent session", &data.meta.parent_session_id);
    push_meta_row(&mut out, "Parent tool call", &data.meta.parent_tool_call_id);
    push_meta_row(&mut out, "Agent type", &data.meta.agent_type);
    if !data.created_at.is_empty() {
        let _ = writeln!(
            out,
            "<dt>Created</dt><dd>{}</dd>",
            escape_html(&data.created_at)
        );
    }
    let _ = writeln!(
        out,
        "<dt>Usage</dt><dd>{} prompt / {} completion / {} total tokens ({:.6} USD)</dd>",
        data.total_usage.prompt_tokens,
        data.total_usage.completion_tokens,
        data.total_usage.total_tokens,
        data.total_cost
    );
    out.push_str("</dl>\n");

    if !data.meta.system_prompt.is_empty() {
        out.push_str("<h2>System prompt</h2>\n");
        let _ = writeln!(
            out,
            "<pre><code>{}</code></pre>",
            escape_html(&data.meta.system_prompt)
        );
    }
    out.push_str("<h2>Transcript</h2>\n");
    for message in &data.messages {
        write_html_message(&mut out, message);
    }

    if !data.subagents.is_empty() {
        out.push_str("<h2>Sub-agents</h2>\n");
        for subagent in &data.subagents {
            write_html_subagent(&mut out, subagent);
        }
    }

    out.push_str("</main>\n</body>\n</html>\n");
    out
}

fn push_meta_row(out: &mut String, label: &str, value: &str) {
    if value.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "<dt>{}</dt><dd><code>{}</code></dd>",
        escape_html(label),
        escape_html(value)
    );
}

fn write_html_message(out: &mut String, message: &ExportMessage) {
    let role = escape_html(&message.role);
    let _ = writeln!(out, "<article class=\"msg {role}\">");
    let _ = write!(out, "<div class=\"role\">{role}");
    if message.external {
        out.push_str("<span class=\"external\">external</span>");
    }
    out.push_str("</div>\n");
    if !message.reasoning.is_empty() {
        let _ = writeln!(
            out,
            "<details><summary>Reasoning</summary><pre><code>{}</code></pre></details>",
            escape_html(&message.reasoning)
        );
    }
    if !message.content.is_empty() {
        let _ = writeln!(
            out,
            "<div class=\"content\">{}</div>",
            escape_html(&message.content)
        );
    }
    if !message.tool_call_id.is_empty() {
        let _ = writeln!(
            out,
            "<div class=\"toolcall\"><span class=\"name\">Tool result</span> <code>{}</code></div>",
            escape_html(&message.tool_call_id)
        );
    }
    for call in &message.tool_calls {
        let _ = write!(
            out,
            "<div class=\"toolcall\"><span class=\"name\">Tool call: {}</span>",
            escape_html(&call.name)
        );
        if !call.id.is_empty() {
            let _ = write!(out, " <code>{}</code>", escape_html(&call.id));
        }
        let _ = writeln!(
            out,
            "<pre><code>{}</code></pre></div>",
            escape_html(&call.arguments)
        );
    }
    out.push_str("</article>\n");
}

fn write_html_subagent(out: &mut String, subagent: &ExportSubagent) {
    out.push_str("<section class=\"subagent\">\n<details>\n<summary>Sub-agent ");
    let _ = write!(out, "<code>{}</code>", escape_html(&subagent.link.agent_id));
    if !subagent.link.description.is_empty() {
        let _ = write!(out, " — {}", escape_html(&subagent.link.description));
    }
    out.push_str("</summary>\n<dl class=\"meta\">\n");
    push_meta_row(out, "Type", &subagent.link.agent_type);
    push_meta_row(out, "Parent tool call", &subagent.link.parent_tool_call_id);
    if !subagent.link.status.is_empty() {
        let _ = writeln!(
            out,
            "<dt>Status</dt><dd>{}</dd>",
            escape_html(&subagent.link.status)
        );
    }
    if subagent.link.duration_ms > 0 {
        let _ = writeln!(
            out,
            "<dt>Duration</dt><dd>{} ms</dd>",
            subagent.link.duration_ms
        );
    }
    let _ = writeln!(
        out,
        "<dt>Usage</dt><dd>{} total tokens ({:.6} USD)</dd>",
        subagent.usage.total_tokens, subagent.cost_usd
    );
    if !subagent.link.summary.is_empty() {
        let _ = writeln!(
            out,
            "<dt>Summary</dt><dd>{}</dd>",
            escape_html(&subagent.link.summary)
        );
    }
    out.push_str("</dl>\n");
    if !subagent.meta.system_prompt.is_empty() {
        let _ = writeln!(
            out,
            "<details><summary>System prompt</summary><pre><code>{}</code></pre></details>",
            escape_html(&subagent.meta.system_prompt)
        );
    }
    for message in &subagent.messages {
        write_html_message(out, message);
    }
    out.push_str("</details>\n</section>\n");
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            '\0' => out.push('\u{FFFD}'),
            _ => out.push(character),
        }
    }
    out
}

const EXPORT_CSS: &str = r#"
:root { color-scheme: light dark; }
* { box-sizing: border-box; }
body { margin: 0; padding: 2rem 1rem; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif; line-height: 1.55; background: #0f1117; color: #e6e6e6; }
main { max-width: 860px; margin: 0 auto; }
h1 { font-size: 1.6rem; margin: 0 0 .25rem; }
h2 { font-size: 1.2rem; margin: 2rem 0 .75rem; border-bottom: 1px solid #333; padding-bottom: .3rem; }
h3 { font-size: 1rem; margin: 1.5rem 0 .5rem; color: #9ecbff; }
.meta { display: grid; grid-template-columns: max-content 1fr; gap: .2rem 1rem; margin: .75rem 0 1rem; font-size: .9rem; }
.meta dt { color: #888; }
.meta dd { margin: 0; }
.msg { border: 1px solid #2a2d36; border-radius: 8px; padding: .75rem 1rem; margin: .75rem 0; background: #161923; }
.msg.user { border-left: 3px solid #4c9aff; }
.msg.assistant { border-left: 3px solid #47c78a; }
.msg.tool { border-left: 3px solid #d4a24c; }
.msg.system { border-left: 3px solid #9b7bd4; }
.msg .role { font-size: .75rem; text-transform: uppercase; letter-spacing: .06em; color: #8b93a7; margin-bottom: .35rem; }
.external { display: inline-block; margin-left: .5rem; padding: .05rem .4rem; border-radius: 4px; background: #4a2f2f; color: #ffb4b4; font-size: .7rem; }
pre { background: #0b0d12; border: 1px solid #262a34; border-radius: 6px; padding: .7rem; overflow-x: auto; font-size: .85rem; white-space: pre-wrap; word-break: break-word; }
code { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; }
details { margin: .5rem 0; border: 1px dashed #333846; border-radius: 6px; padding: .4rem .6rem; }
summary { cursor: pointer; color: #9ecbff; font-size: .85rem; }
.toolcall { margin: .5rem 0; }
.toolcall .name { font-weight: 600; }
.subagent { border: 1px solid #2a2d36; border-radius: 8px; padding: .75rem 1rem; margin: 1rem 0; background: #12151d; }
.subagent > details { border: none; padding: 0; margin: 0; }
"#;

#[cfg(test)]
mod tests {
    use tern_provider::{Message, Usage};

    use crate::session::{ChildSpec, SessionMeta};
    use crate::test_util::{must_append, must_create, new_store, seed_conversation};

    use super::*;

    fn export_fixture() -> (tempfile::TempDir, crate::session::Session) {
        let (directory, store) = new_store();
        let session = must_create(
            &store,
            SessionMeta {
                name: "export me".to_string(),
                model: "deepseek-v4-pro".to_string(),
                work_dir: "/repo".to_string(),
                ..SessionMeta::default()
            },
        );
        seed_conversation(&session);
        session
            .append_usage(
                Usage {
                    prompt_tokens: 5,
                    completion_tokens: 3,
                    total_tokens: 8,
                    ..Usage::default()
                },
                0.001,
                "hash",
            )
            .expect("usage");
        let child = session
            .create_child(ChildSpec {
                parent_tool_call_id: "call_1".to_string(),
                agent_id: "agent-export".to_string(),
                agent_type: "explore".to_string(),
                description: "Child description".to_string(),
                system_prompt: "Child system prompt".to_string(),
                model: "deepseek-flash".to_string(),
            })
            .expect("child");
        must_append(&child, Message::user("child transcript body"));
        child
            .append_usage(
                Usage {
                    prompt_tokens: 2,
                    completion_tokens: 1,
                    total_tokens: 3,
                    ..Usage::default()
                },
                0.0005,
                "childhash",
            )
            .expect("child usage");
        (directory, session)
    }

    #[test]
    fn export_markdown_contains_transcript_and_subagents() {
        let (_dir, session) = export_fixture();
        let markdown = session.export_markdown().expect("markdown export");

        for needle in [
            "# export me",
            "I should list the files first.",
            "bash",
            "ls -la",
            "Sub-agents",
            "agent-export",
            "child transcript body",
            "<details>",
            "call_1",
            "Child system prompt",
        ] {
            assert!(
                markdown.contains(needle),
                "markdown missing {needle:?}\n{markdown}"
            );
        }
        // Tool call arguments are fenced as JSON.
        assert!(markdown.contains("```json\n{\"cmd\":\"ls -la\"}\n```"));
    }

    #[test]
    fn export_html_is_self_contained_and_escaped() {
        let (_dir, session) = export_fixture();
        let html = session.export_html().expect("html export");

        for needle in [
            "<!DOCTYPE html>",
            "<details>",
            "export me",
            "I should list the files first.",
            "agent-export",
            "child transcript body",
            "<style>",
        ] {
            assert!(html.contains(needle), "html missing {needle:?}");
        }
        assert!(
            !html.contains("<script>alert"),
            "html contains raw script tag"
        );
        assert!(
            html.contains("&lt;script&gt;"),
            "html did not escape tool output"
        );
    }

    #[test]
    fn export_escapes_html_content_and_meta() {
        let (_dir, store) = new_store();
        let session = must_create(
            &store,
            SessionMeta {
                name: "<b>unsafe</b> & \"quoted\"".to_string(),
                ..SessionMeta::default()
            },
        );
        must_append(&session, Message::user("<img src=x onerror=alert(1)>"));
        let html = session.export_html().expect("html export");

        let title = escape_html("<b>unsafe</b> & \"quoted\"");
        assert!(html.contains(&title));
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
        assert!(!html.contains("<img src=x"));
    }

    #[test]
    fn fence_extends_around_backticks() {
        let rendered = fence("a ``` inner", "text");
        assert!(rendered.starts_with("````text\n"));
        assert!(rendered.ends_with("\n````\n"));
    }
}
