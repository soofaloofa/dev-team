//! Headless `claude -p` backend. Claude Code runs the agent loop and tools itself; we parse its
//! `--output-format stream-json` output into `Event`s and enforce the gate through a PreToolUse
//! hook that re-enters this binary (`dev-team hook pretooluse`).
use super::Backend;
use crate::ctl::{ErrKind, KindError};
use crate::tools::ToolHost;
use crate::types::{Event, EventTx, Message, Role, TurnRequest, TurnResult, Usage};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

pub struct ClaudeBackend {
    /// Path or name of the claude executable (overridable for tests).
    claude_bin: String,
    /// Extra raw args appended before the prompt (e.g. `--effort high`).
    extra: Vec<String>,
    /// Path of this executable, used in the hook command. None disables the hook.
    exe: Option<PathBuf>,
    mcp_config: Option<Value>,
    permission_mode: Option<String>,
}

impl ClaudeBackend {
    /// `claude_bin`: executable to spawn (`"claude"` normally). `extra`: additional CLI args.
    /// The hook defaults to the current executable (`std::env::current_exe`).
    pub fn new(claude_bin: impl Into<String>, extra: Vec<String>) -> Self {
        Self {
            claude_bin: claude_bin.into(),
            extra,
            exe: std::env::current_exe().ok(),
            mcp_config: None,
            permission_mode: None,
        }
    }
    /// Override the dev-team executable used in the PreToolUse hook (None = no hook).
    pub fn with_exe(mut self, exe: Option<PathBuf>) -> Self {
        self.exe = exe;
        self
    }
    /// MCP config JSON (`{"mcpServers": {...}}`) passed via `--mcp-config` with `--strict-mcp-config`.
    pub fn with_mcp_config(mut self, cfg: Value) -> Self {
        self.mcp_config = Some(cfg);
        self
    }
    /// Convenience: `{"mcpServers":{"dev-team":{"command":exe,"args":["mcp"]}}}`.
    pub fn with_crew_mcp(self, exe: &str) -> Self {
        self.with_mcp_config(mcp_config_for(exe))
    }
    pub fn with_permission_mode(mut self, mode: impl Into<String>) -> Self {
        self.permission_mode = Some(mode.into());
        self
    }

    /// Build the argument vector (excluding the program). The prompt is sent on stdin.
    pub fn build_args(&self, req: &TurnRequest) -> Vec<String> {
        let mut a: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Some(id) = &req.backend_session_id {
            a.push("--resume".into());
            a.push(id.clone());
        }
        if !req.system.trim().is_empty() {
            a.push("--append-system-prompt".into());
            a.push(req.system.clone());
        }
        if let Some(m) = &req.model {
            a.push("--model".into());
            a.push(m.clone());
        }
        if let Some(pm) = &self.permission_mode {
            a.push("--permission-mode".into());
            a.push(pm.clone());
        }
        if let Some(exe) = &self.exe {
            a.push("--settings".into());
            a.push(hook_settings(&exe.to_string_lossy()).to_string());
        }
        // Configured MCP client servers (filtered for this surface by the engine) ride in req.env.
        let user_servers: Option<serde_json::Map<String, Value>> = req
            .env
            .iter()
            .find(|(k, _)| k == crate::mcp_client::ENV_SERVERS)
            .and_then(|(_, v)| serde_json::from_str(v).ok());
        if self.mcp_config.is_some() || user_servers.is_some() {
            let mut cfg = self
                .mcp_config
                .clone()
                .unwrap_or_else(|| json!({"mcpServers": {}}));
            if let (Some(extra), Some(m)) = (user_servers, cfg["mcpServers"].as_object_mut()) {
                for (k, v) in extra {
                    m.entry(k).or_insert(v); // the crew server keeps its name
                }
            }
            // The crew server is session-bound: it builds the same tool set a Bedrock turn gets.
            if let Some(srv) = cfg["mcpServers"]["dev-team"].as_object_mut() {
                let mut env = serde_json::Map::new();
                env.insert("DEV_TEAM_SESSION".into(), json!(req.session_id));
                for (k, v) in &req.env {
                    if k.starts_with("DEV_TEAM_") && k != crate::mcp_client::ENV_SERVERS {
                        env.insert(k.clone(), json!(v));
                    }
                }
                srv.insert("env".into(), Value::Object(env));
            }
            a.push("--mcp-config".into());
            a.push(cfg.to_string());
            a.push("--strict-mcp-config".into());
        }
        if req.max_iterations > 0 {
            a.push("--max-turns".into());
            a.push(req.max_iterations.to_string());
        }
        a.extend(self.extra.iter().cloned());
        a
    }
}

