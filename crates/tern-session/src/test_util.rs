//! Shared fixtures for the crate's test modules.

use std::time::Duration;

use tern_provider::{
    ChatRequest, ContentPart, Message, ToolCall, ToolDef, Usage, marshal_canonical_request,
};

use crate::session::{Session, SessionMeta, Store};

pub(crate) fn new_store() -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = Store::new(directory.path()).expect("store");
    (directory, store)
}

pub(crate) fn must_create(store: &Store, meta: SessionMeta) -> Session {
    store.create(meta).expect("create session")
}

pub(crate) fn must_append(session: &Session, message: Message) {
    session.append_message(message).expect("append message");
}

pub(crate) fn must_append_usage_with_duration(
    session: &Session,
    usage: Usage,
    cost: f64,
    duration: Duration,
) {
    session
        .append_usage_with_duration(usage, cost, "hash", duration)
        .expect("append usage");
}

pub(crate) fn test_tools() -> Vec<ToolDef> {
    vec![
        ToolDef::new(
            "read_file",
            "Read a file",
            serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            }),
        ),
        ToolDef::new(
            "bash",
            "Run a command",
            serde_json::json!({
                "type": "object",
                "properties": {"cmd": {"type": "string"}},
            }),
        ),
    ]
}

pub(crate) fn canonical_bytes(model: &str, messages: Vec<Message>, tools: Vec<ToolDef>) -> Vec<u8> {
    marshal_canonical_request(&ChatRequest {
        model: model.to_string(),
        messages,
        tools,
        ..ChatRequest::default()
    })
    .expect("canonical request")
}

pub(crate) fn seed_conversation(session: &Session) {
    must_append(
        session,
        Message::system("You are tern, a careful coding agent."),
    );
    must_append(
        session,
        Message::user("Please inspect the repository.").with_parts(vec![
            ContentPart::text("Please inspect the repository."),
            ContentPart::image_url("https://example.com/a.png").with_detail("low"),
        ]),
    );
    must_append(
        session,
        Message::assistant("")
            .with_reasoning("I should list the files first.")
            .with_tool_calls(vec![ToolCall::function(
                "call_1",
                "bash",
                r#"{"cmd":"ls -la"}"#,
            )]),
    );
    session
        .append_message_external(
            Message::tool("call_1", "<script>alert('x')</script> total 0"),
            true,
        )
        .expect("append external message");
    must_append(
        session,
        Message::assistant("The repository is empty.")
            .with_reasoning("Nothing to report beyond that."),
    );
}
