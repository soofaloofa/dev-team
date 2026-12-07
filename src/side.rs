//! `/side` (alias `/btw`): an ephemeral, tool-less side question about the current session. The
//! parent transcript is read as a frozen snapshot; the question and answer are never persisted to
//! the session, memory or lessons.
use crate::engine::{render_transcript, Engine};
use crate::types::Message;
use anyhow::{bail, Result};
use std::path::Path;

/// Max bytes of a side question.
pub const MAX_QUESTION_BYTES: usize = 8 * 1024;
/// Max chars of parent transcript included as context.
const MAX_CONTEXT_CHARS: usize = 32_000;
/// Max chars kept of each snapshot line.
const MAX_LINE_CHARS: usize = 500;

pub const SIDE_BOUNDARY_PROMPT: &str = "You are answering a SIDE question, separate from the main conversation. \
The main conversation is shown only as a read-only snapshot for reference. You have no tools here: you \
cannot read files, run commands or change anything, and nothing you say is added to the main conversation. \
Answer briefly and directly from the snapshot and your own knowledge. If the question needs a lookup or a \
change, say so and point the person to the main chat for action. Do not claim to have done anything.";

/// Parse `/side <q>` or `/btw <q>`. Returns the command's question, `Some("")` when the question
/// is empty, `None` when the line is not a side command.
pub fn parse_command(line: &str) -> Option<String> {
    let t = line.trim();
    let rest = t.strip_prefix('/')?;
    let (cmd, arg) = rest
        .split_once(char::is_whitespace)
        .map(|(c, a)| (c, a.trim()))
        .unwrap_or((rest, ""));
    if cmd.eq_ignore_ascii_case("side") || cmd.eq_ignore_ascii_case("btw") {
        Some(arg.to_string())
    } else {
        None
    }
}

pub fn validate_question(q: &str) -> Result<&str> {
    let q = q.trim();
    if q.is_empty() {
        bail!("usage: /side <question>");
    }
    if q.len() > MAX_QUESTION_BYTES {
        bail!(
            "side question too long ({} bytes, max {MAX_QUESTION_BYTES})",
            q.len()
        );
    }
    Ok(q)
}

/// Side turns already answered for a session (in-process; nothing is persisted).
fn side_state(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<(String, String)>>> {
    type State = std::sync::Mutex<std::collections::HashMap<String, Vec<(String, String)>>>;
    static S: std::sync::OnceLock<State> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// Prior side turns of `session_id`, oldest first.
pub fn side_history(session_id: &str) -> Vec<(String, String)> {
    side_state()
        .lock()
        .unwrap()
        .get(session_id)
        .cloned()
        .unwrap_or_default()
}

/// Drop the side conversation (`/side close`). Returns how many turns were dropped.
pub fn close(session_id: &str) -> usize {
    side_state()
        .lock()
        .unwrap()
        .remove(session_id)
        .map(|v| v.len())
        .unwrap_or(0)
}

/// The full single-message prompt: frozen snapshot of the parent + the question.
pub fn build_prompt(history: &[Message], question: &str) -> String {
    build_prompt_with(history, &[], question)
}

/// Like [`build_prompt`], replaying earlier side turns so a follow-up sees the previous answer.
pub fn build_prompt_with(
    history: &[Message],
    prior: &[(String, String)],
    question: &str,
) -> String {
    let mut ctx: String = render_transcript(history)
        .lines()
        .map(|l| {
            if l.chars().count() > MAX_LINE_CHARS {
                format!("{}...", l.chars().take(MAX_LINE_CHARS).collect::<String>())
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let n = ctx.chars().count();
    if n > MAX_CONTEXT_CHARS {
        ctx = ctx.chars().skip(n - MAX_CONTEXT_CHARS).collect();
        ctx.insert_str(0, "[earlier context omitted]\n");
    }
    let side: String = prior
        .iter()
        .map(|(q, a)| format!("Earlier side question: {q}\nYour answer: {a}\n\n"))
        .collect();
    format!(
        "<main_conversation_snapshot>\n{}\n</main_conversation_snapshot>\n\n{side}{SIDE_BOUNDARY_PROMPT}\n\nSide question: {question}",
        ctx.trim_end()
    )
}

/// Answer a side question about `session_id`. Nothing is persisted.
pub async fn ask(eng: &Engine, session_id: &str, question: &str) -> Result<String> {
    let q = validate_question(question)?;
    let meta = eng.sessions().meta(session_id)?;
    let history = eng.sessions().load(session_id)?;
    let agent = eng.load_agent(&meta.cwd, &meta.agent).ok();
    let model = agent.and_then(|a| a.model);
    let prior = side_history(session_id);
    let prompt = build_prompt_with(&history, &prior, q);
    let a = crate::redact::redact(&run_side(eng, &meta.backend, &prompt, model, &meta.cwd).await?);
    let mut st = side_state().lock().unwrap();
    let v = st.entry(session_id.to_string()).or_default();
    v.push((q.to_string(), a.clone()));
    if v.len() > 20 {
        v.remove(0);
    }
    Ok(a)
}

async fn run_side(
    eng: &Engine,
    backend: &str,
    prompt: &str,
    model: Option<String>,
    cwd: &Path,
) -> Result<String> {
    let text = eng
        .complete(backend, SIDE_BOUNDARY_PROMPT, prompt, model, cwd)
        .await?;
    Ok(text.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        assert_eq!(parse_command("/side why?"), Some("why?".into()));
        assert_eq!(parse_command("  /btw   hi there "), Some("hi there".into()));
        assert_eq!(parse_command("/SIDE"), Some("".into()));
        assert_eq!(parse_command("/sidebar x"), None);
        assert_eq!(parse_command("side x"), None);
    }

    #[test]
    fn follow_up_replays_prior_side_turns_and_clips_lines() {
        let h = vec![Message::user_text("y".repeat(900))];
        let p = build_prompt_with(&h, &[("why?".into(), "because".into())], "and then?");
        assert!(p.contains("Earlier side question: why?") && p.contains("Your answer: because"));
        assert!(!p.contains(&"y".repeat(600)));
        assert_eq!(close("never-used"), 0);
    }

    #[test]
    fn validate() {
        assert!(validate_question("  ").is_err());
        assert!(validate_question(&"x".repeat(MAX_QUESTION_BYTES + 1)).is_err());
        assert_eq!(validate_question(" ok ").unwrap(), "ok");
    }

    #[test]
    fn prompt_includes_snapshot_and_bounds_it() {
        let h = vec![Message::user_text("alpha"), Message::assistant_text("beta")];
        let p = build_prompt(&h, "what next?");
        assert!(p.contains("USER: alpha") && p.contains("ASSISTANT: beta"));
        assert!(p.contains("Side question: what next?"));
        let big = vec![Message::user_text("x".repeat(450)); 200];
        let p = build_prompt(&big, "q");
        assert!(p.contains("[earlier context omitted]"));
        assert!(p.len() < MAX_CONTEXT_CHARS + 2_000);
    }
}
