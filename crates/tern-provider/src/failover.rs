//! Automatic account failover for subscription and API providers.
//!
//! A [`FailoverProvider`] wraps several providers (usually one per CLI/API
//! account) and transparently switches to the next account when the active
//! account reports a rate, usage or quota limit. Failed accounts are put on a
//! cooldown so subsequent turns skip them until the window resets.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::types::{
    ChatRequest, EventStream, ModelCapabilities, Provider, ProviderError, StreamEvent,
};

/// Phrases that indicate an account exhausted its rate, usage or quota budget.
const QUOTA_PHRASES: &[&str] = &[
    "rate limit",
    "rate_limit",
    "quota",
    "usage limit",
    "limit reached",
    "too many requests",
    "resource_exhausted",
    "insufficient_quota",
    "credit balance",
    "overloaded",
];

fn text_is_quota_limited(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    QUOTA_PHRASES.iter().any(|needle| lower.contains(needle))
}

/// Whether `err` means the active account hit a rate, usage or quota limit.
pub fn is_quota_or_rate_limit_error(err: &ProviderError) -> bool {
    match err {
        ProviderError::RateLimited { .. } => true,
        ProviderError::Api(err) => {
            err.status_code == 429 || err.status_code == 529 || text_is_quota_limited(&err.message)
        }
        ProviderError::Other(message) => text_is_quota_limited(message),
        _ => false,
    }
}

/// One account that can serve a request.
pub struct FailoverCandidate {
    pub account_id: String,
    pub label: String,
    pub provider: Arc<dyn Provider>,
    pub cooldown_until: Option<DateTime<Utc>>,
    pub cooldown_reason: String,
}

impl FailoverCandidate {
    /// Builds a candidate with no active cooldown.
    pub fn new(
        account_id: impl Into<String>,
        label: impl Into<String>,
        provider: Arc<dyn Provider>,
    ) -> Self {
        Self {
            account_id: account_id.into(),
            label: label.into(),
            provider,
            cooldown_until: None,
            cooldown_reason: String::new(),
        }
    }
}

/// Emitted whenever [`FailoverProvider`] switches accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverEvent {
    pub provider_name: String,
    pub from_account_id: String,
    pub from_label: String,
    pub to_account_id: String,
    pub to_label: String,
    pub reason: String,
    /// RFC3339 timestamp until which the failed account is skipped.
    pub cooldown_until: String,
}

/// Callback invoked after a failover switch.
pub type FailoverCallback = Arc<dyn Fn(&FailoverEvent) + Send + Sync>;

#[derive(Clone)]
struct CandidateSnapshot {
    account_id: String,
    label: String,
    provider: Arc<dyn Provider>,
}

/// A [`Provider`] that fails over between accounts on quota exhaustion.
pub struct FailoverProvider {
    provider_name: String,
    candidates: Arc<Mutex<Vec<FailoverCandidate>>>,
    active_index: Arc<AtomicUsize>,
    auto_failover: bool,
    default_cooldown: Duration,
    on_failover: Option<FailoverCallback>,
}

impl FailoverProvider {
    /// Builds a failover provider over `candidates`, starting at the first.
    pub fn new(provider_name: impl Into<String>, candidates: Vec<FailoverCandidate>) -> Self {
        Self {
            provider_name: provider_name.into(),
            candidates: Arc::new(Mutex::new(candidates)),
            active_index: Arc::new(AtomicUsize::new(0)),
            auto_failover: true,
            default_cooldown: Duration::from_secs(15 * 60),
            on_failover: None,
        }
    }

    /// Enables or disables automatic switching.
    pub fn with_auto_failover(mut self, auto_failover: bool) -> Self {
        self.auto_failover = auto_failover;
        self
    }

    /// Sets the cooldown applied when the provider reports no `retry_after`.
    pub fn with_default_cooldown(mut self, cooldown: Duration) -> Self {
        self.default_cooldown = cooldown;
        self
    }

    /// Registers a callback invoked on every account switch.
    pub fn with_on_failover(mut self, callback: FailoverCallback) -> Self {
        self.on_failover = Some(callback);
        self
    }

