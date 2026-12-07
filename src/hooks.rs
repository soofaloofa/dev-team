//! Chat lifecycle hooks (port of KiroCrew `steering-and-hooks.md` hooks section).
//!
//! A hook is a shell command bound to an event, stored in `<dev-team home>/hooks.json`
//! (`{"hooks":[...]}` or a bare array). Fields: `name`, `event`, `matcher`, `matcher_mode`
//! (`glob` default | `regex` | `contains`; message events only), `command`, `timeout` (1-300 s,
//! default 30), `enabled`.
//!
//! Events fired by this crate: `AgentSpawn` and `UserPromptSubmit` (exit-0 stdout joins the
//! context, see [`context_section`]); `PreToolUse` ([`pre_tool_use`]: 0 allow, 2 deny with
//! stderr to the model, anything else including timeout denies); `PostToolUse` and `Stop`
//! (warn-only; a `Stop` hook may print `{"decision":"block","reason":..}`, see [`stop_reason`]).
//! `FileEdited` fires after a successful `write_file`/`edit_file` (matcher against the path).
//! `FileCreated` / `FileDeleted` fire after a `write_file` that made a new file, a delete tool
//! or a `bash rm` that removed one; `SessionStart` fires on a session's first turn and
//! `SessionEnd` when the session is stopped or the chat exits (all fail-soft, warn-only).
//!
//! A hook subprocess gets an allowlisted environment slice, the event JSON on stdin and
//! `DEV_TEAM_HOOK_EVENT` / `DEV_TEAM_HOOK_CONTEXT` (capped at 500 chars).
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT: u64 = 30;
pub const MAX_TIMEOUT: u64 = 300;
const CONTEXT_ENV_CAP: usize = 500;
/// Cap on stdout kept from one context hook.
pub const MAX_HOOK_CONTEXT: usize = 8_000;
const MAX_CAPTURE: usize = 64 * 1024;
const MAX_HOOKS: usize = 64;

pub const FIRED_EVENTS: &[&str] = &[
    "AgentSpawn",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "Stop",
    "FileEdited",
    "FileCreated",
    "FileDeleted",
    "SessionStart",
    "SessionEnd",
];

/// Events a stored hook may name even though nothing fires them yet.
pub const STORED_ONLY_EVENTS: &[&str] = &[];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hook {
    #[serde(default)]
    pub name: String,
    pub event: String,
    #[serde(default)]
    pub matcher: String,
    #[serde(default)]
    pub matcher_mode: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

impl Hook {
    pub fn timeout_secs(&self) -> u64 {
        self.timeout
            .unwrap_or(DEFAULT_TIMEOUT)
            .clamp(1, MAX_TIMEOUT)
    }
    fn is_tool_event(&self) -> bool {
        matches!(self.event.as_str(), "PreToolUse" | "PostToolUse")
    }
}

pub fn hooks_file() -> PathBuf {
    crate::paths::home().join("hooks.json")
}

pub fn parse_hooks(text: &str) -> Vec<Hook> {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return vec![];
    };
    let arr = match &v {
        Value::Array(_) => v.clone(),
        Value::Object(o) => o.get("hooks").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let Value::Array(items) = arr else {
        return vec![];
    };
    items
        .into_iter()
        .filter_map(|i| serde_json::from_value::<Hook>(i).ok())
        .take(MAX_HOOKS)
        .collect()
}

pub fn load() -> Vec<Hook> {
    std::fs::read_to_string(hooks_file())
        .map(|t| parse_hooks(&t))
        .unwrap_or_default()
}

/// Case-insensitive whole-string glob (`*` and `?`), as the message `glob` mode and the tool
/// vocabulary (`prefix*`, `*suffix`, `*contains*`, `*`) both reduce to.
fn glob_match(pat: &str, s: &str) -> bool {
    globset::GlobBuilder::new(pat)
        .case_insensitive(true)
        .literal_separator(false)
        .build()
        .map(|g| g.compile_matcher().is_match(s))
        .unwrap_or(false)
}

/// Does `h`'s matcher accept `subject` (a tool name on tool events, else the message text)?
/// An empty matcher accepts everything.
pub fn matches(h: &Hook, subject: &str) -> bool {
    let m = h.matcher.trim();
    if m.is_empty() {
        return true;
    }
    if h.is_tool_event() {
        // `a|b` splits only when it is all plain names; a glob char or space keeps one pattern.
        let plain = !m.contains(['*', '?', '[', ' ']);
        if plain && m.contains('|') {
            return m.split('|').any(|n| n.trim() == subject);
        }
        return if m.contains(['*', '?']) {
            glob_match(m, subject)
        } else {
            m == subject
        };
    }
    match h.matcher_mode.as_str() {
        "regex" => regex::RegexBuilder::new(m)
            .case_insensitive(true)
            .build()
            .map(|r| r.is_match(subject))
            .unwrap_or(false),
        "contains" => {
            let s = subject.to_lowercase();
            m.split('|')
                .map(|p| p.trim().to_lowercase())
                .filter(|p| !p.is_empty())
                .any(|p| s.contains(&p))
        }
        _ => glob_match(m, subject),
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HookRun {
    pub exit: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// Spawn failure text.
    pub error: Option<String>,
}

impl HookRun {
    pub fn ok(&self) -> bool {
        self.exit == Some(0) && !self.timed_out && self.error.is_none()
    }
}

const ENV_ALLOW: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LANGUAGE",
    "TERM",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "DEV_TEAM_HOME",
    "SYSTEMROOT",
    "COMSPEC",
];

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn read_capped(mut r: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match r.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() < MAX_CAPTURE {
                        buf.extend_from_slice(&chunk[..n.min(MAX_CAPTURE - buf.len())]);
                    }
                }
            }
        }
        let _ = tx.send(buf);
    });
    rx
}

