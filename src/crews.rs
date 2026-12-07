//! Crews (port of KiroCrew `crew-mode.md`): named crew entries bind an agent template, a
//! workspace, a private memory store and a model pin, and carry free-text `triggers` that decide
//! whether the orchestrator may route work to them (`select_crew`). Also the conductor agent,
//! `spawn_run(crew=...)` binding, and Crew Members (a standing thread per crew, messaged through
//! the session-send path).
//!
//! Config lives in `config.toml` (user, then project overriding by crew name), read directly as
//! tables so the shared `Config` struct stays untouched:
//!
//! ```toml
//! [crew]
//! default_agent = "default"          # crew `select_crew` keeps for itself (never routed to)
//! conductor_agent = "dev-team-conductor"
//!
//! [crews.oncall]
//! agent = "dev-team"                 # agent template (kiro_agent)
//! triggers = "incident, prod outage"
//! workspace = ""                     # empty = a workspace of its own under the data home
//! memory_store = "oncall-mem"        # default = the crew name (private, never Global memory)
//! model = ""
//! ```
//!
//! Session binding (crew identity, private memory dir, model pin, blocked tools) is kept in a side
//! file beside the sessions dir, so `SessionMeta` stays unchanged.
use crate::agents::AgentConfig;
use crate::engine::Engine;
use crate::lifecycle::{self, SendMode, SendOutcome};
use crate::store::{append_line, atomic_write, FileLock};
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `agent` value that means "a session bound to this crew" (`crew:oncall`).
pub const PREFIX: &str = "crew:";
pub const CONDUCTOR_NAME: &str = "dev-team-conductor";
const MAX_NAME: usize = 64;

pub const SELECT_GUIDANCE: &str = "Select a crew ONLY when its triggers clearly and specifically match the task. \
When nothing matches with high confidence, do the work yourself or use the default agent. Binding a crew is \
intent, not execution: delegate with spawn_run(crew=<name>) or crew_message.";

// ---------------------------------------------------------------- config

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CrewDef {
    /// Agent template the crew runs on (kiro `kiro_agent`). Empty = the default agent.
    pub agent: Option<String>,
    pub description: String,
    /// Free text read by a model; empty = not a routing candidate.
    pub triggers: String,
    /// Empty = a workspace of its own; a bare name = `<home>/workspace-<name>`; a path is used as is.
    pub workspace: Option<String>,
    /// Named memory store; default is the crew's own name.
    pub memory_store: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub display_name: Option<String>,
    /// Pin the crew's sessions to a backend (`bedrock`, `claude`), overriding the template's.
    pub backend: Option<String>,
    /// `#rrggbb` accent for session lists.
    pub session_color: Option<String>,
    pub avatar: Option<String>,
    pub show_sessions_in_list: Option<bool>,
    /// Where the definition came from (`mine`, `built-in`, `package:<name>`).
    pub source: Option<String>,
}

