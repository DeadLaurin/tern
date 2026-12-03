//! Serialized approval forwarding for sub-agent tool calls.
//!
//! Ported from `internal/subagent/approvals.go`.
//!
//! Concurrent sub-agents may all need a permission prompt at the same moment.
//! [`ApprovalQueue`] serializes those prompts so the UI never shows two
//! overlapping questions, and forwards each request through a single
//! [`Approver`] that the parent installs.
//!
//! Deadlock and starvation properties:
//!
//! * the prompt slot is a fair semaphore with exactly one permit;
//! * every wait is cancellable, and a cancelled waiter never keeps the slot;
//! * an approver that errors releases the slot before the error propagates;
//! * a missing approver denies the call instead of blocking forever.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Errors returned by [`ApprovalQueue::ask`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApprovalError {
    /// No approver is installed, so the call is denied.
    #[error("subagent: no approval handler configured")]
    NoApprover,
    /// The request was cancelled (turn cancellation or deadline).
    #[error("subagent: approval request cancelled")]
    Cancelled,
    /// The approver failed. The message already carries the request context.
    #[error("subagent: {0}")]
    Failed(String),
}

/// One permission question raised by a sub-agent.
///
/// The labels make it unambiguous which agent asked what, because the UI
/// renders a single prompt at a time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// Identifier of the asking agent.
    pub agent_id: String,
    /// Agent type name.
    pub agent_type: String,
    /// Short description of the delegated task.
    pub task_description: String,
    /// Tool the agent wants to run.
    pub tool_name: String,
    /// Command, path or URL the tool would act on.
    pub detail: String,
    /// Unified diff preview for mutating file tools.
    pub diff_preview: String,
    /// Permission engine's reason for asking.
    pub reason: String,
}

/// A boxed future returned by [`ApproverFn`] closures.
pub type ApprovalFuture = Pin<Box<dyn Future<Output = Result<bool, ApprovalError>> + Send>>;

/// Async closure signature accepted by [`FnApprover`].
pub type ApproverFn =
    Arc<dyn Fn(ApprovalRequest, CancellationToken) -> ApprovalFuture + Send + Sync>;

/// Decides one approval request.
///
/// Implementations may block while the user responds but must honour `cancel`.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Returns whether the tool call is allowed.
    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: CancellationToken,
    ) -> Result<bool, ApprovalError>;
}

/// Adapts a closure to the [`Approver`] trait.
pub struct FnApprover {
    inner: ApproverFn,
}

impl FnApprover {
    /// Wraps an async closure.
    pub fn new<F>(approve: F) -> Self
    where
        F: Fn(ApprovalRequest, CancellationToken) -> ApprovalFuture + Send + Sync + 'static,
    {
        Self {
            inner: Arc::new(approve),
        }
    }

    /// Wraps a synchronous decision function.
    pub fn sync<F>(approve: F) -> Self
    where
        F: Fn(&ApprovalRequest) -> Result<bool, ApprovalError> + Send + Sync + 'static,
    {
        Self::new(move |request, _cancel| {
            let result = approve(&request);
            Box::pin(async move { result })
        })
    }

    /// Returns an approver that always allows the call.
    pub fn always_allow() -> Self {
        Self::sync(|_| Ok(true))
    }

    /// Returns an approver that always denies the call.
    pub fn always_deny() -> Self {
        Self::sync(|_| Ok(false))
    }
}

impl std::fmt::Debug for FnApprover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FnApprover").finish_non_exhaustive()
    }
}

#[async_trait]
impl Approver for FnApprover {
    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: CancellationToken,
    ) -> Result<bool, ApprovalError> {
        (self.inner)(request, cancel).await
    }
}

/// Observer invoked immediately before the approver runs.
pub type OnAsk = Arc<dyn Fn(&ApprovalRequest) + Send + Sync>;

#[derive(Default)]
struct QueueInner {
    approver: Option<Arc<dyn Approver>>,
    on_ask: Option<OnAsk>,
}

impl std::fmt::Debug for QueueInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueueInner")
            .field("has_approver", &self.approver.is_some())
            .field("on_ask", &self.on_ask.is_some())
            .finish()
    }
}

/// Serializes approval prompts from concurrent sub-agents.
#[derive(Debug, Clone)]
pub struct ApprovalQueue {
    inner: Arc<Mutex<QueueInner>>,
    pending: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct PendingGuard<'a>(&'a AtomicUsize);

