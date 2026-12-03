//! Deterministic [`Provider`] for unit and integration tests.
//!
//! The mock replays either programmatic [`StreamEvent`] scripts or raw recorded
//! SSE fixtures, one per turn, and records every request together with its
//! canonical serialization.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::deepseek::SseParser;
use crate::serialize::marshal_canonical_request;
use crate::types::{
    ChatRequest, EventStream, ModelCapabilities, Provider, ProviderError, StreamEvent,
    default_model_capabilities,
};

#[derive(Default)]
struct MockState {
    scripts: VecDeque<Vec<StreamEvent>>,
    sse_scripts: VecDeque<String>,
    requests: Vec<ChatRequest>,
    request_bytes: Vec<Option<Vec<u8>>>,
    calls: usize,
}

/// A deterministic [`Provider`] for tests.
///
/// A turn is consumed from programmatic scripts first, then from raw SSE
/// fixtures. Assign scripts with [`MockProvider::queue_script`] or
/// [`MockProvider::queue_sse`]; every received request is recorded together
/// with its canonical serialization.
#[derive(Default)]
pub struct MockProvider {
    state: Mutex<MockState>,
}

impl std::fmt::Debug for MockProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        f.debug_struct("MockProvider")
            .field("calls", &state.calls)
            .field("queued_scripts", &state.scripts.len())
            .field("queued_sse_scripts", &state.sse_scripts.len())
            .finish_non_exhaustive()
    }
}

impl MockProvider {
    /// Returns an empty mock provider.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one programmatic turn. Passing no events queues an
    /// intentionally empty turn.
    pub fn queue_script<I>(&self, events: I)
    where
        I: IntoIterator<Item = StreamEvent>,
    {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.scripts.push_back(events.into_iter().collect());
    }

    /// Alias for [`MockProvider::queue_script`].
    pub fn add_script(&self, events: Vec<StreamEvent>) {
        self.queue_script(events);
    }

    /// Appends one raw SSE fixture turn.
    pub fn queue_sse(&self, fixture: impl Into<String>) {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.sse_scripts.push_back(fixture.into());
    }

    /// Alias for [`MockProvider::queue_sse`].
    pub fn add_sse(&self, fixture: impl Into<String>) {
        self.queue_sse(fixture);
    }

    /// Number of recorded [`Provider::stream`] calls.
    pub fn calls(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .calls
    }

    /// A copy of all recorded requests.
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .requests
            .clone()
    }

    /// A copy of all recorded canonical request bytes (`None` when
    /// serialization failed).
    pub fn request_bytes(&self) -> Vec<Option<Vec<u8>>> {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .request_bytes
            .clone()
    }

    /// The most recently received request.
    pub fn last_request(&self) -> Option<ChatRequest> {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .requests
            .last()
            .cloned()
    }

    /// The canonical bytes of the most recent request.
    pub fn last_request_bytes(&self) -> Option<Vec<u8>> {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .request_bytes
            .last()
            .cloned()
            .flatten()
    }

    /// Number of turns that have not been consumed yet.
    pub fn pending_turns(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.scripts.len() + state.sse_scripts.len()
    }
}