impl CrewDef {
    fn label(&self, key: &str) -> Option<String> {
        self.display_name
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty() && *d != key)
            .map(String::from)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct CrewSection {
    default_agent: Option<String>,
    conductor_agent: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CrewSettings {
    pub default_agent: Option<String>,
    pub conductor_agent: Option<String>,
    pub crews: BTreeMap<String, CrewDef>,
    pub warnings: Vec<String>,
}

#[cfg(test)]
thread_local! {
    pub static TEST_SETTINGS: std::cell::RefCell<Option<CrewSettings>> = const { std::cell::RefCell::new(None) };
}

impl CrewSettings {
    /// User `config.toml`, then the nearest project `.dev-team/config.toml` (project wins per crew).
    pub fn load(cwd: &Path) -> Self {
        #[cfg(test)]
        if let Some(s) = TEST_SETTINGS.with(|t| t.borrow().clone()) {
            return s;
        }
        let user = crate::paths::config_file();
        let mut files = vec![user.clone()];
        if let Some(p) = crate::config_layers::find_project_config(cwd, &user) {
            files.push(p);
        }
        Self::load_files(&files)
    }

    pub fn load_files(files: &[PathBuf]) -> Self {
        let mut s = Self::default();
        for f in files {
            let Some(t) = std::fs::read_to_string(f)
                .ok()
                .and_then(|x| x.parse::<toml::Table>().ok())
            else {
                continue;
            };
            if let Some(sec) = t
                .get("crew")
                .cloned()
                .and_then(|v| v.try_into::<CrewSection>().ok())
            {
                if sec.default_agent.is_some() {
                    s.default_agent = sec.default_agent;
                }
                if sec.conductor_agent.is_some() {
                    s.conductor_agent = sec.conductor_agent;
                }
            }
            if let Some(toml::Value::Table(crews)) = t.get("crews") {
                for (name, v) in crews {
                    if let Err(e) = valid_name(name) {
                        s.warnings.push(format!("crew `{name}` ignored: {e}"));
                        continue;
                    }
                    match v.clone().try_into::<CrewDef>() {
                        Ok(d) => {
                            s.crews.insert(name.clone(), d);
                        }
                        Err(e) => s
                            .warnings
                            .push(format!("crew `{name}` ignored: malformed ({e})")),
                    }
                }
            }
        }
        s
    }

    pub fn conductor(&self) -> &str {
        self.conductor_agent
            .as_deref()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or(CONDUCTOR_NAME)
    }

    /// Every key, each followed by `(display_name)` when the label differs from it.
    pub fn available(&self) -> String {
        self.crews
            .iter()
            .map(|(k, d)| match d.label(k) {
                Some(l) => format!("{k} ({l})"),
                None => k.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Crew and memory-store names: a plain slug, never a path, never credential-shaped.
pub fn valid_name(name: &str) -> Result<()> {
    let n = name.trim();
    if n.is_empty() || n.len() > MAX_NAME {
        bail!("name must be 1-{MAX_NAME} characters");
    }
    let mut cs = n.chars();
    let first = cs.next().unwrap_or(' ');
    if !first.is_ascii_alphanumeric() || !cs.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
    {
        bail!("name must match [A-Za-z0-9][A-Za-z0-9_.-]*");
    }
    if n.contains("..") {
        bail!("name must not contain `..`");
    }
    if crate::redact::redact(n) != n {
        bail!("credential-shaped names are refused");
    }
    Ok(())
}

// ---------------------------------------------------------------- state layout

/// Data-home-like directory beside the sessions dir (`<home>` in production).
pub fn state_dir(sessions_root: &Path) -> PathBuf {
    sessions_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| sessions_root.to_path_buf())
}

pub fn memory_dir(state: &Path, store: &str) -> PathBuf {
    state.join("memory-stores").join(store)
}

fn crew_dir(state: &Path, crew: &str) -> PathBuf {
    state.join("crews").join(crew)
}

fn bindings_dir(state: &Path) -> PathBuf {
    state.join("crew-bindings")
}

// ---------------------------------------------------------------- binding

#[derive(Debug, Clone, PartialEq)]
pub struct Binding {
    pub crew: String,
    pub template: String,
    pub workspace: PathBuf,
    pub memory_store: String,
    pub memory_dir: PathBuf,
    pub model: Option<String>,
    pub backend: Option<String>,
}

fn slug(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

fn nonempty(o: &Option<String>) -> Option<String> {
    o.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest);
        }
    }
    PathBuf::from(p)
}

/// Resolve a crew by key. An unknown name is refused (deny-by-default) with the available list.
pub fn resolve(settings: &CrewSettings, state: &Path, name: &str) -> Result<Binding> {
    let name = name.trim();
    let Some(def) = settings.crews.get(name) else {
        bail!(
            "unknown crew '{name}' (available: {})",
            settings.available()
        );
    };
    let store = nonempty(&def.memory_store).unwrap_or_else(|| name.to_string());
    valid_name(&store).with_context(|| format!("crew '{name}': memory store `{store}`"))?;
    let workspace = match nonempty(&def.workspace) {
        None => state.join(format!("workspace-member-{}", slug(name))),
        Some(w) if w.contains('/') || w.contains('\\') || w.starts_with('~') => expand_home(&w),
        Some(w) => state.join(format!("workspace-{}", slug(&w))),
    };
    Ok(Binding {
        crew: name.to_string(),
        template: nonempty(&def.agent).unwrap_or_else(|| crate::agents::DEFAULT_AGENT_NAME.into()),
        workspace,
        memory_dir: memory_dir(state, &store),
        memory_store: store,
        model: nonempty(&def.model),
        backend: nonempty(&def.backend),
    })
}

/// Side file for a session: crew identity, private memory, model pin, tools it must not hold.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionBinding {
    pub crew: Option<String>,
    pub memory_dir: Option<PathBuf>,
    pub model: Option<String>,
    /// Extra system-prompt text (channel identity, ...).
    pub identity: Option<String>,
    pub blocked_tools: Vec<String>,
}

fn binding_path(root: &Path, sid: &str) -> Option<PathBuf> {
    if sid.is_empty() || sid.contains('/') || sid.contains('\\') || sid.contains("..") {
        return None;
    }
    Some(bindings_dir(&state_dir(root)).join(format!("{sid}.json")))
}

/// The session's binding, if any (read fail-soft: a damaged file reads as no binding).
pub fn session_binding(sessions_root: &Path, sid: &str) -> Option<SessionBinding> {
    let p = binding_path(sessions_root, sid)?;
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

pub fn write_session_binding(sessions_root: &Path, sid: &str, b: &SessionBinding) -> Result<()> {
    let p = binding_path(sessions_root, sid).ok_or_else(|| anyhow!("bad session id"))?;
    atomic_write(&p, &serde_json::to_vec_pretty(b)?)
}

/// Read-modify-write the binding of a session.
pub fn update_session_binding(
    sessions_root: &Path,
    sid: &str,
    f: impl FnOnce(&mut SessionBinding),
) -> Result<()> {
    let mut b = session_binding(sessions_root, sid).unwrap_or_default();
    f(&mut b);
    write_session_binding(sessions_root, sid, &b)
}

/// True when `name` is on the blocklist (exact name, or `prefix*`).
pub fn is_blocked(blocked: &[String], name: &str) -> bool {
    blocked.iter().any(|b| match b.strip_suffix('*') {
        Some(p) => name.starts_with(p),
        None => b == name,
    })
}

/// The crew member's identity paragraph appended to the system prompt.
pub fn identity_section(b: &SessionBinding) -> Option<String> {
    let mut s = String::new();
    if let Some(c) = &b.crew {
        s.push_str(&format!(
            "\n# Crew identity\nYou are the crew member `{c}`. Your memory is private to you: facts you \
             `remember` are stored in your own store and global memory is not shown to you.\n"
        ));
    }
    if let Some(i) = &b.identity {
        s.push('\n');
        s.push_str(i);
        s.push('\n');
    }
    // `<state>/memory-stores/<store>` -> `<state>`: the member's rules and briefing live beside it.
    if let (Some(c), Some(state)) = (
        &b.crew,
        b.memory_dir
            .as_deref()
            .and_then(|m| m.parent())
            .and_then(|m| m.parent()),
    ) {
        if let Some(p) = members::member_prompt(state, c) {
            s.push_str(&p);
        }
    }
    (!s.is_empty()).then_some(s)
}

/// Record a routing/run activity row for a crew (`via` = select_crew | spawn | message).
pub fn record_activity(state: &Path, crew: &str, row: Value) {
    let mut row = row;
    if let Value::Object(m) = &mut row {
        m.insert("ts".into(), json!(chrono::Utc::now().to_rfc3339()));
    }
    let _ = append_line(
        &crew_dir(state, crew).join("activity.jsonl"),
        &row.to_string(),
    );
}

pub fn read_activity(state: &Path, crew: &str) -> Vec<Value> {
    std::fs::read_to_string(crew_dir(state, crew).join("activity.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Create a session bound to crew `name` (the `crew:<name>` agent spelling in
/// `Engine::new_session`): the template's agent and backend, the crew's own workspace as cwd,
/// private memory store, model pin.
pub fn new_crew_session(
    engine: &Engine,
    name: &str,
    cwd: &Path,
) -> Result<crate::store::sessions::SessionMeta> {
    let settings = CrewSettings::load(cwd);
    let state = state_dir(engine.sessions().root());
    let b = resolve(&settings, &state, name)?;
    let agent: AgentConfig = engine
        .load_agent(cwd, &b.template)
        .with_context(|| format!("crew '{name}': template agent `{}`", b.template))?;
    std::fs::create_dir_all(&b.workspace)
        .with_context(|| format!("create workspace {}", b.workspace.display()))?;
    std::fs::create_dir_all(&b.memory_dir)
        .with_context(|| format!("create memory store {}", b.memory_dir.display()))?;
    let backend = b
        .backend
        .clone()
        .or_else(|| agent.backend.clone())
        .unwrap_or_else(|| engine.config().backend.clone());
    let meta = engine
        .sessions()
        .create(&agent.name, &backend, &b.workspace)?;
    write_session_binding(
        engine.sessions().root(),
        &meta.id,
        &SessionBinding {
            crew: Some(b.crew.clone()),
            memory_dir: Some(b.memory_dir.clone()),
            model: b.model.clone(),
            ..Default::default()
        },
    )?;
    record_activity(&state, &b.crew, json!({"via": "spawn", "session": meta.id}));
    if let Some(m) = crate::crewlog_emit::MemberSink::new(
        &crate::crewlog_emit::root_beside_sessions(engine.sessions().root()),
        &b.crew,
    ) {
        m.binding(&meta.id);
    }
    Ok(meta)
}

// ---------------------------------------------------------------- select_crew

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .map(String::from)
        .collect()
}

/// Score how well `task` matches the crew's free-text `triggers`: whole-phrase hits count most,
/// then shared words. 0 = no match.
pub fn trigger_score(triggers: &str, task: &str) -> usize {
    let t = task.to_lowercase();
    let tw: std::collections::HashSet<String> = words(task).into_iter().collect();
    triggers
        .split([',', ';', '\n'])
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .map(|p| {
            if t.contains(&p) {
                3 + words(&p).len()
            } else {
                words(&p).iter().filter(|w| tw.contains(*w)).count()
            }
        })
        .sum()
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn redact_reason(s: &str, state: &Path) -> String {
    crate::redact::redact(&s.replace(&*state.to_string_lossy(), "<home>"))
}

/// `select_crew`: roster (no `crew`), `route_crew` (`task`), or bind (`crew`). Answers JSON.
pub fn do_select_crew(
    settings: &CrewSettings,
    state: &Path,
    session_id: Option<&str>,
    input: &Value,
) -> Value {
    let default = settings.default_agent.as_deref();
    let is_default = |k: &str| default == Some(k);
    let get = |k: &str| {
        input
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let mode = get("mode");
    if mode == Some("route_crew")
        || (mode.is_none() && get("task").is_some() && get("crew").is_none())
    {
        let Some(task) = get("task") else {
            return json!({"error": "task must be a non-empty string"});
        };
        let mut scored: Vec<(usize, &String, &CrewDef)> = settings
            .crews
            .iter()
            .filter(|(k, d)| !is_default(k) && !d.triggers.trim().is_empty())
            .map(|(k, d)| (trigger_score(&d.triggers, task), k, d))
            .filter(|(s, _, _)| *s > 0)
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        let mut matches = vec![];
        let mut unavailable = vec![];
        for (score, k, d) in scored {
            let entry = |extra: Value| {
                let mut v = extra;
                if let (Some(l), Value::Object(m)) = (d.label(k), &mut v) {
                    m.insert("display_name".into(), json!(l));
                }
                v
            };
            match resolve(settings, state, k) {
                Ok(b) => matches.push(entry(json!({
                    "crew": k, "score": score, "description": d.description,
                    "memory_store": b.memory_store
                }))),
                Err(e) => unavailable.push(entry(json!({
                    "crew": k, "reason": clip(&redact_reason(&format!("{e:#}"), state), 200)
                }))),
            }
        }
        return json!({
            "task": clip(task, 200),
            "default_agent": default,
            "matches": matches,
            "unavailable": unavailable,
            "guidance": SELECT_GUIDANCE,
        });
    }
    match get("crew") {
        None => {
            let crews: Vec<Value> = settings
                .crews
                .iter()
                .filter(|(k, d)| !is_default(k) && !d.triggers.trim().is_empty())
                .map(|(k, d)| {
                    let mut v = json!({"name": k, "triggers": d.triggers.trim()});
                    if let (Some(l), Value::Object(m)) = (d.label(k), &mut v) {
                        m.insert("display_name".into(), json!(l));
                    }
                    v
                })
                .collect();
            json!({"default_agent": default, "crews": crews, "guidance": SELECT_GUIDANCE})
        }
        Some(name) => {
            // A label passed as `crew=` maps back to its key.
            let key = settings
                .crews
                .iter()
                .find(|(k, d)| k.as_str() == name || d.label(k).as_deref() == Some(name))
                .map(|(k, _)| k.clone());
            let Some(key) = key else {
                return json!({
                    "error": format!("unknown crew '{name}'"),
                    "available": settings.available(),
                });
            };
            match resolve(settings, state, &key) {
                Ok(b) => {
                    if let Some(s) = session_id {
                        record_activity(
                            state,
                            &key,
                            json!({"via": "select_crew", "decided_in": s}),
                        );
                    }
                    json!({"crew": key, "bound": {
                        "kiro_agent": b.template,
                        "workspace": b.workspace.to_string_lossy(),
                        "memory_store": b.memory_store,
                        "model": b.model.clone().unwrap_or_default(),
                    }})
                }
                Err(e) => json!({
                    "crew": key,
                    "error": clip(&redact_reason(&format!("{e:#}"), state), 200),
                }),
            }
        }
    }
}

pub struct SelectCrewTool {
    pub state: PathBuf,
    pub cwd: PathBuf,
    pub session_id: String,
}

#[async_trait]
impl ExtraTool for SelectCrewTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "select_crew".into(),
            description: "Pick the crew whose triggers match a task. No arguments lists the roster; `task` ranks \
                          matching crews (route_crew); `crew` binds one and returns its template, workspace and \
                          memory store. Binding is intent: delegate with spawn_run(crew=...) or crew_message."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "task": {"type": "string", "description": "Task to route (ranks matching crews)."},
                "crew": {"type": "string", "description": "Crew name to bind."},
                "mode": {"type": "string", "enum": ["route_crew"]}
            }}),
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let settings = CrewSettings::load(&self.cwd);
        let v = do_select_crew(&settings, &self.state, Some(&self.session_id), &input);
        if v.get("error").is_some() {
            ToolOutput::err(v.to_string())
        } else {
            ToolOutput::ok(v.to_string())
        }
    }
}

// ---------------------------------------------------------------- members (standing threads)

fn thread_file(state: &Path, crew: &str) -> PathBuf {
    crew_dir(state, crew).join("thread.json")
}

/// The member's standing thread session: created on first use, then reused. `caller` becomes the
/// creator (so the caller's `session_*` tools may drive it).
pub fn thread_session(
    engine: &Engine,
    name: &str,
    cwd: &Path,
    caller: Option<&str>,
) -> Result<crate::store::sessions::SessionMeta> {
    let state = state_dir(engine.sessions().root());
    valid_name(name)?;
    let tf = thread_file(&state, name);
    let _g = FileLock::acquire(&tf)?;
    if let Some(sid) = std::fs::read_to_string(&tf)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("session").and_then(Value::as_str).map(String::from))
    {
        if let Ok(m) = engine.sessions().meta(&sid) {
            if !m.closed {
                return Ok(m);
            }
        }
    }
    let m = new_crew_session(engine, name, cwd)?;
    let caller = caller.map(String::from);
    let m = engine.sessions().update_meta(&m.id, |x| {
        x.title = format!("crew member: {name}");
        x.created_by = caller;
    })?;
    atomic_write(&tf, json!({"session": m.id}).to_string().as_bytes())?;
    Ok(m)
}

/// Outcome of a message to a member.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
    pub session: String,
    pub result: String,
    /// True when the member was idle and a turn was started for the message.
    pub started: bool,
}

