//! Agent backends. A backend owns the model connection and the agent loop for one turn.
use crate::tools::ToolHost;
use crate::types::{EventTx, TurnRequest, TurnResult};
use async_trait::async_trait;
use std::sync::Arc;

pub mod bedrock;
#[cfg(test)]
mod bedrock_shapes;
pub mod claude;

#[async_trait]
pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    /// Capability flags (streaming, in-process tools, native resume, caching, ...).
    fn capabilities(&self) -> crate::usage::Capabilities {
        crate::usage::Capabilities::for_backend(self.name())
    }
    /// Run one turn to completion. Backends that execute tools in-process (Bedrock) MUST route
    /// every call through `tools.execute`, which applies the PreToolUse gate. Backends that
    /// delegate tool execution to an external runtime (claude) ignore `tools` for execution
    /// and enforce the gate via the `dev-team hook` PreToolUse hook instead.
    async fn run_turn(
        &self,
        req: TurnRequest,
        tools: Arc<dyn ToolHost>,
        events: EventTx,
    ) -> anyhow::Result<TurnResult>;
}

/// A turn that failed after producing some state worth keeping (assistant/tool messages whose
/// side effects already happened, or a backend session handle).
#[derive(Debug)]
pub struct TurnFailed {
    pub partial: TurnResult,
    pub message: String,
    pub kind: crate::ctl::ErrKind,
}

impl std::fmt::Display for TurnFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for TurnFailed {}

/// Message prefix of a model refusal (Bedrock `content_filtered` / `guardrail_intervened`).
pub const REFUSAL_PREFIX: &str = "model refused the request";

/// The model declined to answer.
#[derive(Debug)]
pub struct Refusal(pub String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{REFUSAL_PREFIX} (stop reason {})", self.0)
    }
}
impl std::error::Error for Refusal {}

/// True when `err` is (or wraps) a model refusal.
pub fn is_refusal(err: &anyhow::Error) -> bool {
    err.chain().any(|c| {
        c.downcast_ref::<Refusal>().is_some()
            || c.downcast_ref::<TurnFailed>()
                .map(|t| t.message.starts_with(REFUSAL_PREFIX))
                .unwrap_or(false)
    })
}

/// Stop reasons that mean the model (or a guardrail) declined.
pub fn is_refusal_stop(reason: &str) -> bool {
    matches!(
        reason,
        "content_filtered" | "guardrail_intervened" | "refusal"
    )
}

/// Wrap `err` with the partial result; plain `err` when there is nothing to preserve.
pub fn fail(partial: TurnResult, err: anyhow::Error) -> anyhow::Error {
    if partial.new_messages.is_empty() && partial.backend_session_id.is_none() {
        return err;
    }
    let kind = crate::ctl::classify(&err);
    anyhow::Error::new(TurnFailed {
        partial,
        message: format!("{err:#}"),
        kind,
    })
}