#[async_trait]
impl Provider for MockProvider {
    async fn stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, ProviderError> {
        let canonical = marshal_canonical_request(&req).ok();

        let (script, fixture, call) = {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.calls += 1;
            let call = state.calls;
            state.requests.push(req.clone());
            state.request_bytes.push(canonical);
            if let Some(script) = state.scripts.pop_front() {
                (Some(script), None, call)
            } else if let Some(fixture) = state.sse_scripts.pop_front() {
                (None, Some(fixture), call)
            } else {
                (None, None, call)
            }
        };

        let Some((script, fixture)) = script
            .map(|script| (script, None))
            .or_else(|| fixture.map(|fixture| (Vec::new(), Some(fixture))))
        else {
            return Err(ProviderError::NoScript { turn: call });
        };

        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            if cancel.is_cancelled() {
                let _ = tx.send(StreamEvent::Error(ProviderError::Cancelled)).await;
                return;
            }
            if let Some(fixture) = fixture {
                let mut parser = SseParser::new();
                for event in parser.feed(fixture.as_bytes()) {
                    if tx.send(event).await.is_err() {
                        return;
                    }
                }
                if parser.error().is_none() {
                    for event in parser.finish() {
                        if tx.send(event).await.is_err() {
                            return;
                        }
                    }
                }
                return;
            }
            for event in script {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = tx.send(StreamEvent::Error(ProviderError::Cancelled)).await;
                        return;
                    }
                    result = tx.send(event) => {
                        if result.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Ok(EventStream::new(rx))
    }

    fn model_info(&self, model: &str) -> ModelCapabilities {
        default_model_capabilities(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serialize::marshal_canonical_request;
    use crate::types::{Message, Role};

    async fn collect(mut stream: EventStream) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        while let Some(event) = stream.recv().await {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn records_and_replays_programmatic_scripts() {
        let mock = MockProvider::new();
        mock.queue_script([
            StreamEvent::ReasoningDelta("thinking".into()),
            StreamEvent::TextDelta("answer".into()),
            StreamEvent::Done {
                finish_reason: Some("stop".into()),
            },
        ]);
        let req = ChatRequest::new("deepseek-flash", vec![Message::user("hi")]);
        let events = collect(
            mock.stream(req.clone(), CancellationToken::new())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ReasoningDelta("thinking".into()),
                StreamEvent::TextDelta("answer".into()),
                StreamEvent::Done {
                    finish_reason: Some("stop".into())
                },
            ]
        );

        let want = marshal_canonical_request(&req).unwrap();
        let got = mock.last_request_bytes().expect("canonical bytes recorded");
        assert_eq!(got, want);
        assert_eq!(mock.last_request().unwrap().model, "deepseek-flash");
        assert_eq!(mock.calls(), 1);
        assert_eq!(mock.request_bytes().len(), 1);
        assert_eq!(mock.pending_turns(), 0);
        assert_eq!(mock.model_info("deepseek-flash").context_window, 1_000_000);
    }

    #[tokio::test]
    async fn replays_raw_sse_fixtures() {
        let mock = MockProvider::new();
        mock.queue_sse(concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"r\",\"content\":\"c\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        let events = collect(
            mock.stream(
                ChatRequest::new("deepseek-flash", vec![Message::user("hi")]),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(events.len(), 3);
        assert_eq!(events[0], StreamEvent::ReasoningDelta("r".into()));
        assert_eq!(events[1], StreamEvent::TextDelta("c".into()));
        assert_eq!(
            events[2],
            StreamEvent::Done {
                finish_reason: Some("stop".into())
            }
        );
        assert_eq!(mock.calls(), 1);
    }

    #[tokio::test]
    async fn scripts_are_consumed_in_order() {
        let mock = MockProvider::new();
        mock.queue_script([StreamEvent::TextDelta("first".into())]);
        mock.queue_script([StreamEvent::TextDelta("second".into())]);
        let req = ChatRequest::new("m", vec![Message::user("hi")]);

        let first = collect(
            mock.stream(req.clone(), CancellationToken::new())
                .await
                .unwrap(),
        )
        .await;
        let second = collect(
            mock.stream(req.clone(), CancellationToken::new())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(first, vec![StreamEvent::TextDelta("first".into())]);
        assert_eq!(second, vec![StreamEvent::TextDelta("second".into())]);
        assert_eq!(mock.requests().len(), 2);
    }

    #[tokio::test]
    async fn empty_script_is_a_valid_turn() {
        let mock = MockProvider::new();
        mock.queue_script(Vec::new());
        let events = collect(
            mock.stream(
                ChatRequest::new("m", vec![Message::user("hi")]),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert!(events.is_empty());
        assert_eq!(mock.calls(), 1);
    }

    #[tokio::test]
    async fn missing_script_is_an_error() {
        let mock = MockProvider::new();
        let error = mock
            .stream(
                ChatRequest::new("m", vec![Message::user("hi")]),
                CancellationToken::new(),
            )
            .await
            .expect_err("no script queued");
        assert_eq!(error, ProviderError::NoScript { turn: 1 });
        assert_eq!(mock.calls(), 1);
    }

    #[tokio::test]
    async fn cancellation_terminates_script_replay() {
        let mock = MockProvider::new();
        mock.queue_script([
            StreamEvent::TextDelta("one".into()),
            StreamEvent::TextDelta("two".into()),
            StreamEvent::Done {
                finish_reason: Some("stop".into()),
            },
        ]);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let events = collect(
            mock.stream(ChatRequest::new("m", vec![Message::user("hi")]), cancel)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events, vec![StreamEvent::Error(ProviderError::Cancelled)]);
    }

    #[tokio::test]
    async fn provider_trait_object_is_usable() {
        let mock = std::sync::Arc::new(MockProvider::new());
        mock.queue_script([StreamEvent::TextDelta("via trait object".into())]);
        let provider: std::sync::Arc<dyn Provider> = mock.clone();
        let events = collect(
            provider
                .stream(
                    ChatRequest::new("m", vec![Message::user("hi")]),
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            events,
            vec![StreamEvent::TextDelta("via trait object".into())]
        );
        assert_eq!(
            provider.model_info("deepseek-flash").context_window,
            1_000_000
        );
        assert_eq!(mock.calls(), 1);
    }

    #[test]
    fn model_info_matches_default_capabilities() {
        let mock = MockProvider::new();
        assert_eq!(
            mock.model_info("deepseek-v4-pro"),
            default_model_capabilities("deepseek-v4-pro")
        );
        assert_eq!(
            mock.model_info("anthropic/claude-3.5-sonnet")
                .context_window,
            200_000
        );
        let message = Message::new(Role::User, "x");
        assert_eq!(message.role, Role::User);
    }
}