/// Message a Crew Member through its thread with the session-send semantics: an idle member starts
/// a turn, a busy one takes the message queued or steered into the running turn.
pub fn message_member(
    engine: &Engine,
    name: &str,
    text: &str,
    mode: SendMode,
    cwd: &Path,
    caller: Option<&str>,
) -> Result<Delivery> {
    let m = thread_session(engine, name, cwd, caller)?;
    let text = crate::redact::redact(text);
    if members::is_paused(&state_dir(engine.sessions().root()), name) {
        let n = lifecycle::global()
            .enqueue(&m.id, &text, caller)
            .map_err(|e| anyhow!(e))?;
        return Ok(Delivery {
            session: m.id,
            result: format!("member is paused: queued at position {n} until `crew resume {name}`"),
            started: false,
        });
    }
    match lifecycle::global()
        .send(&m.id, &text, mode, caller)
        .map_err(|e| anyhow!(e))?
    {
        SendOutcome::Steered => Ok(Delivery {
            session: m.id,
            result: "steered into the running turn".into(),
            started: false,
        }),
        SendOutcome::Queued(n) => Ok(Delivery {
            session: m.id,
            result: format!("queued at position {n}"),
            started: false,
        }),
        SendOutcome::Idle => {
            crate::session_tools::dispatch_background(engine, &m.id, &text);
            Ok(Delivery {
                session: m.id,
                result: "member was idle: started a turn".into(),
                started: true,
            })
        }
    }
}

