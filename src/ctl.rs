//! Turn control: typed error kinds, retry policy, model fallback chain, cancellation handle and
//! dangling tool_use repair. Shared by the engine and the backends.
use crate::types::{Block, Message, Role};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// Classification of a model/backend failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrKind {
    /// Rate limit (HTTP 429, ThrottlingException).
    Throttle,
    /// Provider capacity (HTTP 503/529, overloaded, ModelNotReady).
    Overload,
    /// Credentials/permission problem (401/403). Never retried by the backend (apart from one
    /// credential refresh) and never fallen back.
    Auth,
    /// Prompt exceeds the model context window.
    ContextOverflow,
    /// Request timed out or went idle.
    Timeout,
    /// The caller cancelled the turn.
    Cancelled,
    /// Other transient failure (5xx, dropped connection).
    Transient,
    /// Anything else (validation errors, parse errors). Not retryable.
    Other,
}

impl ErrKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrKind::Throttle => "throttle",
            ErrKind::Overload => "overload",
            ErrKind::Auth => "auth",
            ErrKind::ContextOverflow => "context-overflow",
            ErrKind::Timeout => "timeout",
            ErrKind::Cancelled => "cancelled",
            ErrKind::Transient => "transient",
            ErrKind::Other => "other",
        }
    }
    /// Worth retrying the same model after a backoff.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            ErrKind::Throttle | ErrKind::Overload | ErrKind::Timeout | ErrKind::Transient
        )
    }
    /// After the retry budget is spent, worth trying the next model in the fallback chain.
    pub fn fallback_eligible(self) -> bool {
        self.retryable()
    }
}

impl std::fmt::Display for ErrKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An error carrying its [`ErrKind`]. Display shows only the message.
#[derive(Debug, Clone)]
pub struct KindError {
    pub kind: ErrKind,
    pub message: String,
}
impl KindError {
    pub fn new(kind: ErrKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}
impl std::fmt::Display for KindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for KindError {}

/// Classify an HTTP status plus response body (status 0 = transport failure, body = its text).
pub fn classify_http(status: u16, body: &str) -> ErrKind {
    let b = body.to_lowercase();
    if b.contains("too long")
        || b.contains("context window")
        || b.contains("context length")
        || b.contains("exceeds the maximum")
        || b.contains("maximum context")
        || b.contains("prompt is too long")
        || b.contains("input is too long")
    {
        return ErrKind::ContextOverflow;
    }
    if status == 429
        || b.contains("throttling")
        || b.contains("too many requests")
        || b.contains("rate exceeded")
    {
        return ErrKind::Throttle;
    }
    if status == 529
        || status == 503
        || b.contains("overloaded")
        || b.contains("modelnotready")
        || b.contains("serviceunavailable")
        || b.contains("service unavailable")
    {
        return ErrKind::Overload;
    }
    if status == 401
        || status == 403
        || b.contains("expiredtoken")
        || b.contains("accessdenied")
        || b.contains("unrecognizedclient")
        || b.contains("security token")
    {
        return ErrKind::Auth;
    }
    if status == 408
        || status == 504
        || b.contains("timed out")
        || b.contains("timeout")
        || b.contains("modeltimeout")
    {
        return ErrKind::Timeout;
    }
    if status == 0 || status == 424 || (500..600).contains(&status) {
        return ErrKind::Transient;
    }
    ErrKind::Other
}

/// Classify any error: a typed [`KindError`] anywhere in the chain wins, then a typed turn
/// failure, otherwise the message text is inspected.
pub fn classify(err: &anyhow::Error) -> ErrKind {
    for cause in err.chain() {
        if let Some(k) = cause.downcast_ref::<KindError>() {
            return k.kind;
        }
        if let Some(be) = cause.downcast_ref::<crate::backend::bedrock::BedrockError>() {
            return classify_http(be.status, &be.body);
        }
        if let Some(tf) = cause.downcast_ref::<crate::backend::TurnFailed>() {
            return tf.kind;
        }
    }
    let text = format!("{err:#}");
    if text.to_lowercase().contains("cancelled") {
        return ErrKind::Cancelled;
    }
    match classify_http(0, &text) {
        // An unrecognised failure without any marker is not transient.
        ErrKind::Transient => ErrKind::Other,
        k => k,
    }
}

/// Backoff policy keyed on the error kind.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base: Duration,
    pub max_delay: Duration,
}