/// Run one hook: shell command, JSON payload on stdin, hard timeout.
pub fn run_hook(h: &Hook, payload: &Value, cwd: &Path) -> HookRun {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new(std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into()));
        c.arg("/c").arg(&h.command);
        c
    } else {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(&h.command);
        c
    };
    cmd.env_clear().current_dir(cwd);
    for (k, v) in std::env::vars() {
        if ENV_ALLOW.contains(&k.as_str()) || k.starts_with("LC_") {
            cmd.env(k, v);
        }
    }
    // The gateway's own home is forwarded even when it came from a non-default location.
    cmd.env("DEV_TEAM_HOME", crate::paths::home());
    let ctx_text = payload
        .get("prompt")
        .or_else(|| payload.get("assistant_text"))
        .or_else(|| payload.get("tool_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    cmd.env("DEV_TEAM_HOOK_EVENT", &h.event)
        .env("DEV_TEAM_HOOK_CONTEXT", clip(ctx_text, CONTEXT_ENV_CAP))
        .env("KIROCREW_HOOK_EVENT", &h.event)
        .env("KIROCREW_HOOK_CONTEXT", clip(ctx_text, CONTEXT_ENV_CAP));
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return HookRun {
                error: Some(e.to_string()),
                ..Default::default()
            }
        }
    };
    if let Some(mut si) = child.stdin.take() {
        let body = payload.to_string();
        std::thread::spawn(move || {
            let _ = si.write_all(body.as_bytes());
        });
    }
    let out_rx = read_capped(child.stdout.take().unwrap());
    let err_rx = read_capped(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(h.timeout_secs());
    let mut run = HookRun::default();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                run.exit = st.code();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    run.timed_out = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                run.error = Some(e.to_string());
                break;
            }
        }
    }
    // A grandchild may keep the pipes open after a kill, so never wait unbounded for readers.
    let wait = Duration::from_millis(if run.timed_out { 200 } else { 2000 });
    run.stdout =
        String::from_utf8_lossy(&out_rx.recv_timeout(wait).unwrap_or_default()).to_string();
    run.stderr =
        String::from_utf8_lossy(&err_rx.recv_timeout(wait).unwrap_or_default()).to_string();
    run
}

/// Enabled hooks for `event` whose matcher accepts `subject`.
pub fn select<'a>(hooks: &'a [Hook], event: &str, subject: &str) -> Vec<&'a Hook> {
    hooks
        .iter()
        .filter(|h| {
            h.enabled && h.event == event && !h.command.trim().is_empty() && matches(h, subject)
        })
        .collect()
}