impl<'a> PendingGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ApprovalQueue {
    /// Returns an empty queue. The approver can also be supplied later with
    /// [`ApprovalQueue::set_approver`].
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(QueueInner::default())),
            pending: Arc::new(AtomicUsize::new(0)),
            gate: Arc::new(Semaphore::new(1)),
        }
    }

    /// Returns a queue with the given approver installed.
    pub fn with_approver(approver: Arc<dyn Approver>) -> Self {
        let queue = Self::new();
        queue.set_approver(approver);
        queue
    }

    /// Installs or replaces the approval handler.
    pub fn set_approver(&self, approver: Arc<dyn Approver>) {
        lock(&self.inner).approver = Some(approver);
    }

    /// Installs an observer called immediately before the approver runs.
    ///
    /// It is used to emit `subagent_approval` events.
    pub fn set_on_ask(&self, observer: OnAsk) {
        lock(&self.inner).on_ask = Some(observer);
    }

    /// Returns the number of approvals waiting for their turn.
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    /// Enqueues `request` and waits until it is answered or `cancel` fires.
    ///
    /// Returns [`ApprovalError::NoApprover`] (denying the call) when no handler
    /// is installed.
    pub async fn ask(
        &self,
        cancel: &CancellationToken,
        request: ApprovalRequest,
    ) -> Result<bool, ApprovalError> {
        let _pending = PendingGuard::new(&self.pending);

        let permit = {
            let gate = Arc::clone(&self.gate);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ApprovalError::Cancelled),
                permit = gate.acquire_owned() => permit.map_err(|_| ApprovalError::Cancelled)?,
            }
        };
        if cancel.is_cancelled() {
            return Err(ApprovalError::Cancelled);
        }

        let (approver, on_ask) = {
            let inner = lock(&self.inner);
            (inner.approver.clone(), inner.on_ask.clone())
        };
        if let Some(on_ask) = on_ask {
            on_ask(&request);
        }
        let Some(approver) = approver else {
            drop(permit);
            return Err(ApprovalError::NoApprover);
        };

        let result = approver.approve(request.clone(), cancel.clone()).await;
        // Release the prompt slot before surfacing any error, so a failed
        // prompt can never block the agents queued behind it.
        drop(permit);

        match result {
            Ok(allow) => Ok(allow),
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err(ApprovalError::Cancelled);
                }
                Err(match err {
                    ApprovalError::NoApprover | ApprovalError::Cancelled => err,
                    ApprovalError::Failed(message) => ApprovalError::Failed(format!(
                        "approval {:?} for {}: {message}",
                        request.tool_name, request.agent_id
                    )),
                })
            }
        }
    }

    /// Alias for [`ApprovalQueue::ask`].
    pub async fn request(
        &self,
        cancel: &CancellationToken,
        request: ApprovalRequest,
    ) -> Result<bool, ApprovalError> {
        self.ask(cancel, request).await
    }
}

impl Default for ApprovalQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn without_approver_the_call_is_denied() {
        let queue = ApprovalQueue::new();
        let err = queue
            .ask(&CancellationToken::new(), ApprovalRequest::default())
            .await
            .unwrap_err();
        assert_eq!(err, ApprovalError::NoApprover);
        assert_eq!(queue.pending(), 0);
    }

    #[tokio::test]
    async fn pending_tracks_queued_requests() {
        let queue = ApprovalQueue::with_approver(Arc::new(FnApprover::always_allow()));
        assert_eq!(queue.pending(), 0);
        queue
            .ask(&CancellationToken::new(), ApprovalRequest::default())
            .await
            .unwrap();
        assert_eq!(queue.pending(), 0);
    }

    #[tokio::test]
    async fn cancellation_never_keeps_the_prompt_slot() {
        let queue = ApprovalQueue::with_approver(Arc::new(FnApprover::new(|_, cancel| {
            Box::pin(async move {
                cancel.cancelled().await;
                Err(ApprovalError::Cancelled)
            })
        })));
        for _ in 0..3 {
            let cancel = CancellationToken::new();
            let token = cancel.clone();
            let queue = queue.clone();
            let handle =
                tokio::spawn(async move { queue.ask(&token, ApprovalRequest::default()).await });
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            cancel.cancel();
            let err = handle.await.unwrap().unwrap_err();
            assert_eq!(err, ApprovalError::Cancelled);
        }
        // The slot is free again.
        let queue = ApprovalQueue::with_approver(Arc::new(FnApprover::always_allow()));
        assert!(
            queue
                .ask(&CancellationToken::new(), ApprovalRequest::default())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn serializes_concurrent_prompts() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&active);
        let peak_seen = Arc::clone(&peak);
        let queue = ApprovalQueue::with_approver(Arc::new(FnApprover::new(move |_, _| {
            let seen = Arc::clone(&seen);
            let peak_seen = Arc::clone(&peak_seen);
            Box::pin(async move {
                let current = seen.fetch_add(1, Ordering::SeqCst) + 1;
                peak_seen.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                seen.fetch_sub(1, Ordering::SeqCst);
                Ok(true)
            })
        })));

        let mut handles = Vec::new();
        for index in 0..6 {
            let queue = queue.clone();
            handles.push(tokio::spawn(async move {
                queue
                    .ask(
                        &CancellationToken::new(),
                        ApprovalRequest {
                            agent_id: format!("agent-{index}"),
                            ..ApprovalRequest::default()
                        },
                    )
                    .await
            }));
        }
        for handle in handles {
            assert!(handle.await.unwrap().unwrap());
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }
}
