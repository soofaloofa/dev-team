//! Shared wire types. Every module speaks these; do not add backend-specific fields here.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Block>,
}

impl Message {
    pub fn user_text(t: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![Block::Text { text: t.into() }],
        }
    }
    pub fn assistant_text(t: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![Block::Text { text: t.into() }],
        }
    }
    /// Concatenated text blocks.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| {
                if let Block::Text { text } = b {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object for the tool input.
    pub input_schema: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, o: &Usage) {
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
    }
}

/// Streaming events emitted by a backend during a turn (for CLI rendering / logging).
#[derive(Debug, Clone)]
pub enum Event {
    Text(String),
    ToolStart {
        id: String,
        name: String,
        input: Value,
    },
    ToolEnd {
        id: String,
        output: String,
        is_error: bool,
    },
    Usage(Usage),
    Notice(String),
}

pub type EventTx = tokio::sync::mpsc::UnboundedSender<Event>;

/// One turn request: a backend runs the agent loop (model <-> tools) until the model stops.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// dev-team session id (stable across turns).
    pub session_id: String,
    /// Backend-native session handle from a previous turn (e.g. claude `--resume` id), if any.
    pub backend_session_id: Option<String>,
    pub system: String,
    /// Full history INCLUDING the new user message as the last entry.
    pub messages: Vec<Message>,
    pub model: Option<String>,
    pub cwd: PathBuf,
    /// Safety cap on model<->tool iterations within the turn.
    pub max_iterations: u32,
    /// Extra environment variables for backends that spawn a child process (e.g. the approval
    /// mode and dev-team home for the claude PreToolUse hook).
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct TurnResult {
    /// Final assistant text.
    pub text: String,
    /// Messages produced this turn (assistant + tool results), to append to history. For
    /// backends that run tools themselves (claude) this is just the final assistant message.
    pub new_messages: Vec<Message>,
    pub usage: Usage,
    pub backend_session_id: Option<String>,
}