impl RetryPolicy {
    pub fn new(max_retries: u32, base: Duration) -> Self {
        Self {
            max_retries,
            base,
            max_delay: Duration::from_secs(60),
        }
    }
    /// Whether another attempt is allowed after `attempt` failed attempts (0-based count so far).
    pub fn should_retry(&self, kind: ErrKind, attempt: u32) -> bool {
        kind.retryable() && attempt < self.max_retries
    }
    /// Delay before the next attempt. A server `Retry-After` wins (capped). Throttle and
    /// overload back off twice as slowly as plain transient errors.
    pub fn delay(&self, kind: ErrKind, attempt: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(d) = retry_after {
            return d.min(self.max_delay);
        }
        let mult = match kind {
            ErrKind::Throttle | ErrKind::Overload => 2,
            _ => 1,
        };
        (self.base * mult)
            .saturating_mul(2u32.pow(attempt.min(6)))
            .min(self.max_delay)
    }
}

/// Ordered model candidates: the primary first, then configured fallbacks, deduplicated.
#[derive(Debug, Clone)]
pub struct FallbackChain {
    models: Vec<String>,
    active: usize,
}

impl FallbackChain {
    pub fn new(primary: &str, fallbacks: &[String]) -> Self {
        let mut seen = HashSet::new();
        let models: Vec<String> = std::iter::once(primary.to_string())
            .chain(fallbacks.iter().cloned())
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty() && seen.insert(m.clone()))
            .collect();
        Self { models, active: 0 }
    }
    pub fn active(&self) -> &str {
        &self.models[self.active]
    }
    pub fn primary(&self) -> &str {
        &self.models[0]
    }
    pub fn swapped(&self) -> bool {
        self.active > 0
    }
    /// Advance to the next candidate (sticky for the rest of the turn). Returns it.
    pub fn advance(&mut self) -> Option<&str> {
        if self.active + 1 < self.models.len() {
            self.active += 1;
            Some(&self.models[self.active])
        } else {
            None
        }
    }
    /// Models tried so far, for the exhaustion story.
    pub fn tried(&self) -> &[String] {
        &self.models[..=self.active]
    }
}

/// Cooperative cancellation handle. Cheap to clone; clones share state. `child()` tokens are
/// cancelled when their parent is.
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}
struct CancelInner {
    tx: watch::Sender<bool>,
    children: Mutex<Vec<CancelToken>>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}
impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CancelToken(cancelled={})", self.is_cancelled())
    }
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self {
            inner: Arc::new(CancelInner {
                tx,
                children: Mutex::new(Vec::new()),
            }),
        }
    }
    pub fn cancel(&self) {
        self.inner.tx.send_replace(true);
        let kids: Vec<CancelToken> = std::mem::take(&mut *self.inner.children.lock().unwrap());
        for k in kids {
            k.cancel();
        }
    }
    /// True when both handles share the same underlying token.
    pub fn ptr_eq(&self, other: &CancelToken) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
    pub fn is_cancelled(&self) -> bool {
        *self.inner.tx.borrow()
    }
    pub fn child(&self) -> CancelToken {
        let c = CancelToken::new();
        if self.is_cancelled() {
            c.cancel();
        } else {
            self.inner.children.lock().unwrap().push(c.clone());
            // Close the race where cancel() ran between the check and the push.
            if self.is_cancelled() {
                c.cancel();
            }
        }
        c
    }
    /// Resolves once cancelled (immediately if already).
    pub async fn cancelled(&self) {
        let mut rx = self.inner.tx.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }
    /// Run `fut`, aborting with a `Cancelled` error when the token fires first.
    pub async fn guard<T>(
        &self,
        fut: impl std::future::Future<Output = T>,
    ) -> Result<T, KindError> {
        tokio::select! {
            biased;
            _ = self.cancelled() => Err(KindError::new(ErrKind::Cancelled, "turn cancelled")),
            v = fut => Ok(v),
        }
    }
}

/// Per-turn control knobs carried on a `TurnRequest`.
#[derive(Debug, Clone, Default)]
pub struct TurnControl {
    pub cancel: CancelToken,
    /// Models tried, in order, after the request model exhausts its retry budget.
    pub fallback_models: Vec<String>,
    /// Abort a single model request (or a silent child process) after this much inactivity.
    pub idle_timeout: Option<Duration>,
    /// Messages injected into the running turn (steer); backends that loop drain it between
    /// tool rounds, the engine runs any leftovers as the next turn.
    pub steer: SteerBox,
    /// Requested reasoning effort (`low|medium|high|max|off`); overrides the backend's default.
    pub effort: Option<String>,
    /// Lazy tool loading (`[agent] tool_search`); `None` = advertise every tool.
    pub tool_search: Option<crate::tool_search::Settings>,
    /// Stop the turn once its spend reaches this many USD (`[agent] max_cost_usd`); `None` = off.
    pub max_cost_usd: Option<f64>,
    /// Loop behaviour from `[agent]`, resolved once per turn by the engine.
    pub loop_cfg: LoopCfg,
    /// Usage and loop iterations already spent by earlier attempts of this same turn (context
    /// overflow, refusal and empty-response retries), so the cost cap and `max_iterations` hold
    /// across retries instead of restarting at zero.
    pub spent_usage: crate::types::Usage,
    pub spent_iterations: u32,
    /// Summarizes old history when the loop's context passes `compact_at_pct`; `None` = stage 2 off.
    pub compactor: Option<crate::prune::Compactor>,
}