    /// Account id of the currently selected candidate.
    pub fn active_account_id(&self) -> Option<String> {
        let candidates = self.candidates.lock().ok()?;
        let index = self.active_index.load(Ordering::SeqCst);
        candidates.get(index).map(|c| c.account_id.clone())
    }

    /// Selects `account_id` as the active account. Returns `false` if unknown.
    pub fn select_account(&self, account_id: &str) -> bool {
        let Ok(candidates) = self.candidates.lock() else {
            return false;
        };
        let Some(index) = candidates
            .iter()
            .position(|candidate| candidate.account_id == account_id)
        else {
            return false;
        };
        self.active_index.store(index, Ordering::SeqCst);
        true
    }

    /// Clears the cooldown of `account_id`. Returns `false` if unknown.
    pub fn clear_cooldown(&self, account_id: &str) -> bool {
        let Ok(mut candidates) = self.candidates.lock() else {
            return false;
        };
        let Some(candidate) = candidates
            .iter_mut()
            .find(|candidate| candidate.account_id == account_id)
        else {
            return false;
        };
        candidate.cooldown_until = None;
        candidate.cooldown_reason.clear();
        true
    }

    fn snapshots(&self) -> Vec<CandidateSnapshot> {
        let Ok(candidates) = self.candidates.lock() else {
            return Vec::new();
        };
        candidates
            .iter()
            .map(|candidate| CandidateSnapshot {
                account_id: candidate.account_id.clone(),
                label: candidate.label.clone(),
                provider: candidate.provider.clone(),
            })
            .collect()
    }

    fn mark_cooldown(&self, account_id: &str, until: DateTime<Utc>, reason: &str) {
        let Ok(mut candidates) = self.candidates.lock() else {
            return;
        };
        if let Some(candidate) = candidates
            .iter_mut()
            .find(|candidate| candidate.account_id == account_id)
        {
            candidate.cooldown_until = Some(until);
            candidate.cooldown_reason = reason.to_string();
        }
    }

    fn emit_failover(&self, event: &FailoverEvent) {
        if let Some(callback) = &self.on_failover {
            callback(event);
        }
    }

    /// Builds the attempt order: active first, then the rest, skipping cooled
    /// accounts. If every account is cooling down, the one that expires first
    /// is tried.
    fn attempt_order(&self, active: usize, now: DateTime<Utc>) -> Vec<usize> {
        let Ok(candidates) = self.candidates.lock() else {
            return Vec::new();
        };
        let len = candidates.len();
        if len == 0 {
            return Vec::new();
        }
        let mut ready = Vec::with_capacity(len);
        let mut cooling = Vec::new();
        for offset in 0..len {
            let index = (active + offset) % len;
            match candidates[index].cooldown_until {
                Some(until) if until > now => cooling.push((until, index)),
                _ => ready.push(index),
            }
        }
        if ready.is_empty() {
            cooling.sort_by_key(|(until, _)| *until);
            cooling.into_iter().map(|(_, index)| index).collect()
        } else {
            ready
        }
    }

    fn cooldown_for(&self, err: &ProviderError) -> Duration {
        match err {
            ProviderError::RateLimited {
                retry_after: Some(delay),
                ..
            } => *delay,
            ProviderError::Api(api) => api.retry_after.unwrap_or(self.default_cooldown),
            _ => self.default_cooldown,
        }
    }

    /// Whether `err` may trigger a switch to another account.
    fn should_failover(&self, err: &ProviderError) -> bool {
        is_quota_or_rate_limit_error(err)
            && !matches!(err, ProviderError::Cancelled)
            && !err.is_context_too_long()
            && !err.is_unauthorized()
    }

