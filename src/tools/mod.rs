//! Tool execution contract + gate. Implementations live in submodules.
use crate::types::ToolSpec;
use async_trait::async_trait;
use serde_json::Value;

pub mod builtin;
pub mod gate;

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(c: impl Into<String>) -> Self {
        Self {
            content: c.into(),
            is_error: false,
        }
    }
    pub fn err(c: impl Into<String>) -> Self {
        Self {
            content: c.into(),
            is_error: true,
        }
    }
}

/// Executes tools by name. `execute` MUST apply the gate before running anything and return an
/// error `ToolOutput` (never panic / never Err for ordinary tool failures) when denied or failed.
#[async_trait]
pub trait ToolHost: Send + Sync {
    fn specs(&self) -> Vec<ToolSpec>;
    async fn execute(&self, name: &str, input: Value) -> ToolOutput;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(String),
    /// Needs interactive approval.
    Ask(String),
}

/// Asks a human (or policy) whether an `Ask` decision may proceed.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, tool: &str, input: &Value, reason: &str) -> bool;

    /// Like `approve`, but says how far the human's "yes" reaches. Default: a one-off.
    async fn approve_scoped(&self, tool: &str, input: &Value, reason: &str) -> Grant {
        if self.approve(tool, input, reason).await {
            Grant::Once
        } else {
            Grant::No
        }
    }

    /// Offer a human the chance to waive exactly one named deny rule (`rule_id`) for this call
    /// or this session. Non-interactive approvers keep the default: no override.
    async fn deny_override(
        &self,
        _tool: &str,
        _input: &Value,
        _rule_id: &str,
        _reason: &str,
    ) -> Override {
        Override::No
    }
}

/// How far an approval reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    No,
    /// This call only.
    Once,
    /// This exact command (by real argv) for the session.
    Exact,
    /// Commands sharing this program and subcommand for the session.
    Pattern,
    /// Every read-only command for the session.
    ReadOnly,
    /// Everything that would ask, for the session (never what is denied).
    Session,
    /// Persist for this MCP tool.
    Always,
}

/// Answer to a deny-override card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Override {
    No,
    Once,
    Session,
}