/// The `[agent]` settings the model loop reads: the meter, parallel read-only tools and the
/// prune/compact thresholds.
#[derive(Debug, Clone)]
pub struct LoopCfg {
    pub meter: bool,
    pub parallel_tools: bool,
    pub prune: crate::prune::Settings,
}

impl Default for LoopCfg {
    fn default() -> Self {
        Self::from_cfg(&crate::config::AgentCfg::default())
    }
}

impl LoopCfg {
    pub fn from_cfg(a: &crate::config::AgentCfg) -> Self {
        Self {
            meter: a.meter,
            parallel_tools: a.parallel_tools,
            prune: crate::prune::Settings::from_cfg(a),
        }
    }
}

/// Shared inbox of steering messages for one running turn.
#[derive(Debug, Clone, Default)]
pub struct SteerBox(Arc<Mutex<Vec<String>>>);

impl SteerBox {
    pub fn push(&self, text: impl Into<String>) {
        self.0.lock().unwrap().push(text.into());
    }
    pub fn drain(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub const CANCELLED_TOOL_RESULT: &str = "[cancelled: the turn was stopped before this tool ran]";

/// Ensure every assistant `ToolUse` has a matching `ToolResult` in the following user message,
/// adding synthetic error results (and a user message when none follows). Returns how many
/// results were synthesized.
pub fn repair_dangling(msgs: &mut Vec<Message>) -> usize {
    let mut added = 0;
    let mut i = 0;
    while i < msgs.len() {
        if msgs[i].role == Role::Assistant {
            let ids: Vec<String> = msgs[i]
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect();
            if !ids.is_empty() {
                let answered: HashSet<String> = match msgs.get(i + 1) {
                    Some(m) if m.role == Role::User => m
                        .content
                        .iter()
                        .filter_map(|b| match b {
                            Block::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                            _ => None,
                        })
                        .collect(),
                    _ => HashSet::new(),
                };
                let synth: Vec<Block> = ids
                    .into_iter()
                    .filter(|id| !answered.contains(id))
                    .map(|id| Block::ToolResult {
                        tool_use_id: id,
                        content: CANCELLED_TOOL_RESULT.into(),
                        is_error: true,
                    })
                    .collect();
                if !synth.is_empty() {
                    added += synth.len();
                    match msgs.get_mut(i + 1) {
                        Some(m) if m.role == Role::User => {
                            // Tool results must lead the user message.
                            let mut c = synth;
                            c.append(&mut m.content);
                            m.content = c;
                        }
                        _ => msgs.insert(
                            i + 1,
                            Message {
                                role: Role::User,
                                content: synth,
                            },
                        ),
                    }
                }
            }
        }
        i += 1;
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classify_statuses() {
        assert_eq!(classify_http(429, "{}"), ErrKind::Throttle);
        assert_eq!(
            classify_http(400, r#"{"__type":"ThrottlingException"}"#),
            ErrKind::Throttle
        );
        assert_eq!(classify_http(503, "x"), ErrKind::Overload);
        assert_eq!(classify_http(529, "x"), ErrKind::Overload);
        assert_eq!(
            classify_http(400, "ModelNotReadyException"),
            ErrKind::Overload
        );
        assert_eq!(classify_http(403, "AccessDeniedException"), ErrKind::Auth);
        assert_eq!(classify_http(401, ""), ErrKind::Auth);
        assert_eq!(
            classify_http(
                400,
                "ValidationException: Input is too long for requested model"
            ),
            ErrKind::ContextOverflow
        );
        assert_eq!(classify_http(408, ""), ErrKind::Timeout);
        assert_eq!(classify_http(0, "request timed out"), ErrKind::Timeout);
        assert_eq!(classify_http(0, "connection reset"), ErrKind::Transient);
        assert_eq!(classify_http(500, "boom"), ErrKind::Transient);
        assert_eq!(
            classify_http(400, "ValidationException bad"),
            ErrKind::Other
        );
        assert!(ErrKind::Throttle.fallback_eligible());
        assert!(!ErrKind::Auth.retryable());
        assert!(!ErrKind::ContextOverflow.fallback_eligible());
        assert!(!ErrKind::Cancelled.retryable());
    }

    #[test]
    fn classify_error_chain() {
        let e = anyhow::Error::new(KindError::new(ErrKind::Auth, "nope")).context("wrapped");
        assert_eq!(classify(&e), ErrKind::Auth);
        assert_eq!(
            classify(&anyhow::anyhow!("turn cancelled")),
            ErrKind::Cancelled
        );
        assert_eq!(classify(&anyhow::anyhow!("weird")), ErrKind::Other);
        assert_eq!(
            classify(&anyhow::anyhow!("Bedrock request timed out")),
            ErrKind::Timeout
        );
    }

    #[test]
    fn retry_policy() {
        let p = RetryPolicy::new(3, Duration::from_millis(100));
        assert!(p.should_retry(ErrKind::Throttle, 2));
        assert!(!p.should_retry(ErrKind::Throttle, 3));
        assert!(!p.should_retry(ErrKind::Auth, 0));
        assert!(!p.should_retry(ErrKind::ContextOverflow, 0));
        assert_eq!(
            p.delay(ErrKind::Transient, 1, None),
            Duration::from_millis(200)
        );
        assert_eq!(
            p.delay(ErrKind::Throttle, 1, None),
            Duration::from_millis(400)
        );
        assert_eq!(
            p.delay(ErrKind::Throttle, 0, Some(Duration::from_secs(500))),
            Duration::from_secs(60)
        );
        assert_eq!(
            p.delay(ErrKind::Transient, 20, None),
            Duration::from_millis(6400)
        );
    }

    #[test]
    fn fallback_chain_dedup_and_sticky() {
        let mut c = FallbackChain::new("a", &["a".into(), "b".into(), " ".into(), "c".into()]);
        assert_eq!(c.active(), "a");
        assert!(!c.swapped());
        assert_eq!(c.advance(), Some("b"));
        assert!(c.swapped());
        assert_eq!(c.advance(), Some("c"));
        assert_eq!(c.advance(), None);
        assert_eq!(c.active(), "c");
        assert_eq!(c.tried(), &["a", "b", "c"]);
        assert_eq!(c.primary(), "a");
    }

    #[tokio::test]
    async fn cancel_token_basics() {
        let t = CancelToken::new();
        let kid = t.child();
        assert!(!kid.is_cancelled());
        let t2 = t.clone();
        let h = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            t2.cancel();
        });
        kid.cancelled().await;
        h.await.unwrap();
        assert!(t.is_cancelled() && kid.is_cancelled());
        // Child of an already-cancelled token starts cancelled; guard reports Cancelled.
        let late = t.child();
        let r = late.guard(std::future::pending::<()>()).await;
        assert_eq!(r.unwrap_err().kind, ErrKind::Cancelled);
        let live = CancelToken::new();
        assert_eq!(live.guard(async { 5 }).await.unwrap(), 5);
    }

    #[test]
    fn repair_adds_missing_results() {
        let tu = |id: &str| Block::ToolUse {
            id: id.into(),
            name: "t".into(),
            input: json!({}),
        };
        let tr = |id: &str| Block::ToolResult {
            tool_use_id: id.into(),
            content: "ok".into(),
            is_error: false,
        };
        // No following message.
        let mut m = vec![
            Message::user_text("go"),
            Message {
                role: Role::Assistant,
                content: vec![tu("1"), tu("2")],
            },
        ];
        assert_eq!(repair_dangling(&mut m), 2);
        assert_eq!(m.len(), 3);
        assert!(matches!(
            &m[2].content[0],
            Block::ToolResult { is_error: true, .. }
        ));
        // Idempotent.
        assert_eq!(repair_dangling(&mut m), 0);
        // Partial results: only the missing one is added, leading the message.
        let mut m = vec![
            Message {
                role: Role::Assistant,
                content: vec![tu("1"), tu("2")],
            },
            Message {
                role: Role::User,
                content: vec![tr("1")],
            },
        ];
        assert_eq!(repair_dangling(&mut m), 1);
        assert_eq!(m.len(), 2);
        assert!(
            matches!(&m[1].content[0], Block::ToolResult { tool_use_id, .. } if tool_use_id == "2")
        );
        assert!(
            matches!(&m[1].content[1], Block::ToolResult { tool_use_id, .. } if tool_use_id == "1")
        );
        // Followed by plain user text: results lead the text.
        let mut m = vec![
            Message {
                role: Role::Assistant,
                content: vec![tu("9")],
            },
            Message::user_text("next"),
        ];
        assert_eq!(repair_dangling(&mut m), 1);
        assert!(matches!(&m[1].content[0], Block::ToolResult { .. }));
        assert!(matches!(&m[1].content[1], Block::Text { .. }));
    }
}