pub struct CrewMessageTool {
    pub engine: Engine,
    pub cwd: PathBuf,
    pub session_id: String,
}

#[async_trait]
impl ExtraTool for CrewMessageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "crew_message".into(),
            description: "Message a Crew Member (a crew's standing thread). An idle member starts a turn; a busy \
                          one gets the message queued or steered. Read the answer with session_read_message on \
                          the returned session id."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "crew": {"type": "string"},
                "message": {"type": "string"},
                "mode": {"type": "string", "enum": ["queue", "steer"], "description": "default steer"}
            }, "required": ["crew", "message"]}),
        }
    }
    fn requires_approval(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let (Some(crew), Some(msg)) = (
            input.get("crew").and_then(Value::as_str),
            input.get("message").and_then(Value::as_str),
        ) else {
            return ToolOutput::err("`crew` and `message` are required");
        };
        let mode = input
            .get("mode")
            .and_then(Value::as_str)
            .and_then(SendMode::parse)
            .unwrap_or(SendMode::Steer);
        match message_member(
            &self.engine,
            crew,
            msg,
            mode,
            &self.cwd,
            Some(&self.session_id),
        ) {
            Ok(d) => ToolOutput::ok(
                json!({"ok": true, "crew": crew, "session": d.session, "result": d.result})
                    .to_string(),
            ),
            Err(e) => ToolOutput::err(format!("{e:#}")),
        }
    }
}