/// Stdout of every exit-0 hook for a context event, headed by hook name. Failures are warned
/// about on the log and contribute nothing.
pub fn collect_context(
    hooks: &[Hook],
    event: &str,
    subject: &str,
    payload: &Value,
    cwd: &Path,
) -> String {
    let mut out = String::new();
    for h in select(hooks, event, subject) {
        let r = run_hook(h, payload, cwd);
        if !r.ok() {
            tracing::warn!(
                "Hook {} ({}) failed: {}",
                h.name,
                h.event,
                r.error.clone().unwrap_or_else(|| if r.timed_out {
                    "timed out".into()
                } else if r.stderr.trim().is_empty() {
                    format!("exited with code {:?}", r.exit)
                } else {
                    clip(r.stderr.trim(), 300)
                })
            );
            continue;
        }
        let text = r.stdout.trim();
        if !text.is_empty() {
            out.push_str(&format!("[{}]\n{}\n", h.name, clip(text, MAX_HOOK_CONTEXT)));
        }
    }
    out
}

/// Fire a session lifecycle event (`SessionStart` / `SessionEnd`) at every matching hook.
/// Warn-only: nothing a hook does can fail the session.
pub fn fire_session_event(event: &str, session_id: &str, cwd: &Path) {
    let hooks = load();
    if !hooks.iter().any(|h| h.enabled && h.event == event) {
        return;
    }
    let payload = json!({"hook_event_name": event, "session_id": session_id, "cwd": cwd});
    let _ = collect_context(&hooks, event, session_id, &payload, cwd);
}

/// Fire a file event (`FileCreated` / `FileDeleted`) for `path`.
fn fire_file_event(hooks: &[Hook], event: &str, path: &str, tool: &str, cwd: &Path) {
    let payload = json!({"hook_event_name": event, "path": path, "tool_name": tool, "cwd": cwd});
    let _ = collect_context(hooks, event, path, &payload, cwd);
}

/// Paths a `bash rm ...` names (flags dropped), resolved against `cwd`.
fn rm_targets(cmd: &str, cwd: &Path) -> Vec<String> {
    crate::argv::commands(cmd)
        .into_iter()
        .filter(|a| {
            a.first()
                .map(|p| crate::argv::basename(p) == "rm")
                .unwrap_or(false)
        })
        .flat_map(|a| {
            a.into_iter()
                .skip(1)
                .filter(|w| !w.starts_with('-'))
                .collect::<Vec<_>>()
        })
        .map(|p| {
            let pb = Path::new(&p);
            if pb.is_absolute() {
                p
            } else {
                cwd.join(pb).to_string_lossy().into_owned()
            }
        })
        .collect()
}

/// The "# Hook context" prompt section from `AgentSpawn` (first turn only) and
/// `UserPromptSubmit` hooks. `None` when no hook is configured or none printed anything.
pub fn context_section(cwd: &Path, prompt: &str, first_turn: bool) -> Option<String> {
    context_section_with(&load(), cwd, prompt, first_turn)
}

pub fn context_section_with(
    hooks: &[Hook],
    cwd: &Path,
    prompt: &str,
    first_turn: bool,
) -> Option<String> {
    if hooks.is_empty() {
        return None;
    }
    let mut body = String::new();
    if first_turn {
        let p = json!({"hook_event_name":"AgentSpawn","cwd":cwd,"prompt":prompt});
        body.push_str(&collect_context(hooks, "AgentSpawn", prompt, &p, cwd));
    }
    let p = json!({"hook_event_name":"UserPromptSubmit","cwd":cwd,"prompt":prompt});
    body.push_str(&collect_context(hooks, "UserPromptSubmit", prompt, &p, cwd));
    if body.trim().is_empty() {
        None
    } else {
        Some(body)
    }
}

/// Run `PreToolUse` hooks for a tool call. `Some(reason)` means deny. Exit 0 allows, 2 denies
/// with stderr as the reason, and anything else (timeout, crash, exit 1, spawn failure) denies
/// too, so removing or breaking a deny hook cannot silently disable the policy it enforced.
pub fn pre_tool_use(hooks: &[Hook], tool: &str, input: &Value, cwd: &Path) -> Option<String> {
    let payload =
        json!({"hook_event_name":"PreToolUse","tool_name":tool,"tool_input":input,"cwd":cwd});
    for h in select(hooks, "PreToolUse", tool) {
        let r = run_hook(h, &payload, cwd);
        match (r.exit, r.timed_out, &r.error) {
            (Some(0), false, None) => {}
            (Some(2), false, None) => {
                let why = r.stderr.trim();
                return Some(if why.is_empty() {
                    format!("blocked by hook {}", h.name)
                } else {
                    clip(why, 1000)
                });
            }
            _ => {
                return Some(format!(
                    "hook {} did not allow the call ({}); denied",
                    h.name,
                    if r.timed_out {
                        "timed out".to_string()
                    } else if let Some(e) = &r.error {
                        e.clone()
                    } else {
                        format!("exit {:?}", r.exit)
                    }
                ))
            }
        }
    }
    None
}