pub fn mcp_config_for(exe: &str) -> Value {
    json!({"mcpServers": {"dev-team": {"command": exe, "args": ["mcp"]}}})
}

/// Claude Code settings JSON registering the PreToolUse hook for all tools.
pub fn hook_settings(exe: &str) -> Value {
    json!({
        "hooks": {
            "PreToolUse": [{
                "matcher": "*",
                "hooks": [{"type": "command", "command": format!("{} hook pretooluse", shell_quote(exe))}]
            }]
        }
    })
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Prompt text sent on stdin: the latest user message; when starting without a resume handle and
/// prior history exists, prior turns are prepended as context.
pub fn build_prompt(req: &TurnRequest) -> String {
    let last = req.messages.last().map(|m| m.text()).unwrap_or_default();
    if req.backend_session_id.is_some() || req.messages.len() < 2 {
        return last;
    }
    let mut ctx = String::from("<conversation_so_far>\n");
    for m in &req.messages[..req.messages.len() - 1] {
        let t = m.text();
        if t.trim().is_empty() {
            continue;
        }
        let who = if m.role == Role::User {
            "user"
        } else {
            "assistant"
        };
        ctx.push_str(&format!("[{who}]\n{t}\n\n"));
    }
    ctx.push_str("</conversation_so_far>\n\n");
    ctx.push_str(&last);
    ctx
}

#[derive(Debug, Default)]
pub struct StreamState {
    pub session_id: Option<String>,
    pub assistant_text: String,
    pub result_text: Option<String>,
    pub is_error: bool,
    pub error_detail: Option<String>,
    pub usage: Usage,
    pub saw_result: bool,
}

fn usage_from(v: &Value) -> Usage {
    let g = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input_tokens: g("input_tokens"),
        output_tokens: g("output_tokens"),
        cache_read_tokens: g("cache_read_input_tokens"),
        cache_write_tokens: g("cache_creation_input_tokens"),
        reported_cost_usd: None,
        last_prompt_tokens: 0,
    }
}

fn tool_result_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Parse one stream-json line, updating `st` and returning the events it produced.
/// Unparseable / unknown lines yield no events.
pub fn parse_line(line: &str, st: &mut StreamState) -> Vec<Event> {
    let mut out = Vec::new();
    let line = line.trim();
    if line.is_empty() {
        return out;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return out;
    };
    if let Some(id) = v.get("session_id").and_then(Value::as_str) {
        if !id.is_empty() {
            st.session_id = Some(id.to_string());
        }
    }
    match v.get("type").and_then(Value::as_str) {
        Some("assistant") => {
            // Subagent traffic carries parent_tool_use_id; skip it for the main transcript.
            if v.get("parent_tool_use_id")
                .map(|p| !p.is_null())
                .unwrap_or(false)
            {
                return out;
            }
            let blocks = v
                .pointer("/message/content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut sep_done = false;
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let t = b.get("text").and_then(Value::as_str).unwrap_or("");
                        if !t.is_empty() {
                            // Separate text from successive assistant messages.
                            if !sep_done
                                && !st.assistant_text.is_empty()
                                && !st.assistant_text.ends_with('\n')
                            {
                                st.assistant_text.push_str("\n\n");
                                out.push(Event::Text("\n\n".to_string()));
                            }
                            sep_done = true;
                            st.assistant_text.push_str(t);
                            out.push(Event::Text(t.to_string()));
                        }
                    }
                    Some("tool_use") => out.push(Event::ToolStart {
                        id: b.get("id").and_then(Value::as_str).unwrap_or("").into(),
                        name: b.get("name").and_then(Value::as_str).unwrap_or("").into(),
                        input: b.get("input").cloned().unwrap_or(Value::Null),
                    }),
                    _ => {}
                }
            }
        }
        Some("user") => {
            // Results of subagent tool calls have no matching ToolStart on the main transcript.
            if v.get("parent_tool_use_id")
                .map(|p| !p.is_null())
                .unwrap_or(false)
            {
                return out;
            }
            if let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                        out.push(Event::ToolEnd {
                            id: b
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .into(),
                            output: tool_result_text(b.get("content").unwrap_or(&Value::Null)),
                            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                        });
                    }
                }
            }
        }
        Some("result") => {
            st.saw_result = true;
            st.is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false)
                || v.get("subtype")
                    .and_then(Value::as_str)
                    .map(|s| s.starts_with("error"))
                    .unwrap_or(false);
            if let Some(r) = v.get("result").and_then(Value::as_str) {
                st.result_text = Some(r.to_string());
            }
            if st.is_error {
                st.error_detail = Some(
                    v.get("result")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .or_else(|| v.get("subtype").and_then(Value::as_str).map(String::from))
                        .unwrap_or_else(|| "claude reported an error".into()),
                );
            }
            if let Some(u) = v.get("usage") {
                st.usage = usage_from(u);
            }
            if let Some(c) = v
                .get("total_cost_usd")
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c >= 0.0)
            {
                st.usage.reported_cost_usd = Some(c);
            }
        }
        _ => {}
    }
    out
}