/// Crew-mode tools for a session, offered only when crews are configured.
pub fn tools(engine: &Engine, session_id: &str, cwd: &Path) -> Vec<std::sync::Arc<dyn ExtraTool>> {
    let settings = CrewSettings::load(cwd);
    if settings.crews.is_empty() {
        return vec![];
    }
    vec![
        std::sync::Arc::new(members::UpdateSelfTool {
            sessions_root: engine.sessions().root().to_path_buf(),
            session: session_id.to_string(),
            config_path: None,
        }),
        std::sync::Arc::new(SelectCrewTool {
            state: state_dir(engine.sessions().root()),
            cwd: cwd.to_path_buf(),
            session_id: session_id.to_string(),
        }),
        std::sync::Arc::new(CrewMessageTool {
            engine: engine.clone(),
            cwd: cwd.to_path_buf(),
            session_id: session_id.to_string(),
        }),
    ]
}

/// Map a `crew` tool argument onto the agent spelling `Engine::new_session` understands.
pub fn agent_for(input: &Value, fallback: &str) -> String {
    match input
        .get("crew")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(c) => format!("{PREFIX}{c}"),
        None => fallback.to_string(),
    }
}

// ---------------------------------------------------------------- conductor

pub const CONDUCTOR_PROMPT: &str = "\
You are the dev-team conductor. You do not do the work yourself: you split a goal into tasks, dispatch each \
to the right crew member or subagent, watch their progress, answer their questions and combine the results.