    /// Marks `index` active unless another stream already advanced the
    /// selection. Returns whether the selection changed.
    fn promote_active(&self, expected: usize, index: usize) -> bool {
        loop {
            let current = self.active_index.load(Ordering::SeqCst);
            if current == index {
                return true;
            }
            if current != expected {
                return false;
            }
            if self
                .active_index
                .compare_exchange(current, index, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }
}

#[async_trait]
impl Provider for FailoverProvider {
    fn name(&self) -> &str {
        &self.provider_name
    }

    async fn stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        let active = self.active_index.load(Ordering::SeqCst);
        let order = self.attempt_order(active, Utc::now());
        if order.is_empty() {
            return Err(ProviderError::Other(format!(
                "no {} accounts are configured",
                self.provider_name
            )));
        }
        let snapshots = self.snapshots();

        for (position, index) in order.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let Some(candidate) = snapshots.get(*index) else {
                continue;
            };

            let mut stream = match candidate.provider.stream(req.clone(), cancel.clone()).await {
                Ok(stream) => stream,
                Err(err) => {
                    if !self.should_failover(&err) {
                        return Err(err);
                    }
                    if let Some(next) = self.maybe_failover(
                        &snapshots,
                        order.get(position + 1).copied(),
                        *index,
                        &err,
                    ) {
                        let _ = next;
                        continue;
                    }
                    return Err(err);
                }
            };

            // Peek the first event: CLI providers spawn a subprocess and
            // report quota exhaustion through the stream instead of the
            // initial result.
            let first = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                event = stream.recv() => event,
            };
            match first {
                None => {
                    self.promote_active(active, *index);
                    return Ok(stream);
                }
                Some(StreamEvent::Error(err)) if self.should_failover(&err) => {
                    if self
                        .maybe_failover(&snapshots, order.get(position + 1).copied(), *index, &err)
                        .is_some()
                    {
                        continue;
                    }
                    self.promote_active(active, *index);
                    return Ok(prepend_event(Some(StreamEvent::Error(err)), stream));
                }
                Some(event) => {
                    self.promote_active(active, *index);
                    return Ok(prepend_event(Some(event), stream));
                }
            }
        }

        Err(ProviderError::Other(format!(
            "all {} accounts are rate limited or unavailable",
            self.provider_name
        )))
    }

    fn model_info(&self, model: &str) -> ModelCapabilities {
        if let Ok(candidates) = self.candidates.lock()
            && let Some(candidate) = candidates.first()
        {
            return candidate.provider.model_info(model);
        }
        crate::types::default_model_capabilities(model)
    }
}

impl FailoverProvider {
    /// Records the cooldown and emits [`FailoverEvent`] when a switch is
    /// possible. Returns the next candidate index, or `None` when no switch
    /// happens.
    fn maybe_failover(
        &self,
        snapshots: &[CandidateSnapshot],
        next_index: Option<usize>,
        from_index: usize,
        err: &ProviderError,
    ) -> Option<usize> {
        if !self.auto_failover {
            return None;
        }
        let next_index = next_index?;
        let from = snapshots.get(from_index)?;
        let to = snapshots.get(next_index)?;
        let until = Utc::now()
            + chrono::Duration::from_std(self.cooldown_for(err)).unwrap_or_else(|_| {
                chrono::Duration::seconds(self.cooldown_for(err).as_secs() as i64)
            });
        let reason = err.to_string();
        self.mark_cooldown(&from.account_id, until, &reason);
        // Only switch when no concurrent stream already moved on. This keeps a
        // slow failure from racing the selection back onto a failed account.
        self.promote_active(from_index, next_index);
        let event = FailoverEvent {
            provider_name: self.provider_name.clone(),
            from_account_id: from.account_id.clone(),
            from_label: from.label.clone(),
            to_account_id: to.account_id.clone(),
            to_label: to.label.clone(),
            reason,
            cooldown_until: until.to_rfc3339(),
        };
        self.emit_failover(&event);
        Some(next_index)
    }
}

