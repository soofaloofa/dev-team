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
    /// Text the harness (never the user, a tool or the model) adds to a message: the per-iteration
    /// `[meter]` and notes such as the max_tokens continue request. Sent to the model as text but
    /// kept out of transcripts, summaries and compaction cut selection. A distinct variant, so
    /// user text that merely starts with `[meter]` is never mistaken for one.
    Harness {
        text: String,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

/// True for a harness-written block. Renderers, summarizers, lesson detection and the
/// compaction cut selection skip these.
pub fn is_harness_note(b: &Block) -> bool {
    matches!(b, Block::Harness { .. })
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
    /// Concatenated text blocks, without harness notes.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter(|b| !is_harness_note(b))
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
    /// Prompt-cache reads / writes, reported separately from `input_tokens` (not included in it).
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// Cost the backend itself reported (provider-reported); preferred over the price table.
    #[serde(default)]
    pub reported_cost_usd: Option<f64>,
    /// Prompt size (input + cache read + cache write) of the most recent request; unlike the
    /// summed fields above this is the live context size, used by the context meter.
    #[serde(default)]
    pub last_prompt_tokens: u64,
}

impl Usage {
    /// Prompt tokens of the latest request: the recorded one, else this usage's own prompt sum.
    pub fn prompt_tokens(&self) -> u64 {
        if self.last_prompt_tokens > 0 {
            self.last_prompt_tokens
        } else {
            self.input_tokens + self.cache_read_tokens + self.cache_write_tokens
        }
    }

    pub fn add(&mut self, o: &Usage) {
        let p = o.prompt_tokens();
        if p > 0 {
            self.last_prompt_tokens = p;
        }
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
        self.cache_read_tokens += o.cache_read_tokens;
        self.cache_write_tokens += o.cache_write_tokens;
        if let Some(c) = o.reported_cost_usd {
            *self.reported_cost_usd.get_or_insert(0.0) += c;
        }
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
    /// Reasoning / thinking text delta.
    Thinking(String),
    /// A streamed response failed mid-way: the `Text`/`Thinking` deltas sent since the last
    /// tool event are discarded and will be re-sent by a retry or fallback.
    Retract,
    /// Context-window meter: estimated tokens in the request vs. the model window.
    Context {
        used: u64,
        window: u64,
        pct: f64,
    },
    /// Per-turn stats (duration, tokens, cost), emitted once by the engine after the turn.
    Stats(crate::usage::TurnStats),
}

pub type EventTx = tokio::sync::mpsc::UnboundedSender<Event>;

/// One turn request: a backend runs the agent loop (model <-> tools) until the model stops.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// dev-team session id (stable across turns).
    pub session_id: String,
    pub system: String,
    /// Full history INCLUDING the new user message as the last entry.
    pub messages: Vec<Message>,
    pub model: Option<String>,
    pub cwd: PathBuf,
    /// Safety cap on model<->tool iterations within the turn.
    pub max_iterations: u32,
    /// Extra environment variables for backends that spawn a child process.
    pub env: Vec<(String, String)>,
    /// Cancellation handle, model fallback chain and idle timeout for this turn.
    pub ctl: crate::ctl::TurnControl,
}

#[derive(Debug, Clone, Default)]
pub struct TurnResult {
    /// Final assistant text.
    pub text: String,
    /// Messages produced this turn (assistant + tool results), to append to history..
    pub new_messages: Vec<Message>,
    pub usage: Usage,
    /// Why the model stopped: `end_turn`, `max_tokens`, `max_iterations`, `refusal`, ... None when
    /// the backend does not report one (treated as a normal end).
    pub stop_reason: Option<String>,
    /// Deferred tools loaded through `tool_search` so far (sorted); saved in the session meta.
    pub loaded_tools: Vec<String>,
    /// The whole history after the loop pruned or compacted it mid-turn (including this turn's
    /// messages). The engine saves it in place of appending `new_messages`.
    pub replace_history: Option<Vec<Message>>,
    /// Loop iterations used so far in the turn, counting those carried in by
    /// `TurnControl::spent_iterations` (so a retry continues the count).
    pub iterations: u32,
}

/// Everything the model saw of a request's prompt: the system block and the last user message
/// (which carries the per-turn `<context>` block).
#[cfg(test)]
pub fn prompt_seen(r: &crate::types::TurnRequest) -> String {
    format!(
        "{}\n{}",
        r.system,
        r.messages.last().map(|m| m.text()).unwrap_or_default()
    )
}