How to conduct:
- `select_crew` with no arguments lists the roster; with `task` it ranks crews whose triggers match. Select a \
crew only when its triggers clearly match; otherwise use a plain subagent.
- `spawn_run` / `run_spawn` (background; results arrive as completion events, or `run_wait`) or `spawn_sub_agents` (blocking) with `crew=<name>` run a task on a crew's \
own template, workspace and private memory. Prompts must be self-contained: workers do not see this chat.
- `crew_message` talks to a crew member's standing thread; for a busy worker use steer. Read replies with \
`session_read_message`. Follow-ups to a running worker should steer, not queue behind its current turn: send every follow-up to \
a worker with mode steer (`session_send` / `crew_message` / `spawn_steer`).
- Keep a short ledger of what was dispatched, what returned and what is outstanding (`ledger_record`). \
Do not declare the goal done until every dispatched task has reported back and its result was checked.
- Ask the person only when a worker is genuinely blocked on a decision only they can make.";

pub fn conductor_agent() -> AgentConfig {
    AgentConfig {
        name: CONDUCTOR_NAME.into(),
        description:
            "Conductor: dispatches work to crews and subagents and reports the combined result"
                .into(),
        prompt: CONDUCTOR_PROMPT.into(),
        ..Default::default()
    }
}

// ---------------------------------------------------------------- config editing + CLI

/// The user's `config.toml` path for `crew add/rm`.
fn edit_config(f: impl FnOnce(&mut toml::Table) -> Result<()>) -> Result<()> {
    let path = crate::paths::config_file();
    let _g = FileLock::acquire(&path)?;
    let mut t = match std::fs::read_to_string(&path) {
        Ok(s) => s.parse::<toml::Table>().context("parse config.toml")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e.into()),
    };
    f(&mut t)?;
    atomic_write(&path, toml::to_string_pretty(&t)?.as_bytes())
}

pub fn add_crew_to(t: &mut toml::Table, name: &str, def: &CrewDef) -> Result<()> {
    valid_name(name)?;
    let entry = toml::Value::try_from(def)?;
    let crews = t
        .entry("crews")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(crews) = crews else {
        bail!("`crews` in config.toml is not a table");
    };
    crews.insert(name.to_string(), entry);
    Ok(())
}

pub fn remove_crew_from(t: &mut toml::Table, name: &str) -> bool {
    match t.get_mut("crews") {
        Some(toml::Value::Table(c)) => c.remove(name).is_some(),
        _ => false,
    }
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum CrewCmd {
    /// List configured crews.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show one crew's resolved binding.
    Show { name: String },
    /// Add or replace a crew in config.toml.
    Add {
        name: String,
        /// Agent template (default dev-team).
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, default_value = "")]
        triggers: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        memory_store: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        display_name: Option<String>,
    },
    /// Change fields of an existing crew; an empty value (`--model=`) clears the field.
    Update {
        name: String,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        triggers: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        memory_store: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        backend: Option<String>,
        #[arg(long)]
        session_color: Option<String>,
        /// true or false.
        #[arg(long)]
        show_sessions_in_list: Option<String>,
    },
    /// Stop the member's current turn and workers; heartbeat, cron and goal check-ins skip it and
    /// messages queue until `crew resume`.
    Pause { name: String },
    /// Resume a paused member.
    Resume { name: String },
    /// Permanent per-member rules (list, `add TEXT`, `rm N`).
    Rules {
        name: String,
        #[command(subcommand)]
        action: Option<RulesAction>,
    },
    /// Show or set the member's self-maintained briefing.
    Briefing {
        name: String,
        /// New briefing text (omit to show).
        text: Vec<String>,
    },
    /// A conductor root's workers (tree, state, work item).
    Workers { root: String },
    /// A conductor root's lanes and hand-offs in time order.
    Timeline { root: String },
    /// Steer a worker session now (a conductor's follow-ups to a worker are always steers).
    Steer {
        worker: String,
        message: Vec<String>,
    },
    /// Named groupings of crews.
    Team {
        #[command(subcommand)]
        cmd: TeamCmd,
    },
    /// Remove a crew from config.toml.
    Rm { name: String },
    /// Roster, or rank crews for `--task`, or bind one with `--crew` (the select_crew tool).
    Select {
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        crew: Option<String>,
    },
    /// Run a one-shot task as a crew (isolated session on its workspace, private memory).
    Run { name: String, prompt: Vec<String> },
    /// Message a Crew Member's standing thread and print its reply.
    Message {
        name: String,
        message: Vec<String>,
        /// Do not wait for the reply when the member is idle.
        #[arg(long)]
        no_wait: bool,
        /// Cut into a running turn instead of queueing behind it.
        #[arg(long)]
        steer: bool,
    },
    /// Show a Crew Member's thread session and recent activity.
    Thread { name: String },
    /// A crew's private memory store: list or add a fact.
    Memory {
        name: String,
        /// Fact to add (omit to list).
        add: Vec<String>,
    },
    /// Run the conductor on a goal.
    Conduct { goal: Vec<String> },
}