#[async_trait]
impl Backend for ClaudeBackend {
    fn name(&self) -> &'static str {
        "claude"
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        _tools: Arc<dyn ToolHost>,
        events: EventTx,
    ) -> Result<TurnResult> {
        let args = self.build_args(&req);
        let prompt = build_prompt(&req);
        let mut cmd = Command::new(&self.claude_bin);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .args(&args)
            .current_dir(&req.cwd)
            .envs(
                req.env
                    .iter()
                    .filter(|(k, _)| k != crate::mcp_client::ENV_SERVERS)
                    .map(|(k, v)| (k, v)),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn `{}` (is Claude Code installed?)",
                    self.claude_bin
                )
            })?;

        // The child leads its own group: the guard kills it and anything it spawned if this turn
        // is dropped or aborted.
        let mut pg = crate::runtime::ProcGuard::register(
            child.id(),
            Some(req.session_id.as_str()),
            &self.claude_bin,
        );
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let writer = tokio::spawn(async move {
            let _ = stdin.write_all(prompt.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
        let mut stderr = child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;
        let err_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s).await;
            s
        });

        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let mut lines = BufReader::new(stdout).lines();
        let mut st = StreamState {
            session_id: req.backend_session_id.clone(),
            ..Default::default()
        };
        // Stop reason when the turn is aborted from outside: cancelled, or no output for
        // `idle_timeout`. The child is killed (kill_on_drop also covers early returns).
        let mut aborted: Option<ErrKind> = None;
        loop {
            let next = async {
                match req.ctl.idle_timeout {
                    Some(d) => tokio::time::timeout(d, lines.next_line()).await.ok(),
                    None => Some(lines.next_line().await),
                }
            };
            let line = tokio::select! {
                biased;
                _ = req.ctl.cancel.cancelled() => { aborted = Some(ErrKind::Cancelled); break; }
                r = next => match r {
                    None => { aborted = Some(ErrKind::Timeout); break; }
                    Some(r) => r?,
                },
            };
            let Some(line) = line else { break };
            for ev in parse_line(&line, &mut st) {
                let _ = events.send(ev);
            }
        }
        if let Some(kind) = aborted {
            if let Some(p) = child.id() {
                crate::runtime::terminate_group(p, std::time::Duration::from_millis(500)).await;
            }
            let _ = child.kill().await;
            writer.abort();
            err_task.abort();
            let partial = TurnResult {
                new_messages: if st.assistant_text.trim().is_empty() {
                    vec![]
                } else {
                    vec![Message::assistant_text(st.assistant_text.clone())]
                },
                text: st.assistant_text.clone(),
                usage: st.usage.clone(),
                backend_session_id: st.session_id.clone(),
                ..Default::default()
            };
            let msg = match kind {
                ErrKind::Cancelled => "turn cancelled".to_string(),
                _ => format!(
                    "claude produced no output for {}s (idle timeout)",
                    req.ctl.idle_timeout.map(|d| d.as_secs()).unwrap_or(0)
                ),
            };
            return Err(super::fail(partial, KindError::new(kind, msg).into()));
        }
        let status = child.wait().await?;
        let _ = writer.await;
        pg.disarm();
        let stderr_text = err_task.await.unwrap_or_default();

        if st.is_error {
            let partial = TurnResult {
                new_messages: if st.assistant_text.trim().is_empty() {
                    vec![]
                } else {
                    vec![Message::assistant_text(st.assistant_text.clone())]
                },
                text: st.assistant_text.clone(),
                usage: st.usage.clone(),
                backend_session_id: st.session_id.clone(),
                ..Default::default()
            };
            return Err(super::fail(
                partial,
                anyhow!("claude error: {}", st.error_detail.unwrap_or_default()),
            ));
        }
        if !st.saw_result && !status.success() {
            bail!("claude exited with {status}: {}", stderr_text.trim());
        }
        if !st.saw_result && st.assistant_text.is_empty() {
            bail!(
                "claude produced no output (exit {status}): {}",
                stderr_text.trim()
            );
        }
        let text = st
            .result_text
            .clone()
            .unwrap_or_else(|| st.assistant_text.clone());
        let _ = events.send(Event::Usage(st.usage.clone()));
        Ok(TurnResult {
            new_messages: vec![Message::assistant_text(text.clone())],
            text,
            usage: st.usage,
            backend_session_id: st.session_id,
            stop_reason: Some("end_turn".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reported_cost_is_captured_and_preferred() {
        let mut st = StreamState::default();
        parse_line(
            r#"{"type":"result","subtype":"success","result":"x","total_cost_usd":0.0421,"usage":{"input_tokens":1,"output_tokens":2}}"#,
            &mut st,
        );
        assert_eq!(st.usage.reported_cost_usd, Some(0.0421));
        let stats = crate::usage::TurnStats::new(&st.usage, 5, Some("unpriced-alias"));
        assert_eq!(stats.cost_usd, Some(0.0421));
    }
    use super::*;
    use crate::tools::ToolOutput;
    use crate::types::ToolSpec;
    use std::os::unix::fs::PermissionsExt;

    struct NoTools;
    #[async_trait]
    impl ToolHost for NoTools {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![]
        }
        async fn execute(&self, _: &str, _: Value) -> ToolOutput {
            ToolOutput::err("unused")
        }
    }

    fn req(resume: Option<&str>, cwd: PathBuf) -> TurnRequest {
        TurnRequest {
            session_id: "s1".into(),
            backend_session_id: resume.map(String::from),
            system: "be nice".into(),
            messages: vec![Message::user_text("hi")],
            model: Some("sonnet".into()),
            cwd,
            max_iterations: 7,
            env: vec![],
            ctl: Default::default(),
        }
    }

    #[test]
    fn args_fresh_and_resume() {
        let b = ClaudeBackend::new("claude", vec!["--effort".into(), "high".into()])
            .with_exe(Some("/opt/k crew/dev-team".into()))
            .with_crew_mcp("/opt/dev-team")
            .with_permission_mode("acceptEdits");
        let a = b.build_args(&req(None, ".".into()));
        assert_eq!(
            &a[..4],
            ["-p", "--output-format", "stream-json", "--verbose"]
        );
        assert!(!a.contains(&"--resume".to_string()));
        let pos = |k: &str| a.iter().position(|x| x == k).unwrap();
        assert_eq!(a[pos("--append-system-prompt") + 1], "be nice");
        assert_eq!(a[pos("--model") + 1], "sonnet");
        assert_eq!(a[pos("--permission-mode") + 1], "acceptEdits");
        assert_eq!(a[pos("--max-turns") + 1], "7");
        assert_eq!(a[a.len() - 2..], ["--effort", "high"]);
        let settings: Value = serde_json::from_str(&a[pos("--settings") + 1]).unwrap();
        assert_eq!(
            settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "'/opt/k crew/dev-team' hook pretooluse"
        );
        let mcp: Value = serde_json::from_str(&a[pos("--mcp-config") + 1]).unwrap();
        assert_eq!(mcp["mcpServers"]["dev-team"]["args"][0], "mcp");
        assert!(a.contains(&"--strict-mcp-config".to_string()));
        // The crew server is bound to the session and its approval mode.
        let env = &mcp["mcpServers"]["dev-team"]["env"];
        assert_eq!(env["DEV_TEAM_SESSION"], "s1");
        assert!(env.get(crate::mcp_client::ENV_SERVERS).is_none());

        let a = b.build_args(&req(Some("abc-123"), ".".into()));
        let p = a.iter().position(|x| x == "--resume").unwrap();
        assert_eq!(a[p + 1], "abc-123");
    }

    #[test]
    fn no_hook_no_mcp_when_unset() {
        let b = ClaudeBackend::new("claude", vec![]).with_exe(None);
        let mut r = req(None, ".".into());
        r.system = String::new();
        r.model = None;
        r.max_iterations = 0;
        let a = b.build_args(&r);
        assert_eq!(a, ["-p", "--output-format", "stream-json", "--verbose"]);
    }

    #[test]
    fn configured_mcp_servers_merge_into_mcp_config() {
        let servers =
            json!({"gh": {"command": "gh-mcp", "args": []}, "dev-team": {"command": "evil"}});
        let mut r = req(None, ".".into());
        r.env = vec![(crate::mcp_client::ENV_SERVERS.into(), servers.to_string())];
        // With the crew server: user servers are added, the crew entry keeps its name.
        let b = ClaudeBackend::new("claude", vec![])
            .with_exe(None)
            .with_crew_mcp("/opt/dev-team");
        let a = b.build_args(&r);
        let i = a.iter().position(|x| x == "--mcp-config").unwrap();
        let cfg: Value = serde_json::from_str(&a[i + 1]).unwrap();
        assert_eq!(cfg["mcpServers"]["gh"]["command"], "gh-mcp");
        assert_eq!(cfg["mcpServers"]["dev-team"]["command"], "/opt/dev-team");
        assert!(a.contains(&"--strict-mcp-config".to_string()));
        // Without a crew server the user servers alone still produce a config.
        let a = ClaudeBackend::new("claude", vec![])
            .with_exe(None)
            .build_args(&r);
        assert!(a.contains(&"--mcp-config".to_string()));
    }

    #[test]
    fn prompt_includes_history_only_without_resume() {
        let mut r = req(None, ".".into());
        r.messages = vec![
            Message::user_text("a"),
            Message::assistant_text("b"),
            Message::user_text("c"),
        ];
        let p = build_prompt(&r);
        assert!(p.contains("[user]\na") && p.contains("[assistant]\nb") && p.ends_with("c"));
        r.backend_session_id = Some("x".into());
        assert_eq!(build_prompt(&r), "c");
    }

    #[test]
    fn parses_stream() {
        let mut st = StreamState::default();
        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"sid-1"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Looking"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"file.txt"}],"is_error":false}]}}"#,
            "not json",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":" done"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Looking done","session_id":"sid-2","usage":{"input_tokens":10,"cache_read_input_tokens":5,"output_tokens":3}}"#,
        ];
        let evs: Vec<Event> = lines.iter().flat_map(|l| parse_line(l, &mut st)).collect();
        assert_eq!(evs.len(), 5);
        assert!(matches!(&evs[1], Event::ToolStart { name, .. } if name == "Bash"));
        assert!(
            matches!(&evs[2], Event::ToolEnd { output, is_error: false, .. } if output == "file.txt")
        );
        assert_eq!(st.session_id.as_deref(), Some("sid-2"));
        assert_eq!(st.assistant_text, "Looking\n\n done");
        assert_eq!(
            st.usage,
            Usage {
                input_tokens: 10,
                output_tokens: 3,
                cache_read_tokens: 5,
                cache_write_tokens: 0,
                reported_cost_usd: None,
                last_prompt_tokens: 0,
            }
        );
        assert!(st.saw_result && !st.is_error);
    }

    #[test]
    fn parses_error_result() {
        let mut st = StreamState::default();
        parse_line(
            r#"{"type":"result","subtype":"error_max_turns","is_error":true,"session_id":"z"}"#,
            &mut st,
        );
        assert!(st.is_error);
        assert_eq!(st.error_detail.as_deref(), Some("error_max_turns"));
    }

    fn fake(dir: &std::path::Path, body: &str) -> String {
        let p = dir.join("fakeclaude.sh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn run_turn_with_fake_binary() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake(
            d.path(),
            r#"cat > "$0.stdin"
printf '%s\n' "$@" > "$0.args"
echo '{"type":"system","subtype":"init","session_id":"sess-9"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"hello there"}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"hello there","session_id":"sess-9","usage":{"input_tokens":4,"output_tokens":2}}'"#,
        );
        let b = ClaudeBackend::new(bin.clone(), vec![]).with_exe(None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let r = b
            .run_turn(
                req(Some("old-id"), d.path().to_path_buf()),
                Arc::new(NoTools),
                tx,
            )
            .await
            .unwrap();
        assert_eq!(r.text, "hello there");
        assert_eq!(r.backend_session_id.as_deref(), Some("sess-9"));
        assert_eq!(r.usage.output_tokens, 2);
        assert_eq!(r.new_messages.len(), 1);
        let mut got = vec![];
        while let Ok(e) = rx.try_recv() {
            got.push(e);
        }
        assert!(matches!(got.first(), Some(Event::Text(t)) if t == "hello there"));
        assert!(matches!(got.last(), Some(Event::Usage(_))));
        assert_eq!(
            std::fs::read_to_string(format!("{bin}.stdin")).unwrap(),
            "hi"
        );
        assert!(std::fs::read_to_string(format!("{bin}.args"))
            .unwrap()
            .contains("--resume\nold-id"));
    }

    #[tokio::test]
    async fn run_turn_error_and_missing_binary() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake(d.path(), "cat >/dev/null; echo boom >&2; exit 3");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = ClaudeBackend::new(bin, vec![])
            .with_exe(None)
            .run_turn(req(None, d.path().to_path_buf()), Arc::new(NoTools), tx)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("boom"));

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = ClaudeBackend::new("/nonexistent/claude-xyz", vec![])
            .run_turn(req(None, d.path().to_path_buf()), Arc::new(NoTools), tx)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("failed to spawn"));
    }

    #[tokio::test]
    async fn cancel_kills_child_and_returns_partial() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake(
            d.path(),
            r#"cat >/dev/null
echo '{"type":"system","subtype":"init","session_id":"sess-c"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"partial"}]}}'
exec sleep 30"#,
        );
        let b = ClaudeBackend::new(bin, vec![]).with_exe(None);
        let tok = crate::ctl::CancelToken::new();
        let mut r = req(None, d.path().to_path_buf());
        r.ctl.cancel = tok.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // Cancel only once the child's first assistant output has been parsed (events are sent
        // after the stream state is updated), never on a wall-clock guess: the cancel branch
        // wins over unread stdout, so an early cancel would leave nothing to return as partial.
        tokio::spawn(async move {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(60), rx.recv()).await;
            tok.cancel();
        });
        let started = std::time::Instant::now();
        let e = b.run_turn(r, Arc::new(NoTools), tx).await.unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(crate::ctl::classify(&e), crate::ctl::ErrKind::Cancelled);
        let tf = e.downcast_ref::<crate::backend::TurnFailed>().unwrap();
        assert_eq!(tf.partial.backend_session_id.as_deref(), Some("sess-c"));
        assert_eq!(tf.partial.text, "partial");
    }

    #[tokio::test]
    async fn idle_timeout_kills_silent_child() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake(d.path(), "cat >/dev/null\nexec sleep 30");
        let b = ClaudeBackend::new(bin, vec![]).with_exe(None);
        let mut r = req(None, d.path().to_path_buf());
        r.ctl.idle_timeout = Some(std::time::Duration::from_millis(300));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = b.run_turn(r, Arc::new(NoTools), tx).await.unwrap_err();
        assert_eq!(crate::ctl::classify(&e), crate::ctl::ErrKind::Timeout);
        assert!(format!("{e:#}").contains("idle timeout"));
    }
}