/// Returns a stream that yields `first` and then every remaining event.
fn prepend_event(first: Option<StreamEvent>, mut rest: EventStream) -> EventStream {
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        if let Some(event) = first
            && tx.send(event).await.is_err()
        {
            return;
        }
        while let Some(event) = rest.recv().await {
            if tx.send(event).await.is_err() {
                return;
            }
        }
    });
    EventStream::new(rx)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::types::{Message, Usage};

    /// Replays queued turns: either an immediate error or a list of events.
    struct ScriptedProvider {
        name: String,
        scripts: Mutex<VecDeque<Result<Vec<StreamEvent>, ProviderError>>>,
        calls: Arc<AtomicUsize>,
    }

    impl ScriptedProvider {
        fn new(
            name: &str,
            scripts: Vec<Result<Vec<StreamEvent>, ProviderError>>,
        ) -> (Arc<Self>, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Arc::new(Self {
                    name: name.to_string(),
                    scripts: Mutex::new(scripts.into()),
                    calls: calls.clone(),
                }),
                calls,
            )
        }
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            &self.name
        }

        async fn stream(
            &self,
            _req: ChatRequest,
            _cancel: CancellationToken,
        ) -> Result<EventStream, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let script = self
                .scripts
                .lock()
                .expect("scripts")
                .pop_front()
                .unwrap_or_else(|| Ok(vec![StreamEvent::done(None)]));
            match script {
                Err(err) => Err(err),
                Ok(events) => {
                    let (tx, rx) = mpsc::channel(events.len().max(1));
                    tokio::spawn(async move {
                        for event in events {
                            if tx.send(event).await.is_err() {
                                return;
                            }
                        }
                    });
                    Ok(EventStream::new(rx))
                }
            }
        }

        fn model_info(&self, model: &str) -> ModelCapabilities {
            crate::types::default_model_capabilities(model)
        }
    }

    fn request() -> ChatRequest {
        ChatRequest::new("test-model", vec![Message::user("hi")])
    }

    fn candidate(account_id: &str, provider: Arc<dyn Provider>) -> FailoverCandidate {
        FailoverCandidate::new(account_id, format!("label-{account_id}"), provider)
    }

    async fn collect(mut stream: EventStream) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        while let Some(event) = stream.recv().await {
            events.push(event);
        }
        events
    }

    #[test]
    fn detects_quota_and_rate_limit_errors() {
        assert!(is_quota_or_rate_limit_error(&ProviderError::RateLimited {
            message: "slow down".into(),
            retry_after: None,
        }));
        assert!(is_quota_or_rate_limit_error(&ProviderError::Api(
            crate::types::ApiError {
                status_code: 429,
                message: "nope".into(),
                error_type: String::new(),
                retryable: true,
                provider: String::new(),
                context_too_long: false,
                retry_after: None,
            }
        )));
        assert!(is_quota_or_rate_limit_error(&ProviderError::Api(
            crate::types::ApiError {
                status_code: 529,
                message: "nope".into(),
                error_type: String::new(),
                retryable: true,
                provider: String::new(),
                context_too_long: false,
                retry_after: None,
            }
        )));
        assert!(is_quota_or_rate_limit_error(&ProviderError::Api(
            crate::types::ApiError {
                status_code: 400,
                message: "insufficient_quota".into(),
                error_type: String::new(),
                retryable: false,
                provider: String::new(),
                context_too_long: false,
                retry_after: None,
            }
        )));
        assert!(is_quota_or_rate_limit_error(&ProviderError::Other(
            "Credit balance is too low".into()
        )));
        assert!(!is_quota_or_rate_limit_error(&ProviderError::Other(
            "not logged in".into()
        )));
        assert!(!is_quota_or_rate_limit_error(&ProviderError::Cancelled));
    }

    fn api_error(status_code: u16, message: &str) -> ProviderError {
        ProviderError::Api(crate::types::ApiError {
            status_code,
            message: message.into(),
            error_type: String::new(),
            retryable: false,
            provider: "anthropic".into(),
            context_too_long: false,
            retry_after: None,
        })
    }

    fn api_error_with(
        status_code: u16,
        message: &str,
        context_too_long: bool,
        retry_after: Option<Duration>,
    ) -> ProviderError {
        ProviderError::Api(crate::types::ApiError {
            status_code,
            message: message.into(),
            error_type: String::new(),
            retryable: false,
            provider: "anthropic".into(),
            context_too_long,
            retry_after,
        })
    }

    async fn assert_no_failover(err: ProviderError) {
        let (first, first_calls) = ScriptedProvider::new("first", vec![Err(err.clone())]);
        let (second, second_calls) = ScriptedProvider::new(
            "second",
            vec![Ok(vec![StreamEvent::TextDelta("should not run".into())])],
        );
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        let provider = FailoverProvider::new(
            "anthropic",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second as Arc<dyn Provider>),
            ],
        )
        .with_on_failover(Arc::new(move |event| {
            captured.lock().expect("events").push(event.clone());
        }));

        let got = provider
            .stream(request(), CancellationToken::new())
            .await
            .expect_err("must return the original error");
        assert_eq!(got, err);
        assert_eq!(first_calls.load(Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(Ordering::SeqCst), 0);
        assert_eq!(provider.active_account_id().as_deref(), Some("a"));
        assert!(events.lock().expect("events").is_empty());
        let candidates = provider.candidates.lock().expect("candidates");
        assert!(candidates[0].cooldown_until.is_none());
        assert!(candidates[0].cooldown_reason.is_empty());
    }

    #[tokio::test]
    async fn non_quota_errors_never_fail_over_or_cool_down() {
        // Unauthorized and bad-request responses must surface unchanged.
        assert_no_failover(api_error(401, "invalid api key")).await;
        assert_no_failover(api_error(400, "bad request")).await;
        assert_no_failover(ProviderError::Cancelled).await;
        // Even quota-looking text must not switch on auth or context errors.
        assert_no_failover(api_error(401, "rate limit exceeded")).await;
        assert_no_failover(api_error_with(400, "context length exceeded", true, None)).await;
        assert_no_failover(api_error_with(429, "rate limit", true, None)).await;
    }

    #[tokio::test]
    async fn api_retry_after_drives_cooldown() {
        let (first, _) = ScriptedProvider::new(
            "first",
            vec![Err(api_error_with(
                429,
                "rate limit",
                false,
                Some(Duration::from_secs(30)),
            ))],
        );
        let (second, _) = ScriptedProvider::new(
            "second",
            vec![Ok(vec![StreamEvent::TextDelta("ok".into())])],
        );
        let provider = FailoverProvider::new(
            "anthropic",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second as Arc<dyn Provider>),
            ],
        );
        let before = Utc::now();
        let stream = provider
            .stream(request(), CancellationToken::new())
            .await
            .expect("stream");
        let _ = collect(stream).await;
        let candidates = provider.candidates.lock().expect("candidates");
        let until = candidates[0].cooldown_until.expect("cooldown");
        let seconds = (until - before).num_seconds();
        assert!(
            (25..=35).contains(&seconds),
            "expected the 30s Retry-After cooldown, got {seconds}s"
        );
    }

    #[test]
    fn active_index_cas_does_not_race_backwards() {
        let provider = FailoverProvider::new("p", Vec::new());
        provider.active_index.store(1, Ordering::SeqCst);
        // A stale stream that failed account 0 must not move the selection
        // back after another stream already advanced it.
        assert!(!provider.promote_active(0, 0));
        assert_eq!(provider.active_index.load(Ordering::SeqCst), 1);
        // A stream that observed account 1 may still advance to 2.
        assert!(provider.promote_active(1, 2));
        assert_eq!(provider.active_index.load(Ordering::SeqCst), 2);
        // Re-promoting the same account is a no-op success.
        assert!(provider.promote_active(0, 2));
        assert_eq!(provider.active_index.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn fails_over_on_direct_error() {
        let (first, first_calls) = ScriptedProvider::new(
            "first",
            vec![Err(ProviderError::RateLimited {
                message: "usage limit reached".into(),
                retry_after: None,
            })],
        );
        let (second, second_calls) = ScriptedProvider::new(
            "second",
            vec![Ok(vec![StreamEvent::TextDelta("ok".into())])],
        );
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        let provider = FailoverProvider::new(
            "claude-code",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second as Arc<dyn Provider>),
            ],
        )
        .with_on_failover(Arc::new(move |event| {
            captured.lock().expect("events").push(event.clone());
        }));

        let stream = provider
            .stream(request(), CancellationToken::new())
            .await
            .expect("stream");
        let stream_events = collect(stream).await;
        assert_eq!(stream_events, vec![StreamEvent::TextDelta("ok".into())]);
        assert_eq!(first_calls.load(Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(Ordering::SeqCst), 1);
        assert_eq!(provider.active_account_id().as_deref(), Some("b"));
        let captured = events.lock().expect("events");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].from_account_id, "a");
        assert_eq!(captured[0].to_account_id, "b");
    }

    #[tokio::test]
    async fn stream_errors_do_not_fail_over_on_auth_failures() {
        let unauthorized = api_error(401, "invalid api key");
        let (first, _) = ScriptedProvider::new(
            "first",
            vec![Ok(vec![StreamEvent::Error(unauthorized.clone())])],
        );
        let (second, second_calls) = ScriptedProvider::new(
            "second",
            vec![Ok(vec![StreamEvent::TextDelta("should not run".into())])],
        );
        let provider = FailoverProvider::new(
            "anthropic",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second as Arc<dyn Provider>),
            ],
        );
        let events = collect(
            provider
                .stream(request(), CancellationToken::new())
                .await
                .expect("stream"),
        )
        .await;
        assert_eq!(events, vec![StreamEvent::Error(unauthorized)]);
        assert_eq!(second_calls.load(Ordering::SeqCst), 0);
        assert_eq!(provider.active_account_id().as_deref(), Some("a"));
        let candidates = provider.candidates.lock().expect("candidates");
        assert!(candidates[0].cooldown_until.is_none());
    }

    #[tokio::test]
    async fn fails_over_on_stream_first_error() {
        let (first, _) = ScriptedProvider::new(
            "first",
            vec![Ok(vec![StreamEvent::Error(ProviderError::RateLimited {
                message: "429 too many requests".into(),
                retry_after: None,
            })])],
        );
        let (second, _) = ScriptedProvider::new(
            "second",
            vec![
                Ok(vec![StreamEvent::TextDelta("hello".into())]),
                Ok(vec![StreamEvent::Usage(Usage::default())]),
            ],
        );
        let provider = FailoverProvider::new(
            "claude-code",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second as Arc<dyn Provider>),
            ],
        );
        let stream = provider
            .stream(request(), CancellationToken::new())
            .await
            .expect("stream");
        assert_eq!(
            collect(stream).await,
            vec![StreamEvent::TextDelta("hello".into())]
        );
        assert_eq!(provider.active_account_id().as_deref(), Some("b"));
    }

    #[tokio::test]
    async fn keeps_first_event_when_no_failover_is_needed() {
        let (first, _) = ScriptedProvider::new(
            "first",
            vec![Ok(vec![
                StreamEvent::TextDelta("one".into()),
                StreamEvent::TextDelta("two".into()),
            ])],
        );
        let provider = FailoverProvider::new("p", vec![candidate("a", first as Arc<dyn Provider>)]);
        let stream = provider
            .stream(request(), CancellationToken::new())
            .await
            .expect("stream");
        assert_eq!(
            collect(stream).await,
            vec![
                StreamEvent::TextDelta("one".into()),
                StreamEvent::TextDelta("two".into())
            ]
        );
    }

    #[tokio::test]
    async fn disabled_failover_returns_the_error() {
        let (first, _) = ScriptedProvider::new(
            "first",
            vec![Err(ProviderError::RateLimited {
                message: "quota".into(),
                retry_after: None,
            })],
        );
        let (second, second_calls) = ScriptedProvider::new("second", vec![]);
        let provider = FailoverProvider::new(
            "p",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second as Arc<dyn Provider>),
            ],
        )
        .with_auto_failover(false);
        let err = provider
            .stream(request(), CancellationToken::new())
            .await
            .expect_err("must fail");
        assert!(is_quota_or_rate_limit_error(&err));
        assert_eq!(second_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn skips_cooled_down_accounts() {
        let (first, first_calls) = ScriptedProvider::new(
            "first",
            vec![Err(ProviderError::RateLimited {
                message: "quota".into(),
                retry_after: Some(Duration::from_secs(60)),
            })],
        );
        let (second, _) = ScriptedProvider::new(
            "second",
            vec![
                Ok(vec![StreamEvent::TextDelta("b".into())]),
                Ok(vec![StreamEvent::TextDelta("b2".into())]),
            ],
        );
        let provider = FailoverProvider::new(
            "p",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second as Arc<dyn Provider>),
            ],
        );
        let first_turn = collect(
            provider
                .stream(request(), CancellationToken::new())
                .await
                .expect("stream"),
        )
        .await;
        assert_eq!(first_turn, vec![StreamEvent::TextDelta("b".into())]);
        assert_eq!(provider.active_account_id().as_deref(), Some("b"));
        assert!(!provider.clear_cooldown("missing"));

        // A second turn must not retry the cooling account.
        let second_turn = collect(
            provider
                .stream(request(), CancellationToken::new())
                .await
                .expect("stream"),
        )
        .await;
        assert_eq!(second_turn, vec![StreamEvent::TextDelta("b2".into())]);
        assert_eq!(first_calls.load(Ordering::SeqCst), 1);
        assert!(provider.clear_cooldown("a"));
    }

    #[tokio::test]
    async fn cancellation_stops_failover() {
        let (first, first_calls) = ScriptedProvider::new(
            "first",
            vec![Err(ProviderError::RateLimited {
                message: "quota".into(),
                retry_after: None,
            })],
        );
        let (second_provider, second_calls) = ScriptedProvider::new("second", vec![]);
        let provider = FailoverProvider::new(
            "p",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second_provider as Arc<dyn Provider>),
            ],
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = provider
            .stream(request(), cancel)
            .await
            .expect_err("must cancel");
        assert_eq!(err, ProviderError::Cancelled);
        assert_eq!(first_calls.load(Ordering::SeqCst), 0);
        assert_eq!(second_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn all_exhausted_returns_actionable_error() {
        let (first, _) = ScriptedProvider::new(
            "first",
            vec![Err(ProviderError::RateLimited {
                message: "quota".into(),
                retry_after: None,
            })],
        );
        let (second, _) = ScriptedProvider::new(
            "second",
            vec![
                Err(ProviderError::Other("usage limit reached".into())),
                Err(ProviderError::Other("429".into())),
            ],
        );
        let provider = FailoverProvider::new(
            "claude-code",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second as Arc<dyn Provider>),
            ],
        );
        let err = provider
            .stream(request(), CancellationToken::new())
            .await
            .expect_err("all accounts exhausted");
        assert!(err.to_string().contains("usage limit"), "{err}");
        assert_eq!(provider.active_account_id().as_deref(), Some("b"));
    }

    #[tokio::test]
    async fn all_cooling_tries_earliest_expiry() {
        let (first, _) =
            ScriptedProvider::new("first", vec![Ok(vec![StreamEvent::TextDelta("a".into())])]);
        let (second, _) =
            ScriptedProvider::new("second", vec![Ok(vec![StreamEvent::TextDelta("b".into())])]);
        let provider = FailoverProvider::new(
            "p",
            vec![
                candidate("a", first as Arc<dyn Provider>),
                candidate("b", second as Arc<dyn Provider>),
            ],
        );
        {
            let mut candidates = provider.candidates.lock().expect("candidates");
            candidates[0].cooldown_until = Some(Utc::now() + chrono::Duration::seconds(30));
            candidates[1].cooldown_until = Some(Utc::now() + chrono::Duration::seconds(10));
        }
        let events = collect(
            provider
                .stream(request(), CancellationToken::new())
                .await
                .expect("stream"),
        )
        .await;
        assert_eq!(events, vec![StreamEvent::TextDelta("b".into())]);
        assert!(provider.clear_cooldown("b"));
        assert_eq!(provider.active_account_id().as_deref(), Some("b"));
        assert!(provider.select_account("a"));
        assert_eq!(provider.active_account_id().as_deref(), Some("a"));
        assert!(!provider.select_account("missing"));
    }

    #[tokio::test]
    async fn no_candidates_errors() {
        let provider = FailoverProvider::new("empty", Vec::new());
        let err = provider
            .stream(request(), CancellationToken::new())
            .await
            .expect_err("must fail");
        assert!(err.to_string().contains("no empty accounts"));
        assert_eq!(provider.active_account_id(), None);
    }
}