pub async fn run_cmd(cmd: CrewCmd, engine: Engine, cwd: &Path) -> Result<()> {
    let settings = CrewSettings::load(cwd);
    let state = state_dir(engine.sessions().root());
    for w in &settings.warnings {
        eprintln!("warning: {w}");
    }
    match cmd {
        CrewCmd::List { json } => {
            if json {
                let v: Vec<Value> = settings
                    .crews
                    .iter()
                    .map(|(k, d)| json!({"name": k, "def": d}))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else if settings.crews.is_empty() {
                println!("no crews configured (dev-team crew add <name> ...)");
            } else {
                for (k, d) in &settings.crews {
                    let tag = if settings.default_agent.as_deref() == Some(k) {
                        " [default]"
                    } else {
                        ""
                    };
                    println!("{k}{tag}  triggers: {}", d.triggers.trim());
                }
            }
        }
        CrewCmd::Show { name } => {
            let b = resolve(&settings, &state, &name)?;
            if members::is_paused(&state, &name) {
                println!("status: paused");
            }
            println!(
                "crew: {}\nagent: {}\nworkspace: {}\nmemory store: {} ({})\nmodel: {}",
                b.crew,
                b.template,
                b.workspace.display(),
                b.memory_store,
                b.memory_dir.display(),
                b.model.as_deref().unwrap_or("-")
            );
        }
        CrewCmd::Add {
            name,
            agent,
            triggers,
            description,
            workspace,
            memory_store,
            model,
            display_name,
        } => {
            let def = CrewDef {
                agent,
                description,
                triggers,
                workspace,
                memory_store,
                model,
                display_name,
                ..Default::default()
            };
            if let Some(s) = nonempty(&def.memory_store) {
                valid_name(&s)?;
            }
            edit_config(|t| add_crew_to(t, &name, &def))?;
            println!("crew `{name}` saved");
        }
        CrewCmd::Update {
            name,
            agent,
            triggers,
            description,
            workspace,
            memory_store,
            model,
            display_name,
            backend,
            session_color,
            show_sessions_in_list,
        } => {
            let patch = CrewPatch {
                agent,
                description,
                triggers,
                workspace,
                memory_store,
                model,
                display_name,
                backend,
                session_color,
                show_sessions_in_list,
            };
            let mut changed = vec![];
            edit_config(|t| {
                changed = members::update_crew(t, &name, &patch)?;
                Ok(())
            })?;
            if !changed.is_empty() {
                if let Some(m) = crate::crewlog_emit::MemberSink::new(
                    &crate::crewlog_emit::root_beside_sessions(engine.sessions().root()),
                    &name,
                ) {
                    m.config(json!({"name": name}), &changed);
                    crate::crewlog_emit::flush_all(std::time::Duration::from_secs(3));
                }
            }
            if changed.is_empty() {
                println!("crew `{name}`: nothing changed");
            } else {
                println!("crew `{name}` updated: {}", changed.join(", "));
            }
        }
        CrewCmd::Pause { name } => {
            let n = members::pause(&engine, &name, cwd)?;
            println!("crew `{name}` paused ({n} worker run(s) cancelled)");
        }
        CrewCmd::Resume { name } => {
            if members::resume(&engine, &name)? {
                println!("crew `{name}` resumed");
                // Messages that queued while paused run now (the turn drains the rest).
                if let Ok(m) = thread_session(&engine, &name, cwd, Some("cli")) {
                    if !lifecycle::global().is_live(&m.id) {
                        if let Some(q) = lifecycle::global().pop_queued(&m.id) {
                            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                            let drain =
                                tokio::spawn(async move { while rx.recv().await.is_some() {} });
                            let r = engine.run_turn(&m.id, &q.text, tx).await;
                            drain.abort();
                            println!("{}", r?.text.trim());
                        }
                    }
                }
            } else {
                println!("crew `{name}` was not paused");
            }
        }
        CrewCmd::Rules { name, action } => members::run_rules(&engine, &name, action, cwd)?,
        CrewCmd::Briefing { name, text } => {
            if !settings.crews.contains_key(&name) {
                bail!("unknown crew '{name}'");
            }
            if text.is_empty() {
                println!("{}", members::briefing(&state, &name));
            } else {
                members::set_briefing(&state, &name, &text.join(" "))?;
                println!("briefing saved");
            }
        }
        CrewCmd::Team { cmd } => members::run_team(cmd).await?,
        CrewCmd::Workers { root } => println!("{}", members::render_workers(&engine, &root)?),
        CrewCmd::Timeline { root } => println!("{}", members::render_timeline(&engine, &root)?),
        CrewCmd::Steer { worker, message } => {
            let text = crate::redact::redact(&message.join(" "));
            if text.trim().is_empty() {
                bail!("empty message");
            }
            let id = engine.sessions().resolve(&worker)?;
            match lifecycle::global()
                .send(&id, &text, SendMode::Steer, Some("cli"))
                .map_err(|e| anyhow!(e))?
            {
                SendOutcome::Steered => println!("steered into the running turn"),
                SendOutcome::Queued(n) => println!("queued at position {n}"),
                SendOutcome::Idle => {
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
                    let r = engine.run_turn(&id, &text, tx).await;
                    drain.abort();
                    println!("{}", r?.text.trim());
                }
            }
        }
        CrewCmd::Rm { name } => {
            let mut removed = false;
            edit_config(|t| {
                removed = remove_crew_from(t, &name);
                Ok(())
            })?;
            if !removed {
                bail!("unknown crew '{name}'");
            }
            println!("crew `{name}` removed (its memory store and thread are kept)");
        }
        CrewCmd::Select { task, crew } => {
            let mut input = json!({});
            if let Some(t) = task {
                input["task"] = json!(t);
            }
            if let Some(c) = crew {
                input["crew"] = json!(c);
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&do_select_crew(&settings, &state, None, &input))?
            );
        }
        CrewCmd::Run { name, prompt } => {
            let prompt = prompt.join(" ");
            if prompt.trim().is_empty() {
                bail!("empty prompt");
            }
            let r = engine
                .spawn_run(&format!("{PREFIX}{name}"), &prompt, cwd, None)
                .await?;
            println!("{}", r.text.trim());
            eprintln!("(session {})", r.session_id);
        }
        CrewCmd::Message {
            name,
            message,
            no_wait,
            steer,
        } => {
            let text = message.join(" ");
            if text.trim().is_empty() {
                bail!("empty message");
            }
            let mode = if steer {
                SendMode::Steer
            } else {
                SendMode::Queue
            };
            let m = thread_session(&engine, &name, cwd, Some("cli"))?;
            let idle = !lifecycle::global().is_live(&m.id);
            // A paused member queues the message (message_member) instead of answering.
            let paused = members::is_paused(&state, &name);
            if idle && !no_wait && !paused {
                // Idle: run the turn here and print the reply.
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
                let r = engine
                    .run_turn(&m.id, &crate::redact::redact(&text), tx)
                    .await;
                drain.abort();
                println!("{}", r?.text.trim());
            } else {
                let d = message_member(&engine, &name, &text, mode, cwd, Some("cli"))?;
                println!("{} (session {})", d.result, d.session);
            }
        }
        CrewCmd::Thread { name } => {
            let m = thread_session(&engine, &name, cwd, Some("cli"))?;
            println!("thread session: {}", m.id);
            let st = lifecycle::global().status(&m.id);
            println!("queue depth: {}", st.queue_depth);
            for a in read_activity(&state, &name).iter().rev().take(10).rev() {
                println!("  {a}");
            }
        }
        CrewCmd::Memory { name, add } => {
            let b = resolve(&settings, &state, &name)?;
            let store = crate::store::memory::MemoryStore::new(&b.memory_dir);
            if add.is_empty() {
                for e in store.list()? {
                    println!("{}  [{}] {}", e.id, e.kind, e.text);
                }
            } else {
                let e = store.add("fact", &add.join(" "), vec![], None)?;
                println!("saved {} to store `{}`", e.id, b.memory_store);
            }
        }
        CrewCmd::Conduct { goal } => {
            let goal = goal.join(" ");
            if goal.trim().is_empty() {
                bail!("empty goal");
            }
            let meta = engine.new_session(Some(settings.conductor()), cwd)?;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            let r = engine.run_turn(&meta.id, &goal, tx).await;
            drain.abort();
            println!("{}", r?.text.trim());
            eprintln!("(conductor session {})", meta.id);
        }
    }
    Ok(())
}

pub use members::{worker_tree, CrewPatch, RulesAction, TeamCmd};
pub(crate) mod members;
#[cfg(test)]
mod tests;

/// Err when `session` is a paused crew member's (used by the heartbeat/cron/task runners).
pub fn check_session_not_paused(engine: &Engine, session: Option<&str>) -> Result<()> {
    members::check_not_paused(engine, session)
}
