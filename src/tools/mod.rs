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
}