/// Run `PostToolUse` hooks (informational; failures are only logged).
pub fn post_tool_use(hooks: &[Hook], tool: &str, input: &Value, output: &str, cwd: &Path) {
    let shown: String = output.chars().take(2000).collect();
    let payload = json!({
        "hook_event_name":"PostToolUse","tool_name":tool,"tool_input":input,"cwd":cwd,
        "tool_response":{"output":shown,"truncated":output.chars().count()>2000,"output_length":output.chars().count()}
    });
    let _ = collect_context(hooks, "PostToolUse", tool, &payload, cwd);
}

/// A `Stop` hook's continuation request: only a JSON object `{"decision":"block","reason":...}`
/// with a non-blank reason counts; any other stdout is ignored so a logging hook cannot loop
/// the session.
pub fn stop_reason(stdout: &str) -> Option<String> {
    let v: Value = serde_json::from_str(stdout.trim()).ok()?;
    if v.get("decision")?.as_str()? != "block" {
        return None;
    }
    let r = v.get("reason")?.as_str()?.trim();
    (!r.is_empty()).then(|| r.to_string())
}

/// Run `Stop` hooks with the final assistant text; the first continuation reason wins.
pub fn run_stop(hooks: &[Hook], assistant_text: &str, cwd: &Path) -> Option<String> {
    let payload = json!({"hook_event_name":"Stop","assistant_text":assistant_text,"cwd":cwd});
    for h in select(hooks, "Stop", assistant_text) {
        let r = run_hook(h, &payload, cwd);
        if r.ok() {
            if let Some(reason) = stop_reason(&r.stdout) {
                return Some(reason);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Management (`dev-team hooks ...`)

/// Reject a hook that could never work: unknown event, empty name/command, out-of-range
/// timeout, unknown matcher mode or a regex that does not compile.
pub fn validate(h: &Hook) -> anyhow::Result<()> {
    if h.name.trim().is_empty() {
        anyhow::bail!("hook needs a name");
    }
    if h.command.trim().is_empty() {
        anyhow::bail!("hook needs a command");
    }
    if !FIRED_EVENTS.contains(&h.event.as_str()) && !STORED_ONLY_EVENTS.contains(&h.event.as_str())
    {
        anyhow::bail!(
            "unknown event {:?} (known: {})",
            h.event,
            FIRED_EVENTS.join(", ")
        );
    }
    if let Some(t) = h.timeout {
        if !(1..=MAX_TIMEOUT).contains(&t) {
            anyhow::bail!("timeout must be 1-{MAX_TIMEOUT} seconds");
        }
    }
    match h.matcher_mode.as_str() {
        "" | "glob" | "contains" => {}
        "regex" => {
            regex::Regex::new(&h.matcher).map_err(|e| anyhow::anyhow!("bad regex matcher: {e}"))?;
        }
        m => anyhow::bail!("unknown matcher_mode {m:?} (glob, regex, contains)"),
    }
    Ok(())
}

pub fn save_to(path: &Path, hooks: &[Hook]) -> anyhow::Result<()> {
    crate::store::atomic_write(
        path,
        serde_json::to_string_pretty(&json!({"hooks": hooks}))?.as_bytes(),
    )
}

fn load_from(path: &Path) -> Vec<Hook> {
    std::fs::read_to_string(path)
        .map(|t| parse_hooks(&t))
        .unwrap_or_default()
}

/// Add (or replace by name) a validated hook.
pub fn add_to(path: &Path, h: Hook) -> anyhow::Result<()> {
    validate(&h)?;
    let _g = crate::store::FileLock::acquire(path)?;
    let mut all = load_from(path);
    if all.len() >= MAX_HOOKS && !all.iter().any(|x| x.name == h.name) {
        anyhow::bail!("at most {MAX_HOOKS} hooks");
    }
    all.retain(|x| x.name != h.name);
    all.push(h);
    save_to(path, &all)
}

pub fn remove_from(path: &Path, name: &str) -> anyhow::Result<bool> {
    let _g = crate::store::FileLock::acquire(path)?;
    let mut all = load_from(path);
    let n = all.len();
    all.retain(|x| x.name != name);
    if all.len() == n {
        return Ok(false);
    }
    save_to(path, &all)?;
    Ok(true)
}

pub fn set_enabled_in(path: &Path, name: &str, enabled: bool) -> anyhow::Result<bool> {
    let _g = crate::store::FileLock::acquire(path)?;
    let mut all = load_from(path);
    let Some(h) = all.iter_mut().find(|x| x.name == name) else {
        return Ok(false);
    };
    h.enabled = enabled;
    save_to(path, &all)?;
    Ok(true)
}

/// Dry-run one hook with a synthetic payload for its event (what `hooks test` prints).
pub fn dry_run(h: &Hook, subject: &str, cwd: &Path) -> HookRun {
    let payload = match h.event.as_str() {
        "PreToolUse" | "PostToolUse" => json!({
            "hook_event_name": h.event, "tool_name": subject, "tool_input": {}, "cwd": cwd,
        }),
        "FileEdited" => json!({"hook_event_name": "FileEdited", "path": subject, "cwd": cwd}),
        "Stop" => json!({"hook_event_name": "Stop", "assistant_text": subject, "cwd": cwd}),
        _ => json!({"hook_event_name": h.event, "prompt": subject, "cwd": cwd}),
    };
    run_hook(h, &payload, cwd)
}

/// Tool host decorator that applies hooks, failure recording and metrics around each call:
/// `PreToolUse` (deny short-circuits), then the tool, then `PostToolUse` and, for a successful
/// file write, `FileEdited`. Failed calls become `tool_invocation` rows in the security event log
/// so recurring failures can be surfaced as candidate lessons; every call is counted in metrics.
pub struct HookedTools {
    inner: std::sync::Arc<dyn crate::tools::ToolHost>,
    hooks: std::sync::Arc<Vec<Hook>>,
    cwd: PathBuf,
    session_id: String,
    state_dir: Option<PathBuf>,
    metrics: Option<crate::metrics::Metrics>,
}

impl HookedTools {
    pub fn new(
        inner: std::sync::Arc<dyn crate::tools::ToolHost>,
        hooks: Vec<Hook>,
        cwd: impl Into<PathBuf>,
        session_id: &str,
        state_dir: Option<PathBuf>,
    ) -> Self {
        let metrics = state_dir.as_ref().map(|d| {
            crate::metrics::Metrics::with_settings(
                d.join("metrics"),
                &crate::memcfg::TelemetrySettings::load(),
            )
        });
        Self {
            inner,
            hooks: std::sync::Arc::new(hooks),
            cwd: cwd.into(),
            session_id: session_id.into(),
            state_dir,
            metrics,
        }
    }

    fn any_for(&self, events: &[&str]) -> bool {
        self.hooks
            .iter()
            .any(|h| h.enabled && events.contains(&h.event.as_str()))
    }
}

#[async_trait::async_trait]
impl crate::tools::ToolHost for HookedTools {
    fn specs(&self) -> Vec<crate::types::ToolSpec> {
        self.inner.specs()
    }

    async fn execute(&self, name: &str, input: Value) -> crate::tools::ToolOutput {
        if self.any_for(&["PreToolUse"]) {
            let (hooks, n, i, cwd) = (
                self.hooks.clone(),
                name.to_string(),
                input.clone(),
                self.cwd.clone(),
            );
            let deny = tokio::task::spawn_blocking(move || pre_tool_use(&hooks, &n, &i, &cwd))
                .await
                .ok()
                .flatten();
            if let Some(reason) = deny {
                return crate::tools::ToolOutput::err(format!(
                    "blocked by PreToolUse hook: {reason}"
                ));
            }
        }
        // Remember what exists before the call so creation and deletion can be told apart.
        let watch_files = self.any_for(&["FileCreated", "FileDeleted"]);
        let (pre_exists, rm_paths): (Option<(String, bool)>, Vec<(String, bool)>) = if watch_files {
            let p = input
                .get("path")
                .or_else(|| input.get("file_path"))
                .and_then(|v| v.as_str())
                .map(|p| {
                    let pb = Path::new(p);
                    let full = if pb.is_absolute() {
                        pb.to_path_buf()
                    } else {
                        self.cwd.join(pb)
                    };
                    (p.to_string(), full.exists())
                });
            let rms = if name == "bash" {
                input
                    .get("command")
                    .and_then(|v| v.as_str())
                    .map(|c| {
                        rm_targets(c, &self.cwd)
                            .into_iter()
                            .map(|p| {
                                let e = Path::new(&p).exists();
                                (p, e)
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                vec![]
            };
            (p, rms)
        } else {
            (None, vec![])
        };
        let started = Instant::now();
        let out = self.inner.execute(name, input.clone()).await;
        let ms = started.elapsed().as_millis() as u64;
        if watch_files && !out.is_error {
            let (hooks, n, cwd) = (self.hooks.clone(), name.to_string(), self.cwd.clone());
            let created = matches!(name, "write_file")
                .then(|| pre_exists.clone())
                .flatten()
                .filter(|(_, existed)| !existed)
                .map(|(p, _)| p);
            let deleted: Vec<String> =
                if matches!(name, "delete_file" | "remove_file" | "trash_file") {
                    pre_exists.iter().map(|(p, _)| p.clone()).collect()
                } else {
                    rm_paths
                        .into_iter()
                        .filter(|(p, existed)| *existed && !Path::new(p).exists())
                        .map(|(p, _)| p)
                        .collect()
                };
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(p) = created {
                    fire_file_event(&hooks, "FileCreated", &p, &n, &cwd);
                }
                for p in deleted {
                    fire_file_event(&hooks, "FileDeleted", &p, &n, &cwd);
                }
            })
            .await;
        }

        if self.any_for(&["PostToolUse", "FileEdited"]) {
            let (hooks, n, i, cwd) = (
                self.hooks.clone(),
                name.to_string(),
                input.clone(),
                self.cwd.clone(),
            );
            let text = out.content.clone();
            let edited = !out.is_error && matches!(name, "write_file" | "edit_file");
            let _ = tokio::task::spawn_blocking(move || {
                post_tool_use(&hooks, &n, &i, &text, &cwd);
                if edited {
                    if let Some(p) = i.get("path").or_else(|| i.get("file_path")).and_then(|v| v.as_str()) {
                        let payload = json!({"hook_event_name":"FileEdited","path":p,"tool_name":n,"cwd":cwd});
                        let _ = collect_context(&hooks, "FileEdited", p, &payload, &cwd);
                    }
                }
            })
            .await;
        }
        if let Some(dir) = &self.state_dir {
            if let Some(m) = &self.metrics {
                m.record_tool(name, out.is_error, ms);
            }
            if out.is_error {
                let kind = if name.starts_with("mcp__") {
                    "mcp"
                } else {
                    name
                };
                crate::failures::record_tool_failure(
                    &crate::store::sel::Sel::at(dir),
                    &self.session_id,
                    name,
                    kind,
                    &out.content.chars().take(300).collect::<String>(),
                );
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook(event: &str, cmd: &str) -> Hook {
        Hook {
            name: "h".into(),
            event: event.into(),
            matcher: String::new(),
            matcher_mode: String::new(),
            command: cmd.into(),
            timeout: Some(5),
            enabled: true,
        }
    }

    #[test]
    fn parses_both_shapes() {
        let a = parse_hooks(r#"{"hooks":[{"name":"a","event":"Stop","command":"true"}]}"#);
        let b = parse_hooks(r#"[{"name":"a","event":"Stop","command":"true","enabled":false}]"#);
        assert_eq!(a.len(), 1);
        assert!(a[0].enabled);
        assert!(!b[0].enabled);
        assert!(parse_hooks("garbage").is_empty());
        assert_eq!(hook("Stop", "x").timeout_secs(), 5);
        let mut t = hook("Stop", "x");
        t.timeout = Some(9999);
        assert_eq!(t.timeout_secs(), 300);
        t.timeout = None;
        assert_eq!(t.timeout_secs(), 30);
    }

    #[test]
    fn tool_matchers() {
        let mut h = hook("PreToolUse", "x");
        assert!(matches(&h, "anything"));
        h.matcher = "write_file|edit_file".into();
        assert!(matches(&h, "edit_file") && !matches(&h, "bash"));
        h.matcher = "mcp__*".into();
        assert!(matches(&h, "mcp__s__t") && !matches(&h, "bash"));
        h.matcher = "*file*".into();
        assert!(matches(&h, "read_file"));
        h.matcher = "bash".into();
        h.matcher_mode = "regex".into(); // ignored for tool events
        assert!(matches(&h, "bash") && !matches(&h, "bashful"));
    }

    #[test]
    fn message_matchers() {
        let mut h = hook("UserPromptSubmit", "x");
        h.matcher = "deploy*".into();
        assert!(matches(&h, "Deploy now") && !matches(&h, "please deploy"));
        h.matcher_mode = "regex".into();
        h.matcher = "dep(loy|ly)".into();
        assert!(matches(&h, "please DEPLOY"));
        h.matcher_mode = "contains".into();
        h.matcher = "foo|bar".into();
        assert!(matches(&h, "a BAR b") && !matches(&h, "baz"));
    }

    #[cfg(unix)]
    #[test]
    fn runs_with_stdin_env_and_timeout() {
        let d = tempfile::tempdir().unwrap();
        let h = hook(
            "UserPromptSubmit",
            "cat; echo; echo \"ev=$DEV_TEAM_HOOK_EVENT ctx=$DEV_TEAM_HOOK_CONTEXT\"; echo err >&2",
        );
        let r = run_hook(&h, &json!({"prompt":"hello"}), d.path());
        assert!(r.ok());
        assert!(r.stdout.contains("\"prompt\":\"hello\""));
        assert!(r.stdout.contains("ev=UserPromptSubmit ctx=hello"));
        assert_eq!(r.stderr.trim(), "err");
        let mut slow = hook("Stop", "sleep 30");
        slow.timeout = Some(1);
        let t = Instant::now();
        let r = run_hook(&slow, &json!({}), d.path());
        assert!(r.timed_out && !r.ok());
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn env_is_allowlisted() {
        let d = tempfile::tempdir().unwrap();
        std::env::set_var("DEVTEAM_SECRET_TOKEN_TEST", "s3cret");
        let r = run_hook(
            &hook("Stop", "echo \"[$DEVTEAM_SECRET_TOKEN_TEST]\""),
            &json!({}),
            d.path(),
        );
        assert_eq!(r.stdout.trim(), "[]");
    }

    #[cfg(unix)]
    #[test]
    fn pre_tool_use_exit_contract() {
        let d = tempfile::tempdir().unwrap();
        let mk = |cmd: &str| vec![hook("PreToolUse", cmd)];
        assert_eq!(
            pre_tool_use(&mk("exit 0"), "bash", &json!({}), d.path()),
            None
        );
        assert_eq!(
            pre_tool_use(&mk("echo no rm >&2; exit 2"), "bash", &json!({}), d.path()).as_deref(),
            Some("no rm")
        );
        assert!(pre_tool_use(&mk("exit 1"), "bash", &json!({}), d.path())
            .unwrap()
            .contains("denied"));
        assert!(pre_tool_use(&mk("exit 7"), "bash", &json!({}), d.path()).is_some());
        let mut slow = hook("PreToolUse", "sleep 30");
        slow.timeout = Some(1);
        assert!(pre_tool_use(&[slow], "bash", &json!({}), d.path())
            .unwrap()
            .contains("timed out"));
        // disabled and non-matching hooks do not vote
        let mut off = hook("PreToolUse", "exit 2");
        off.enabled = false;
        let mut other = hook("PreToolUse", "exit 2");
        other.matcher = "write_file".into();
        assert_eq!(
            pre_tool_use(&[off, other], "bash", &json!({}), d.path()),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn context_section_collects_stdout() {
        let d = tempfile::tempdir().unwrap();
        let mut a = hook("AgentSpawn", "echo spawned");
        a.name = "spawn".into();
        let mut u = hook("UserPromptSubmit", "echo branch main");
        u.name = "git".into();
        let bad = hook("UserPromptSubmit", "echo nope; exit 1");
        let hooks = vec![a, u, bad];
        let s = context_section_with(&hooks, d.path(), "hi", true).unwrap();
        assert!(s.contains("[spawn]\nspawned") && s.contains("[git]\nbranch main"));
        assert!(!s.contains("nope"));
        let s = context_section_with(&hooks, d.path(), "hi", false).unwrap();
        assert!(!s.contains("spawned"));
        assert!(context_section_with(&[], d.path(), "hi", true).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn stop_continuation() {
        assert_eq!(
            stop_reason(r#"{"decision":"block","reason":" run tests "}"#).as_deref(),
            Some("run tests")
        );
        assert_eq!(stop_reason(r#"{"decision":"block","reason":"  "}"#), None);
        assert_eq!(stop_reason("just a log line"), None);
        assert_eq!(stop_reason(r#"{"decision":"allow","reason":"x"}"#), None);
        let d = tempfile::tempdir().unwrap();
        let hs = vec![hook(
            "Stop",
            r#"echo '{"decision":"block","reason":"more"}'"#,
        )];
        assert_eq!(run_stop(&hs, "done", d.path()).as_deref(), Some("more"));
        let hs = vec![hook("Stop", "echo logging")];
        assert_eq!(run_stop(&hs, "done", d.path()), None);
    }

    #[test]
    fn validation_and_management() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("hooks.json");
        let mut bad = hook("Nope", "true");
        assert!(validate(&bad).is_err());
        bad = hook("Stop", " ");
        assert!(validate(&bad).is_err());
        bad = hook("Stop", "true");
        bad.timeout = Some(0);
        assert!(validate(&bad).is_err());
        bad.timeout = Some(301);
        assert!(validate(&bad).is_err());
        bad.timeout = None;
        bad.matcher_mode = "regex".into();
        bad.matcher = "(".into();
        assert!(validate(&bad).is_err());
        bad.matcher_mode = "fuzzy".into();
        assert!(validate(&bad).is_err());

        add_to(&f, hook("FileEdited", "true")).unwrap();
        let mut b = hook("Stop", "echo b");
        b.name = "b".into();
        add_to(&f, b).unwrap();
        // same name replaces
        add_to(&f, hook("Stop", "echo replaced")).unwrap();
        let all = load_from(&f);
        assert_eq!(all.len(), 2);
        assert_eq!(all.iter().find(|h| h.name == "h").unwrap().event, "Stop");
        assert!(set_enabled_in(&f, "h", false).unwrap());
        assert!(
            !load_from(&f)
                .iter()
                .find(|h| h.name == "h")
                .unwrap()
                .enabled
        );
        assert!(!set_enabled_in(&f, "zzz", true).unwrap());
        assert!(remove_from(&f, "b").unwrap());
        assert!(!remove_from(&f, "b").unwrap());
        assert_eq!(load_from(&f).len(), 1);
    }

    struct Fake;
    #[async_trait::async_trait]
    impl crate::tools::ToolHost for Fake {
        fn specs(&self) -> Vec<crate::types::ToolSpec> {
            vec![]
        }
        async fn execute(&self, name: &str, _i: Value) -> crate::tools::ToolOutput {
            match name {
                "write_file" => crate::tools::ToolOutput::ok("wrote"),
                _ => crate::tools::ToolOutput::err("exit 2: cargo not found at /usr/bin/cargo"),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hooked_tools_deny_fire_file_edited_and_record_failures() {
        use crate::tools::ToolHost;
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("edited.txt");
        let mut deny = hook("PreToolUse", "echo nope >&2; exit 2");
        deny.name = "deny".into();
        deny.matcher = "bash".into();
        let mut edited = hook("FileEdited", &format!("cat > {}", marker.display()));
        edited.name = "edited".into();
        edited.matcher = "*.rs".into();
        let state = d.path().join("state");
        let t = HookedTools::new(
            std::sync::Arc::new(Fake),
            vec![deny, edited],
            d.path(),
            "sess-1",
            Some(state.clone()),
        );
        // denied before the tool runs
        let o = t.execute("bash", json!({"command":"x"})).await;
        assert!(o.is_error && o.content.contains("nope"), "{}", o.content);
        // a successful write fires FileEdited with the path on stdin
        let o = t.execute("write_file", json!({"path":"src/a.rs"})).await;
        assert!(!o.is_error);
        let seen = std::fs::read_to_string(&marker).unwrap();
        assert!(
            seen.contains("src/a.rs") && seen.contains("FileEdited"),
            "{seen}"
        );
        // a non-matching path does not
        std::fs::remove_file(&marker).unwrap();
        t.execute("write_file", json!({"path":"README.md"})).await;
        assert!(!marker.exists());
        // failures from the inner host become audit rows and metrics
        let t2 = HookedTools::new(
            std::sync::Arc::new(Fake),
            vec![],
            d.path(),
            "sess-1",
            Some(state.clone()),
        );
        let o = t2.execute("grep", json!({})).await;
        assert!(o.is_error);
        t2.execute("grep", json!({})).await;
        let evs = crate::store::sel::Sel::at(&state).recent(10).unwrap();
        assert_eq!(
            evs.iter()
                .filter(|e| e.outcome == "failed" && e.operation == "grep")
                .count(),
            2
        );
        let pts = crate::metrics::Metrics::at(state.join("metrics")).read(0, chrono::Utc::now());
        assert!(pts.iter().any(|p| p.name == "devteam.tool.calls"));
    }
}
