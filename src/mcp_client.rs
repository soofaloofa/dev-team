//! MCP client: stdio and streamable-HTTP transports, JSON-RPC `initialize` / `tools/list` /
//! `tools/call`, and `mcp__<server>__<tool>` exposure to the agent loop as [`ExtraTool`]s (so every
//! call goes through `LocalTools`' approval gate).
//!
//! * Servers come from `config.toml` (`[mcp_servers.<name>]`), the project's `.mcp.json` (only after
//!   `dev-team mcp approve <name>`), and the agent spec's `mcpServers`; later sources win by name.
//! * Each server entry may carry `surfaces = ["bedrock", "claude"]` to restrict where it mounts.
//! * Stdio children are `kill_on_drop`; a dead server is respawned lazily with exponential backoff, and a
//!   replacement is adopted only if its tool surface is compatible with what the session was told.
//! * Consecutive failed connections are counted in `store::mcp_quarantine`; a quarantined server is not
//!   spawned again until its launch changes, `mcp quarantine-clear`, or a successful probe.
//! * On the `claude` backend the same (filtered) servers are handed to `claude --mcp-config`.
use crate::agents::AgentConfig;
use crate::config::Config;
use crate::store::mcp_quarantine::{QuarantineStore, Verdict};
use crate::tools::builtin::{ExtraTool, MAX_OUTPUT_CHARS};
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex};

pub const CLIENT_PROTOCOL: &str = "2025-03-26";
/// Env var carrying the filtered server set (as `mcpServers` JSON) from the engine to the claude backend.
pub const ENV_SERVERS: &str = "DEV_TEAM_MCP_SERVERS";
pub const SURFACE_BEDROCK: &str = "bedrock";
pub const SURFACE_CLAUDE: &str = "claude";
/// Reserved: dev-team's own crew-tool server on the claude backend.
pub const RESERVED_NAME: &str = "dev-team";
const TOOL_NAME_MAX: usize = 64;
const MAX_TOOLS_PER_SERVER: usize = 2000;
const MAX_LIST_PAGES: usize = 50;
const MAX_HTTP_BODY: usize = 16 * 1024 * 1024;
const DEFAULT_STARTUP: Duration = Duration::from_secs(30);
const DEFAULT_CALL: Duration = Duration::from_secs(120);

// ------------------------------------------------------------------------------------------------
// Errors
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum McpError {
    /// The server answered with a JSON-RPC error ("refused": it started and spoke).
    Rpc {
        code: i64,
        message: String,
    },
    /// Spawn failure, broken pipe, exit, HTTP failure, malformed reply.
    Transport(String),
    Timeout,
    /// HTTP 401/403: the server wants credentials.
    Auth(String),
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            McpError::Rpc { code, message } => write!(f, "server error {code}: {message}"),
            McpError::Transport(m) => write!(f, "{m}"),
            McpError::Timeout => write!(f, "timed out"),
            McpError::Auth(m) => write!(f, "needs authentication: {m}"),
        }
    }
}
impl std::error::Error for McpError {}

/// How a failed attempt moves the quarantine counter.
pub fn verdict_for_error(e: &McpError) -> Verdict {
    match e {
        McpError::Rpc { .. } | McpError::Auth(_) => Verdict::Neutral,
        McpError::Transport(m) => Verdict::Failed(m.clone()),
        McpError::Timeout => Verdict::Failed("timed out".into()),
    }
}

// ------------------------------------------------------------------------------------------------
// Server specs
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    Config,
    Project,
    Agent,
    /// `<home>/mcp.json`.
    User,
    /// An enabled Agent Plugin's `mcp.json`.
    Plugin,
}

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Origin::Config => "config",
            Origin::Project => "project",
            Origin::Agent => "agent",
            Origin::User => "user",
            Origin::Plugin => "plugin",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServerSpec {
    pub name: String,
    pub transport: Transport,
    pub origin: Origin,
    pub disabled: bool,
    /// Handshake + `tools/list` budget.
    pub startup_timeout: Duration,
    /// Per `tools/call` budget.
    pub timeout: Duration,
    /// Surfaces (`bedrock`, `claude`) this server may mount on; `None` = all.
    pub surfaces: Option<Vec<String>>,
    /// Allow-list of tool names (globs); `None` = all.
    pub tools: Option<Vec<String>>,
    pub disabled_tools: Vec<String>,
    /// Tools that never need approval (`autoApprove`, globs, `*` = all).
    pub auto_approve: Vec<String>,
    /// Believe `annotations.readOnlyHint` (keeps such tools available in readonly mode, no approval).
    pub trust_annotations: bool,
    /// False for project servers that have not been approved yet.
    pub approved: bool,
}

/// `${VAR}` / `${VAR:-default}` expansion; unset variables expand to the default or "".
pub fn expand_vars(s: &str, get: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        match after.find('}') {
            Some(j) => {
                let inner = &after[..j];
                let (var, default) = match inner.split_once(":-") {
                    Some((v, d)) => (v, Some(d)),
                    None => (inner, None),
                };
                let val = get(var)
                    .filter(|v| !v.is_empty())
                    .or_else(|| default.map(String::from))
                    .unwrap_or_default();
                out.push_str(&val);
                rest = &after[j + 1..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn str_list(v: Option<&Value>) -> Option<Vec<String>> {
    match v? {
        Value::String(s) => Some(vec![s.clone()]),
        Value::Array(a) => Some(
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect(),
        ),
        _ => None,
    }
}

fn pick<'a>(o: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| o.get(*k))
}

impl ServerSpec {
    pub fn parse(name: &str, v: &Value, origin: Origin) -> Result<Self> {
        Self::parse_with(name, v, origin, &|k| std::env::var(k).ok())
    }

    pub fn parse_with(
        name: &str,
        v: &Value,
        origin: Origin,
        get: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let o = v
            .as_object()
            .ok_or_else(|| anyhow!("server `{name}`: entry must be an object"))?;
        let _ = o;
        let ex = |s: &str| expand_vars(s, get);
        let kind = v
            .get("type")
            .and_then(Value::as_str)
            .map(|s| s.to_ascii_lowercase());
        let transport = if let Some(url) = v.get("url").and_then(Value::as_str) {
            if matches!(kind.as_deref(), Some("sse")) {
                bail!(
                    "server `{name}`: legacy SSE transport is not supported (use streamable HTTP)"
                );
            }
            let mut headers = BTreeMap::new();
            if let Some(h) = v.get("headers").and_then(Value::as_object) {
                for (k, val) in h {
                    if let Some(s) = val.as_str() {
                        headers.insert(k.clone(), ex(s));
                    }
                }
            }
            let url = ex(url);
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                bail!("server `{name}`: url must be http(s)");
            }
            Transport::Http { url, headers }
        } else if let Some(cmd) = v.get("command").and_then(Value::as_str) {
            if matches!(
                kind.as_deref(),
                Some("http" | "streamable-http" | "streamable_http" | "sse")
            ) {
                bail!(
                    "server `{name}`: type `{}` needs a `url`",
                    kind.unwrap_or_default()
                );
            }
            let args = str_list(v.get("args"))
                .unwrap_or_default()
                .iter()
                .map(|a| ex(a))
                .collect();
            let mut env = BTreeMap::new();
            if let Some(e) = v.get("env").and_then(Value::as_object) {
                for (k, val) in e {
                    let s = match val {
                        Value::String(s) => ex(s),
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        _ => continue,
                    };
                    env.insert(k.clone(), s);
                }
            }
            let cwd = v
                .get("cwd")
                .and_then(Value::as_str)
                .map(|s| PathBuf::from(ex(s)));
            if cmd.trim().is_empty() {
                bail!("server `{name}`: empty command");
            }
            Transport::Stdio {
                command: ex(cmd),
                args,
                env,
                cwd,
            }
        } else {
            bail!("server `{name}`: needs `command` (stdio) or `url` (http)");
        };
        let secs = |keys: &[&str], ms_keys: &[&str], default: Duration| {
            if let Some(n) = pick(v, keys).and_then(Value::as_f64) {
                return Duration::from_secs_f64(n.max(0.1));
            }
            if let Some(n) = pick(v, ms_keys).and_then(Value::as_f64) {
                return Duration::from_millis(n.max(100.0) as u64);
            }
            default
        };
        Ok(ServerSpec {
            name: name.to_string(),
            transport,
            origin,
            disabled: v.get("disabled").and_then(Value::as_bool).unwrap_or(false),
            startup_timeout: secs(
                &["startup_timeout_secs", "startupTimeoutSecs"],
                &["startupTimeout"],
                DEFAULT_STARTUP,
            ),
            timeout: secs(&["timeout_secs", "timeoutSecs"], &["timeout"], DEFAULT_CALL),
            surfaces: str_list(pick(v, &["surfaces", "backends"]))
                .map(|l| l.into_iter().map(|s| s.to_ascii_lowercase()).collect()),
            tools: str_list(pick(v, &["tools", "allowedTools", "allowed_tools"])),
            disabled_tools: str_list(pick(v, &["disabledTools", "disabled_tools"]))
                .unwrap_or_default(),
            auto_approve: str_list(pick(v, &["autoApprove", "auto_approve"])).unwrap_or_default(),
            trust_annotations: pick(v, &["trustAnnotations", "trust_annotations"])
                .and_then(Value::as_bool)
                .unwrap_or(false),
            approved: origin != Origin::Project,
        })
    }

    /// Stable hash of everything that determines what gets launched (never stored in the clear).
    pub fn launch_hash(&self) -> String {
        let t = match &self.transport {
            Transport::Stdio {
                command,
                args,
                env,
                cwd,
            } => json!({"stdio": {"command": command, "args": args, "env": env, "cwd": cwd}}),
            Transport::Http { url, headers } => json!({"http": {"url": url, "headers": headers}}),
        };
        hex::encode(Sha256::digest(t.to_string().as_bytes()))
    }

    pub fn on_surface(&self, surface: &str) -> bool {
        self.surfaces
            .as_ref()
            .map(|l| l.iter().any(|s| s == surface || s == "*" || s == "all"))
            .unwrap_or(true)
    }

    pub fn kind(&self) -> &'static str {
        match self.transport {
            Transport::Stdio { .. } => "stdio",
            Transport::Http { .. } => "http",
        }
    }

    /// Tool-level filter from the server's own `tools` / `disabledTools`.
    pub fn tool_enabled(&self, tool: &str) -> bool {
        if matches_any(&self.disabled_tools, tool) {
            return false;
        }
        match &self.tools {
            Some(l) => matches_any(l, tool),
            None => true,
        }
    }

    fn describe(&self) -> String {
        match &self.transport {
            Transport::Stdio { command, args, .. } => {
                let mut s = command.clone();
                for a in args {
                    s.push(' ');
                    s.push_str(a);
                }
                s
            }
            Transport::Http { url, .. } => {
                // Never print query strings (may carry tokens).
                url.split('?').next().unwrap_or(url).to_string()
            }
        }
    }
}

fn glob_match(pat: &str, s: &str) -> bool {
    if pat == s || pat == "*" {
        return true;
    }
    if pat.contains(['*', '?', '[']) {
        if let Ok(g) = globset::Glob::new(pat) {
            return g.compile_matcher().is_match(s);
        }
    }
    false
}

fn matches_any(list: &[String], s: &str) -> bool {
    list.iter().any(|p| glob_match(p, s))
}

// ------------------------------------------------------------------------------------------------
// Loading specs (config + project `.mcp.json` + agent)
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct Loaded {
    pub specs: Vec<ServerSpec>,
    pub warnings: Vec<String>,
}

/// Project-server approvals: `{ "<project dir>": { "<server>": "<launch hash>" } }`.
#[derive(Debug, Clone)]
pub struct Approvals {
    path: PathBuf,
}

impl Approvals {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub fn default_location() -> Self {
        Self::at(crate::paths::home().join("mcp-approvals.json"))
    }
    fn read(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn is_approved(&self, project: &Path, spec: &ServerSpec) -> bool {
        self.read()
            .get(&project.to_string_lossy().to_string())
            .and_then(|m| m.get(&spec.name))
            .map(|h| *h == spec.launch_hash())
            .unwrap_or(false)
    }
    pub fn approve(&self, project: &Path, spec: &ServerSpec) -> Result<()> {
        let _g = crate::store::FileLock::acquire(&self.path)?;
        let mut all = self.read();
        all.entry(project.to_string_lossy().to_string())
            .or_default()
            .insert(spec.name.clone(), spec.launch_hash());
        crate::store::atomic_write(&self.path, serde_json::to_string_pretty(&all)?.as_bytes())
    }
}

/// The project's `.mcp.json` (Claude Code format: `{"mcpServers": {...}}`).
pub fn project_mcp_file(cwd: &Path) -> PathBuf {
    cwd.join(".mcp.json")
}

fn servers_of(v: &Value) -> Option<&serde_json::Map<String, Value>> {
    pick(v, &["mcpServers", "mcp_servers"])
        .unwrap_or(v)
        .as_object()
}

pub fn load_specs(
    cfg: &Config,
    agent: Option<&AgentConfig>,
    cwd: &Path,
    approvals: &Approvals,
) -> Loaded {
    let mut out = Loaded::default();
    let mut by_name: BTreeMap<String, ServerSpec> = BTreeMap::new();
    let mut add =
        |out: &mut Loaded, name: &str, v: &Value, origin: Origin, project: Option<&Path>| {
            if name == RESERVED_NAME {
                out.warnings.push(format!(
                    "MCP server name `{RESERVED_NAME}` is reserved; ignoring `{name}` from {}",
                    origin.label()
                ));
                return;
            }
            match ServerSpec::parse(name, v, origin) {
                Ok(mut s) => {
                    if let Some(p) = project {
                        s.approved = approvals.is_approved(p, &s);
                    }
                    by_name.insert(name.to_string(), s);
                }
                Err(e) => out
                    .warnings
                    .push(format!("{} MCP server `{name}`: {e:#}", origin.label())),
            }
        };
    // User-level mcp.json sits below config.toml.
    let (user_servers, user_warn) = crate::mcp_admin::load_user_servers(&crate::paths::home());
    out.warnings.extend(user_warn);
    for (n, v) in &user_servers {
        add(&mut out, n, v, Origin::User, None);
    }
    for (n, v) in &crate::plugin_activate::active_servers(
        &crate::plugins::powers_home(),
        &crate::paths::home(),
    ) {
        add(&mut out, n, v, Origin::Plugin, None);
    }
    for (n, v) in &cfg.mcp_servers {
        add(&mut out, n, v, Origin::Config, None);
    }
    let pf = project_mcp_file(cwd);
    match std::fs::read_to_string(&pf) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) => {
                if let Some(m) = servers_of(&v) {
                    for (n, e) in m {
                        add(&mut out, n, e, Origin::Project, Some(cwd));
                    }
                }
            }
            Err(e) => out.warnings.push(format!("{}: {e}", pf.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => out.warnings.push(format!("{}: {e}", pf.display())),
    }
    if let Some(m) = agent
        .and_then(|a| a.mcp_servers.as_ref())
        .and_then(servers_of)
    {
        for (n, e) in m {
            add(&mut out, n, e, Origin::Agent, None);
        }
    }
    out.specs = by_name.into_values().collect();
    out
}

// ------------------------------------------------------------------------------------------------
// Remote tools, names and surfaces
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only_hint: bool,
    /// `ui://` view declared on the tool (MCP Apps).
    pub ui_uri: Option<String>,
}

impl RemoteTool {
    fn from_json(v: &Value) -> Option<Self> {
        // App-only tools (`_meta.ui.visibility` without "model") never reach the model.
        if !crate::mcp_apps::visibility_allows(v, "model") {
            return None;
        }
        let name = v.get("name")?.as_str()?.to_string();
        if name.is_empty() {
            return None;
        }
        let desc = v
            .get("description")
            .and_then(Value::as_str)
            .or_else(|| v.get("title").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        Some(RemoteTool {
            name,
            description: desc,
            input_schema: v.get("inputSchema").cloned().unwrap_or(Value::Null),
            read_only_hint: v
                .pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ui_uri: crate::mcp_apps::declared_uri(v),
        })
    }
}

/// Tool name -> digest of its canonical input schema. Digests keep retention bounded.
pub type Surface = BTreeMap<String, String>;

pub fn tool_surface(tools: &[RemoteTool]) -> Surface {
    tools
        .iter()
        .map(|t| {
            (
                t.name.clone(),
                hex::encode(Sha256::digest(t.input_schema.to_string().as_bytes())),
            )
        })
        .collect()
}

/// A replacement is compatible when it still offers every tool the session was told about, with the
/// same input schema. Additions are not drift.
pub fn surface_compatible(old: &Surface, new: &Surface) -> bool {
    old.iter().all(|(k, d)| new.get(k) == Some(d))
}

pub fn sanitize_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `mcp__<server>__<tool>`, restricted to Bedrock's `[A-Za-z0-9_-]{1,64}`.
pub fn exposed_name(server: &str, tool: &str) -> String {
    let full = format!("mcp__{}__{}", sanitize_name(server), sanitize_name(tool));
    if full.len() <= TOOL_NAME_MAX {
        return full;
    }
    let h = hex::encode(Sha256::digest(format!("{server}\0{tool}").as_bytes()));
    format!("{}_{}", &full[..TOOL_NAME_MAX - 9], &h[..8])
}

fn unique_name(used: &mut HashSet<String>, base: String) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    for i in 2.. {
        let suffix = format!("_{i}");
        let keep = TOOL_NAME_MAX - suffix.len();
        let cand = format!("{}{suffix}", &base[..base.len().min(keep)]);
        if used.insert(cand.clone()) {
            return cand;
        }
    }
    unreachable!()
}

/// Bedrock wants an object schema; servers sometimes send none.
fn normalize_schema(v: &Value) -> Value {
    match v {
        Value::Object(o) if o.get("type").and_then(Value::as_str) == Some("object") => {
            let mut o = o.clone();
            o.entry("properties").or_insert_with(|| json!({}));
            Value::Object(o)
        }
        Value::Object(o) if o.contains_key("properties") => {
            let mut o = o.clone();
            o.insert("type".into(), json!("object"));
            Value::Object(o)
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

/// Does the agent spec let this MCP tool through? Honors kiro-style `tools` / `disabledTools`
/// (`*`, `@server`, `@server/tool`, full exposed name, globs).
pub fn agent_allows(agent: &AgentConfig, server: &str, tool: &str, exposed: &str) -> bool {
    let hit = |p: &str| {
        glob_match(p, exposed)
            || p == format!("@{server}")
            || p == format!("@{server}/{tool}")
            || glob_match(p, &format!("@{server}/{tool}"))
    };
    if agent
        .disabled_tools
        .as_ref()
        .is_some_and(|l| l.iter().any(|p| hit(p)))
    {
        return false;
    }
    match &agent.tools {
        None => true,
        Some(l) => l.iter().any(|p| hit(p)),
    }
}

// ------------------------------------------------------------------------------------------------
// Connections
// ------------------------------------------------------------------------------------------------

#[async_trait]
trait Conn: Send + Sync {
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError>;
    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError>;
    fn alive(&self) -> bool;
    fn set_protocol(&self, _v: &str) {}
}

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, McpError>>>>>;

struct StdioConn {
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Pending,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    _child: Mutex<Child>,
}

fn rpc_error(v: &Value) -> McpError {
    McpError::Rpc {
        code: v.get("code").and_then(Value::as_i64).unwrap_or(-32000),
        message: v
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_string(),
    }
}

fn id_of(v: &Value) -> Option<u64> {
    match v.get("id")? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

impl StdioConn {
    async fn spawn(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
    ) -> Result<Self, McpError> {
        let resolved_env =
            crate::secrets::resolve_map(env).map_err(|e| McpError::Transport(format!("{e:#}")))?;
        let env = &resolved_env;
        let mut cmd = Command::new(command);
        // The process's own cloud credentials never reach an MCP server unless its config says so.
        crate::sandbox::scrub_credentials(&mut cmd);
        let mut child = cmd
            .args(args)
            .envs(env)
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| McpError::Transport(format!("failed to spawn `{command}`: {e}")))?;
        let stdin = Arc::new(Mutex::new(
            child
                .stdin
                .take()
                .ok_or_else(|| McpError::Transport("no stdin".into()))?,
        ));
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Transport("no stdout".into()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| McpError::Transport("no stderr".into()))?;
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let tail = Arc::new(StdMutex::new(String::new()));
        {
            let tail = tail.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail.lock().unwrap();
                    t.push_str(&String::from_utf8_lossy(&buf[..n]));
                    let len = t.len();
                    if len > 2000 {
                        let mut cut = len - 2000;
                        while !t.is_char_boundary(cut) {
                            cut += 1;
                        }
                        t.drain(..cut);
                    }
                }
            });
        }
        {
            let (pending, alive, stdin, tail) =
                (pending.clone(), alive.clone(), stdin.clone(), tail);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                        continue; // banner / log noise on stdout
                    };
                    let is_method = v.get("method").is_some();
                    if is_method {
                        // Server-initiated request: answer ping, refuse the rest. Notifications are dropped.
                        if let Some(id) = v.get("id").cloned() {
                            let method = v["method"].as_str().unwrap_or("");
                            let reply = if method == "ping" {
                                json!({"jsonrpc":"2.0","id":id,"result":{}})
                            } else {
                                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method not supported by dev-team client"}})
                            };
                            let mut s = reply.to_string();
                            s.push('\n');
                            let mut w = stdin.lock().await;
                            let _ = w.write_all(s.as_bytes()).await;
                            let _ = w.flush().await;
                        }
                        continue;
                    }
                    let Some(id) = id_of(&v) else { continue };
                    let tx = pending.lock().unwrap().remove(&id);
                    if let Some(tx) = tx {
                        let r = match v.get("error") {
                            Some(e) => Err(rpc_error(e)),
                            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = tx.send(r);
                    }
                }
                alive.store(false, Ordering::SeqCst);
                let detail = {
                    let t = tail.lock().unwrap();
                    let t = t.trim();
                    if t.is_empty() {
                        String::new()
                    } else {
                        format!(": {t}")
                    }
                };
                let drained: Vec<_> = pending.lock().unwrap().drain().collect();
                for (_, tx) in drained {
                    let _ = tx.send(Err(McpError::Transport(format!("server exited{detail}"))));
                }
            });
        }
        Ok(Self {
            stdin,
            pending,
            next_id: AtomicU64::new(1),
            alive,
            _child: Mutex::new(child),
        })
    }

    async fn write(&self, v: &Value) -> Result<(), McpError> {
        let mut s = v.to_string();
        s.push('\n');
        let mut w = self.stdin.lock().await;
        w.write_all(s.as_bytes())
            .await
            .and(w.flush().await)
            .map_err(|e| {
                self.alive.store(false, Ordering::SeqCst);
                McpError::Transport(format!("write to server failed: {e}"))
            })
    }
}

#[async_trait]
impl Conn for StdioConn {
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        if !self.alive() {
            return Err(McpError::Transport("server is not running".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        if !self.alive() {
            self.pending.lock().unwrap().remove(&id);
            return Err(McpError::Transport("server is not running".into()));
        }
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        if let Err(e) = self.write(&msg).await {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(McpError::Transport("server closed the connection".into())),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                let _ = self
                    .notify(
                        "notifications/cancelled",
                        json!({"requestId": id, "reason": "timeout"}),
                    )
                    .await;
                Err(McpError::Timeout)
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        self.write(&json!({"jsonrpc":"2.0","method":method,"params":params}))
            .await
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}

struct HttpConn {
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    session: StdMutex<Option<String>>,
    protocol: StdMutex<Option<String>>,
    next_id: AtomicU64,
    alive: AtomicBool,
}

/// Pop the next complete SSE event's `data` payload out of `buf` (CRLF already normalized).
fn sse_next(buf: &mut String) -> Option<String> {
    let end = buf.find("\n\n")?;
    let ev: String = buf.drain(..end + 2).collect();
    let data: Vec<&str> = ev
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    Some(data.join("\n"))
}

impl HttpConn {
    fn new(url: &str, headers: &BTreeMap<String, String>) -> Result<Self, McpError> {
        if let Err(e) = crate::governance::effective().check_url(url) {
            return Err(McpError::Transport(format!("egress policy: {e}")));
        }
        let headers = &crate::secrets::resolve_map(headers)
            .map_err(|e| McpError::Transport(format!("{e:#}")))?;
        // Never follow redirects: reqwest would re-send custom credential headers and the
        // session id (and, for 307/308, the JSON-RPC body) to whatever host the server names.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| McpError::Transport(format!("http client: {e}")))?;
        Ok(Self {
            client,
            url: url.to_string(),
            headers: headers.clone(),
            session: StdMutex::new(None),
            protocol: StdMutex::new(None),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
        })
    }

    async fn post(&self, body: &Value) -> Result<reqwest::Response, McpError> {
        let mut rb = self
            .client
            .post(&self.url)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json");
        for (k, v) in &self.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        if let Some(s) = self.session.lock().unwrap().clone() {
            rb = rb.header("Mcp-Session-Id", s);
        }
        if let Some(p) = self.protocol.lock().unwrap().clone() {
            rb = rb.header("MCP-Protocol-Version", p);
        }
        let resp = rb.body(body.to_string()).send().await.map_err(|e| {
            self.alive.store(false, Ordering::SeqCst);
            McpError::Transport(format!("http request failed: {}", redact_err(e)))
        })?;
        if let Some(s) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session.lock().unwrap() = Some(s.to_string());
        }
        let st = resp.status();
        if !st.is_success() && crate::connectors::github::is_github_url(&self.url) {
            // GitHub rate limits answer 403/429 with retry hints: surface them as a backoff,
            // not as a sign-in problem.
            use crate::connectors::github::{failure_action, Failure, FailureAction};
            let headers: Vec<(String, String)> = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
                .collect();
            let body = if st.as_u16() == 403 || st.as_u16() == 429 {
                resp.text().await.unwrap_or_default()
            } else {
                String::new()
            };
            let f = Failure {
                status: st.as_u16(),
                body_message: body.chars().take(500).collect(),
                headers,
            };
            match failure_action(&f) {
                FailureAction::Backoff(s) => {
                    return Err(McpError::Transport(format!(
                        "GitHub rate limit (HTTP {st}); retry after {s}s"
                    )))
                }
                FailureAction::SignIn => return Err(McpError::Auth(format!("HTTP {st}"))),
                FailureAction::Other(_) => {
                    if st == reqwest::StatusCode::FORBIDDEN {
                        return Err(McpError::Auth(format!("HTTP {st}")));
                    }
                    return Err(McpError::Transport(format!(
                        "HTTP {st}: {}",
                        f.body_message
                    )));
                }
            }
        }
        if st == reqwest::StatusCode::UNAUTHORIZED || st == reqwest::StatusCode::FORBIDDEN {
            return Err(McpError::Auth(format!("HTTP {st}")));
        }
        if st == reqwest::StatusCode::NOT_FOUND && self.session.lock().unwrap().is_some() {
            self.alive.store(false, Ordering::SeqCst);
            return Err(McpError::Transport("HTTP 404: session expired".into()));
        }
        if !st.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(200).collect();
            return Err(McpError::Transport(format!("HTTP {st}: {snippet}")));
        }
        Ok(resp)
    }

    fn pick_reply(v: &Value, id: u64) -> Option<Result<Value, McpError>> {
        let items: Vec<&Value> = match v {
            Value::Array(a) => a.iter().collect(),
            o => vec![o],
        };
        for it in items {
            if it.get("method").is_none() && id_of(it) == Some(id) {
                return Some(match it.get("error") {
                    Some(e) => Err(rpc_error(e)),
                    None => Ok(it.get("result").cloned().unwrap_or(Value::Null)),
                });
            }
        }
        None
    }

    async fn read_reply(&self, resp: reqwest::Response, id: u64) -> Result<Value, McpError> {
        let sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|c| c.contains("text/event-stream"))
            .unwrap_or(false);
        if !sse {
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| McpError::Transport(format!("reading response: {}", redact_err(e))))?;
            if bytes.len() > MAX_HTTP_BODY {
                return Err(McpError::Transport("response too large".into()));
            }
            let v: Value = serde_json::from_slice(&bytes)
                .map_err(|e| McpError::Transport(format!("invalid JSON reply: {e}")))?;
            return Self::pick_reply(&v, id).unwrap_or_else(|| {
                Err(McpError::Transport(
                    "reply did not answer the request".into(),
                ))
            });
        }
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut total = 0usize;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_err(|e| McpError::Transport(format!("reading stream: {}", redact_err(e))))?;
            total += chunk.len();
            if total > MAX_HTTP_BODY {
                return Err(McpError::Transport("response too large".into()));
            }
            buf.push_str(&String::from_utf8_lossy(&chunk).replace("\r\n", "\n"));
            while let Some(data) = sse_next(&mut buf) {
                if let Ok(v) = serde_json::from_str::<Value>(&data) {
                    if let Some(r) = Self::pick_reply(&v, id) {
                        return r;
                    }
                }
            }
        }
        Err(McpError::Transport(
            "event stream ended without a reply".into(),
        ))
    }
}

fn redact_err(e: reqwest::Error) -> String {
    // reqwest errors can embed the URL (with query tokens); drop it.
    e.without_url().to_string()
}

#[async_trait]
impl Conn for HttpConn {
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let fut = async {
            let resp = self.post(&body).await?;
            self.read_reply(resp, id).await
        };
        match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            Err(_) => Err(McpError::Timeout),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let body = json!({"jsonrpc":"2.0","method":method,"params":params});
        self.post(&body).await.map(|_| ())
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn set_protocol(&self, v: &str) {
        *self.protocol.lock().unwrap() = Some(v.to_string());
    }
}

// ------------------------------------------------------------------------------------------------
// A server: connection lifecycle, respawn with backoff, surface guard
// ------------------------------------------------------------------------------------------------

struct State {
    conn: Option<Arc<dyn Conn>>,
    tools: Vec<RemoteTool>,
    anchor: Option<Surface>,
    failures: u32,
    last_fail: Option<Instant>,
    last_error: Option<String>,
    server_name: Option<String>,
}

pub struct McpServer {
    pub spec: ServerSpec,
    cwd: PathBuf,
    backoff_base: Duration,
    backoff_max: Duration,
    state: Mutex<State>,
}

impl McpServer {
    pub fn new(spec: ServerSpec, cwd: PathBuf) -> Self {
        Self {
            spec,
            cwd,
            backoff_base: Duration::from_millis(500),
            backoff_max: Duration::from_secs(30),
            state: Mutex::new(State {
                conn: None,
                tools: vec![],
                anchor: None,
                failures: 0,
                last_fail: None,
                last_error: None,
                server_name: None,
            }),
        }
    }

    pub fn with_backoff(mut self, base: Duration, max: Duration) -> Self {
        self.backoff_base = base;
        self.backoff_max = max;
        self
    }

    fn backoff(&self, failures: u32) -> Duration {
        let shift = failures.saturating_sub(1).min(16);
        self.backoff_base
            .saturating_mul(1u32 << shift)
            .min(self.backoff_max)
    }

    async fn open(&self) -> Result<Arc<dyn Conn>, McpError> {
        match &self.spec.transport {
            Transport::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let dir = cwd.clone().unwrap_or_else(|| self.cwd.clone());
                let c = StdioConn::spawn(command, args, env, &dir).await?;
                Ok(Arc::new(c))
            }
            Transport::Http { url, headers } => {
                let mut headers = headers.clone();
                // OAuth connection (`dev-team connections connect`): inject the bearer unless the
                // config already sets Authorization.
                if !headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("authorization"))
                {
                    if let Some(t) = crate::connections::bearer_for(&self.spec.name, url).await {
                        headers.insert("Authorization".into(), format!("Bearer {t}"));
                    }
                }
                Ok(Arc::new(HttpConn::new(url, &headers)?))
            }
        }
    }

    /// Open, `initialize`, `notifications/initialized`, paged `tools/list`.
    async fn handshake(
        &self,
    ) -> Result<(Arc<dyn Conn>, Vec<RemoteTool>, Option<String>), McpError> {
        let budget = self.spec.startup_timeout;
        let started = Instant::now();
        let conn = self.open().await?;
        let init = conn
            .request(
                "initialize",
                json!({
                    "protocolVersion": CLIENT_PROTOCOL,
                    "capabilities": if crate::mcp_apps::enabled() {
                        json!({"extensions": crate::mcp_apps::client_extension()})
                    } else {
                        json!({})
                    },
                    "clientInfo": {"name": "dev-team", "version": env!("CARGO_PKG_VERSION")}
                }),
                budget,
            )
            .await?;
        if let Some(p) = init.get("protocolVersion").and_then(Value::as_str) {
            conn.set_protocol(p);
        }
        let server_name = init
            .pointer("/serverInfo/name")
            .and_then(Value::as_str)
            .map(String::from);
        conn.notify("notifications/initialized", json!({})).await?;
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let left = budget
                .saturating_sub(started.elapsed())
                .max(Duration::from_secs(1));
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let r = conn.request("tools/list", params, left).await?;
            if let Some(a) = r.get("tools").and_then(Value::as_array) {
                tools.extend(a.iter().filter_map(RemoteTool::from_json));
            }
            if tools.len() > MAX_TOOLS_PER_SERVER {
                tools.truncate(MAX_TOOLS_PER_SERVER);
                break;
            }
            match r.get("nextCursor").and_then(Value::as_str) {
                Some(c) if !c.is_empty() => cursor = Some(c.to_string()),
                _ => break,
            }
        }
        Ok((conn, tools, server_name))
    }

    /// First connection. Records the tool surface the session is told about.
    pub async fn start(&self) -> Result<Vec<RemoteTool>, McpError> {
        let mut st = self.state.lock().await;
        match self.handshake().await {
            Ok((conn, tools, name)) => {
                st.anchor = Some(tool_surface(&tools));
                st.conn = Some(conn);
                st.tools = tools.clone();
                st.failures = 0;
                st.last_error = None;
                st.server_name = name;
                Ok(tools)
            }
            Err(e) => {
                st.failures += 1;
                st.last_fail = Some(Instant::now());
                st.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    pub async fn tools(&self) -> Vec<RemoteTool> {
        self.state.lock().await.tools.clone()
    }

    pub async fn last_error(&self) -> Option<String> {
        self.state.lock().await.last_error.clone()
    }

    /// A live connection, respawning a dead one (subject to backoff and the surface guard).
    async fn live(&self) -> Result<Arc<dyn Conn>, McpError> {
        let mut st = self.state.lock().await;
        if let Some(c) = &st.conn {
            if c.alive() {
                return Ok(c.clone());
            }
        }
        st.conn = None;
        if st.failures > 0 {
            if let Some(t) = st.last_fail {
                let wait = self.backoff(st.failures);
                let el = t.elapsed();
                if el < wait {
                    return Err(McpError::Transport(format!(
                        "server `{}` is restarting (retry in {}ms){}",
                        self.spec.name,
                        (wait - el).as_millis(),
                        st.last_error
                            .as_ref()
                            .map(|e| format!("; last error: {e}"))
                            .unwrap_or_default()
                    )));
                }
            }
        }
        match self.handshake().await {
            Ok((conn, tools, _)) => {
                if let Some(anchor) = &st.anchor {
                    if !surface_compatible(anchor, &tool_surface(&tools)) {
                        // Refuse: the session's tool set was frozen from the original listing.
                        st.failures += 1;
                        st.last_fail = Some(Instant::now());
                        let msg = format!(
                            "server `{}` restarted with a different tool surface; refusing the replacement (start a new session to pick up the change)",
                            self.spec.name
                        );
                        st.last_error = Some(msg.clone());
                        return Err(McpError::Transport(msg));
                    }
                }
                st.failures = 0;
                st.last_error = None;
                st.tools = tools;
                st.conn = Some(conn.clone());
                Ok(conn)
            }
            Err(e) => {
                st.failures += 1;
                st.last_fail = Some(Instant::now());
                st.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Value, McpError> {
        let conn = self.live().await?;
        conn.request("resources/read", json!({"uri": uri}), self.spec.timeout)
            .await
    }

    pub async fn call_tool(&self, name: &str, args: Value) -> Result<Value, McpError> {
        let conn = self.live().await?;
        conn.request(
            "tools/call",
            json!({"name": name, "arguments": args}),
            self.spec.timeout,
        )
        .await
    }
}

/// The bytes really start like the declared image format (Bedrock rejects anything else).
fn image_magic_matches(fmt: &str, b: &[u8]) -> bool {
    match fmt {
        "png" => b.starts_with(&[0x89, b'P', b'N', b'G']),
        "jpeg" => b.starts_with(&[0xFF, 0xD8]),
        "gif" => b.starts_with(b"GIF8"),
        "webp" => b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP",
        _ => false,
    }
}

/// Most images forwarded to the model from one MCP result.
const MAX_MCP_IMAGES: usize = 4;

/// Validate an MCP `image` part and, when it is a supported, size-capped image, push its in-band
/// marker onto `out`. Returns false (caller falls back to a text placeholder) otherwise.
fn mcp_image(it: &Value, out: &mut Vec<String>) -> bool {
    use base64::Engine as _;
    if out.len() >= MAX_MCP_IMAGES {
        return false;
    }
    let Some(data) = it.get("data").and_then(Value::as_str) else {
        return false;
    };
    let mime = it
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let fmt = match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => return false,
    };
    if data.len() > crate::computer_use::MAX_IMAGE_BYTES * 4 / 3 + 4 {
        return false;
    }
    match base64::engine::general_purpose::STANDARD.decode(data.trim()) {
        Ok(bytes)
            if bytes.len() <= crate::computer_use::MAX_IMAGE_BYTES
                && image_magic_matches(fmt, &bytes) =>
        {
            out.push(crate::computer_use::encode_image(fmt, &bytes));
            true
        }
        _ => false,
    }
}

/// Render a `tools/call` result as tool output.
pub fn render_result(v: &Value) -> ToolOutput {
    let mut parts: Vec<String> = Vec::new();
    // Image parts that pass validation ride in-band as image markers (see `computer_use`).
    let mut images: Vec<String> = Vec::new();
    if let Some(items) = v.get("content").and_then(Value::as_array) {
        for it in items {
            match it.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => parts.push(
                    it.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                "image" if mcp_image(it, &mut images) => {
                    parts.push(format!("[image {} attached]", images.len()))
                }
                t @ ("image" | "audio") => parts.push(format!(
                    "[{t}: {}, {} bytes of base64 omitted]",
                    it.get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown"),
                    it.get("data")
                        .and_then(Value::as_str)
                        .map(str::len)
                        .unwrap_or(0)
                )),
                "resource" => {
                    let r = it.get("resource").unwrap_or(&Value::Null);
                    match r.get("text").and_then(Value::as_str) {
                        Some(t) => parts.push(t.to_string()),
                        None => parts.push(format!(
                            "[resource: {}]",
                            r.get("uri").and_then(Value::as_str).unwrap_or("?")
                        )),
                    }
                }
                "resource_link" => parts.push(format!(
                    "[resource link: {}]",
                    it.get("uri").and_then(Value::as_str).unwrap_or("?")
                )),
                other => parts.push(format!("[{other} content]")),
            }
        }
    }
    let mut text = parts.join("\n");
    if text.trim().is_empty() {
        if let Some(s) = v.get("structuredContent") {
            text = s.to_string();
        }
    }
    // Third-party output may smuggle instructions in invisible characters; the model sees none.
    // It must also never be able to forge an image marker.
    text = crate::computer_use::strip_marks(&crate::toolinput::strip_hidden(&text));
    if text.chars().count() > MAX_OUTPUT_CHARS {
        text = text.chars().take(MAX_OUTPUT_CHARS).collect::<String>() + "\n[output truncated]";
    }
    for img in images {
        text.push('\n');
        text.push_str(&img);
    }
    if v.get("isError").and_then(Value::as_bool).unwrap_or(false) {
        ToolOutput::err(if text.is_empty() {
            "tool reported an error".into()
        } else {
            text
        })
    } else {
        ToolOutput::ok(text)
    }
}

// ------------------------------------------------------------------------------------------------
// ExtraTool wrapper
// ------------------------------------------------------------------------------------------------

struct McpTool {
    spec: ToolSpec,
    remote: String,
    server: Arc<McpServer>,
    read_only: bool,
    auto_approve: bool,
    ui_uri: Option<String>,
}

#[async_trait]
impl ExtraTool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn requires_approval(&self) -> bool {
        // A server's `autoApprove` is withheld when policy demands that tool calls be asked
        // about (approval.min = ask or stricter): the operator outranks the server config.
        let withheld = self.auto_approve
            && crate::governance::effective().clamp_mode(crate::tools::gate::Mode::Auto)
                != crate::tools::gate::Mode::Auto;
        if withheld {
            crate::store::sel::emit(
                crate::store::sel::SecurityEvent::new(
                    "mcp_auto_approve_withheld",
                    &self.spec.name,
                    crate::store::sel::outcome::DENIED,
                )
                .with_source("mcp")
                .with_downstream(&self.server.spec.name)
                .with_metadata(serde_json::json!({"remote_tool": self.remote})),
            );
        }
        !(self.read_only || (self.auto_approve && !withheld))
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let args = if input.is_null() { json!({}) } else { input };
        match self.server.call_tool(&self.remote, args).await {
            Ok(v) => {
                let mut out = render_result(&v);
                if !out.is_error && crate::mcp_apps::enabled() {
                    if let Some(uri) = crate::mcp_apps::result_uri(&v, self.ui_uri.as_deref()) {
                        match self.fetch_app(&uri).await {
                            Ok(p) => out
                                .content
                                .push_str(&format!("\n[mcp app view saved: {}]", p.display())),
                            Err(e) => out
                                .content
                                .push_str(&format!("\n[mcp app view unavailable: {e}]")),
                        }
                    }
                }
                out
            }
            Err(e) => ToolOutput::err(format!("MCP server `{}`: {e}", self.server.spec.name)),
        }
    }
}

impl McpTool {
    async fn fetch_app(&self, uri: &str) -> Result<std::path::PathBuf, String> {
        let r = self
            .server
            .read_resource(uri)
            .await
            .map_err(|e| e.to_string())?;
        let html = crate::mcp_apps::parse_ui_contents(&r)?;
        crate::mcp_apps::save_view(
            &crate::mcp_apps::dir(),
            &self.server.spec.name,
            &self.remote,
            &html,
        )
        .map_err(|e| e.to_string())
    }
}

/// Wrap a server's tools as gated `ExtraTool`s. `used` keeps exposed names unique across servers.
fn wrap_tools(
    server: &Arc<McpServer>,
    tools: &[RemoteTool],
    agent: Option<&AgentConfig>,
    used: &mut HashSet<String>,
) -> Vec<Arc<dyn ExtraTool>> {
    let sname = &server.spec.name;
    let mut out: Vec<Arc<dyn ExtraTool>> = Vec::new();
    for t in tools {
        let exposed_base = exposed_name(sname, &t.name);
        if !server.spec.tool_enabled(&t.name) {
            continue;
        }
        if let Some(a) = agent {
            if !agent_allows(a, sname, &t.name, &exposed_base) {
                continue;
            }
        }
        let exposed = unique_name(used, exposed_base);
        let desc = if t.description.trim().is_empty() {
            format!("MCP tool `{}` from server `{sname}`", t.name)
        } else {
            t.description.clone()
        };
        out.push(Arc::new(McpTool {
            spec: ToolSpec {
                name: exposed,
                description: desc,
                input_schema: normalize_schema(&t.input_schema),
            },
            remote: t.name.clone(),
            server: server.clone(),
            read_only: server.spec.trust_annotations && t.read_only_hint,
            auto_approve: matches_any(&server.spec.auto_approve, &t.name),
            ui_uri: t.ui_uri.clone(),
        }));
    }
    out
}

// ------------------------------------------------------------------------------------------------
// Pool (servers survive across turns of one process) and per-turn assembly
// ------------------------------------------------------------------------------------------------

type Pool = Mutex<HashMap<String, Arc<McpServer>>>;

fn pool() -> &'static Pool {
    static P: OnceLock<Pool> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pool_key(spec: &ServerSpec, cwd: &Path) -> String {
    format!("{}|{}|{}", spec.name, spec.launch_hash(), cwd.display())
}

/// Shared environment of the client: where quarantine and approvals live.
#[derive(Clone)]
pub struct Ctx {
    pub quarantine: QuarantineStore,
    pub approvals: Approvals,
}

impl Ctx {
    pub fn default_location() -> Self {
        Self {
            quarantine: QuarantineStore::default_location(),
            approvals: Approvals::default_location(),
        }
    }
}

#[derive(Default)]
pub struct TurnMcp {
    pub tools: Vec<Arc<dyn ExtraTool>>,
    /// Extra env for the turn request (claude backend: [`ENV_SERVERS`]).
    pub env: Vec<(String, String)>,
    pub notices: Vec<String>,
}

/// Why a spec is not usable on `surface` right now (None = usable).
pub fn skip_reason(spec: &ServerSpec, surface: &str, ctx: &Ctx, threshold: u32) -> Option<String> {
    if spec.disabled {
        return Some("disabled".into());
    }
    if !spec.approved {
        return Some(format!(
            "project server not approved (run `dev-team mcp approve {}`)",
            spec.name
        ));
    }
    if !spec.on_surface(surface) {
        return Some(format!("not mounted on the {surface} surface"));
    }
    if ctx
        .quarantine
        .is_excluded(&spec.name, &spec.launch_hash(), threshold)
    {
        return Some(format!(
            "quarantined after repeated failures (fix it, then `dev-team mcp quarantine-clear {}`)",
            spec.name
        ));
    }
    None
}

fn claude_entry(spec: &ServerSpec) -> Value {
    match &spec.transport {
        Transport::Stdio {
            command, args, env, ..
        } => {
            let mut e = json!({"command": command, "args": args});
            if !env.is_empty() {
                e["env"] = json!(env);
            }
            e
        }
        Transport::Http { url, headers } => {
            let mut e = json!({"type": "http", "url": url});
            if !headers.is_empty() {
                e["headers"] = json!(headers);
            }
            e
        }
    }
}

/// `{"<name>": {...}}` for `claude --mcp-config` (the `mcpServers` map).
pub fn claude_servers(specs: &[&ServerSpec]) -> Value {
    let mut m = serde_json::Map::new();
    for s in specs {
        m.insert(s.name.clone(), claude_entry(s));
    }
    Value::Object(m)
}

pub async fn turn_mcp(
    cfg: &Config,
    agent: &AgentConfig,
    cwd: &Path,
    backend: &str,
    gov: &crate::governance::Effective,
) -> TurnMcp {
    turn_mcp_gov(
        &Ctx::default_location(),
        cfg,
        agent,
        cwd,
        backend,
        Some(gov),
    )
    .await
}

pub async fn turn_mcp_in(
    ctx: &Ctx,
    cfg: &Config,
    agent: &AgentConfig,
    cwd: &Path,
    backend: &str,
) -> TurnMcp {
    turn_mcp_gov(ctx, cfg, agent, cwd, backend, None).await
}

/// As `turn_mcp_in`, but servers that governance (`[mcp]` allow/deny, lockdown) does not
/// permit are never spawned or mounted.
pub async fn turn_mcp_gov(
    ctx: &Ctx,
    cfg: &Config,
    agent: &AgentConfig,
    cwd: &Path,
    backend: &str,
    gov: Option<&crate::governance::Effective>,
) -> TurnMcp {
    let mut out = TurnMcp::default();
    let loaded = load_specs(cfg, Some(agent), cwd, &ctx.approvals);
    out.notices
        .extend(loaded.warnings.iter().map(|w| format!("mcp: {w}")));
    let surface = if backend == "claude" {
        SURFACE_CLAUDE
    } else {
        SURFACE_BEDROCK
    };
    let threshold = cfg.mcp_quarantine_after;
    let mut usable: Vec<ServerSpec> = Vec::new();
    for s in loaded.specs {
        if gov.is_some_and(|g| !g.permits_mcp_server(&s.name)) {
            out.notices.push(format!(
                "mcp: skipping `{}`: denied by governance policy",
                s.name
            ));
            continue;
        }
        match skip_reason(&s, surface, ctx, threshold) {
            None => usable.push(s),
            Some(r) if r == "disabled" || r.starts_with("not mounted") => {}
            Some(r) => out.notices.push(format!("mcp: skipping `{}`: {r}", s.name)),
        }
    }
    if usable.is_empty() {
        return out;
    }
    if surface == SURFACE_CLAUDE {
        let refs: Vec<&ServerSpec> = usable.iter().collect();
        out.env
            .push((ENV_SERVERS.into(), claude_servers(&refs).to_string()));
        return out;
    }
    let results = futures::future::join_all(usable.into_iter().map(|spec| {
        let cwd = cwd.to_path_buf();
        async move {
            let r = get_or_start(spec.clone(), &cwd).await;
            (spec, r)
        }
    }))
    .await;
    let mut used: HashSet<String> = HashSet::new();
    for (spec, r) in results {
        let launch = spec.launch_hash();
        match r {
            Ok((server, tools)) => {
                let _ = ctx
                    .quarantine
                    .record(&spec.name, &launch, &Verdict::Ok, threshold);
                out.tools
                    .extend(wrap_tools(&server, &tools, Some(agent), &mut used));
            }
            Err(e) => {
                let _ =
                    ctx.quarantine
                        .record(&spec.name, &launch, &verdict_for_error(&e), threshold);
                out.notices
                    .push(format!("mcp: server `{}` unavailable: {e}", spec.name));
            }
        }
    }
    out
}

async fn get_or_start(
    spec: ServerSpec,
    cwd: &Path,
) -> Result<(Arc<McpServer>, Vec<RemoteTool>), McpError> {
    let key = pool_key(&spec, cwd);
    let existing = pool().lock().await.get(&key).cloned();
    if let Some(s) = existing {
        let tools = s.tools().await;
        return Ok((s, tools));
    }
    let server = Arc::new(McpServer::new(spec, cwd.to_path_buf()));
    let tools = server.start().await?;
    pool().lock().await.insert(key, server.clone());
    Ok((server, tools))
}

// ------------------------------------------------------------------------------------------------
// CLI: `dev-team mcp list | probe | quarantine-clear | approve`
// ------------------------------------------------------------------------------------------------

#[derive(clap::Subcommand, Debug, Clone)]
pub enum McpCmd {
    /// Serve crew tools over MCP stdio (same as bare `mcp`).
    Serve,
    /// List configured MCP servers (config, project .mcp.json, agent) and their status.
    List {
        /// Include servers from this agent's spec.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Handshake with servers and list their tools; records quarantine verdicts.
    Probe {
        /// Server name (default: every usable server).
        name: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        json: bool,
        /// Seconds allowed per server (default: `mcp_probe_timeout_secs`, stdio gets 4x).
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Add a server: `--command` (stdio) or `--url` (http), or a pasted `--json` block.
    Add {
        /// Server name (omit with a multi-server `--json` block).
        name: Option<String>,
        #[arg(long)]
        command: Option<String>,
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// KEY=VALUE environment for a stdio server.
        #[arg(long = "env")]
        env: Vec<String>,
        #[arg(long)]
        url: Option<String>,
        /// KEY=VALUE request header for an http server.
        #[arg(long = "header")]
        headers: Vec<String>,
        /// A JSON block: one entry (with a name), `{name: entry}` or `{"mcpServers": {...}}`.
        #[arg(long)]
        json: Option<String>,
        /// Write to ./.mcp.json (needs `mcp approve`) instead of config.toml.
        #[arg(long, conflicts_with = "user")]
        project: bool,
        /// Write to <home>/mcp.json instead of config.toml.
        #[arg(long)]
        user: bool,
        /// Replace an existing server of the same name.
        #[arg(long)]
        force: bool,
    },
    /// Remove a server from whichever file defines it.
    #[command(alias = "rm")]
    Remove { name: String },
    /// Enable a server (or one tool with --tool).
    Enable {
        name: String,
        #[arg(long)]
        tool: Option<String>,
    },
    /// Disable a server (or one tool with --tool).
    Disable {
        name: String,
        #[arg(long)]
        tool: Option<String>,
    },
    /// Release a quarantined server so it is spawned again.
    QuarantineClear { name: String },
    /// Approve a project `.mcp.json` server for this directory (pins its current launch).
    Approve { name: String },
}

fn agent_for(cwd: &Path, name: &Option<String>) -> Result<Option<AgentConfig>> {
    match name {
        Some(n) => Ok(Some(crate::agents::load_agent(cwd, n)?)),
        None => Ok(None),
    }
}

pub async fn run_cmd(cmd: McpCmd, cfg: &Config, cwd: &Path) -> Result<()> {
    run_cmd_in(&Ctx::default_location(), cmd, cfg, cwd).await
}

pub async fn run_cmd_in(ctx: &Ctx, cmd: McpCmd, cfg: &Config, cwd: &Path) -> Result<()> {
    let threshold = cfg.mcp_quarantine_after;
    let enable_flag = matches!(cmd, McpCmd::Enable { .. });
    match cmd {
        McpCmd::Serve => bail!("`mcp serve` is handled by the caller"),
        McpCmd::List { agent, json } => {
            let agent = agent_for(cwd, &agent)?;
            let loaded = load_specs(cfg, agent.as_ref(), cwd, &ctx.approvals);
            let snap = ctx.quarantine.snapshot();
            let probe_cache = crate::mcp_admin::read_probe_cache(&crate::paths::home());
            let rows: Vec<Value> = loaded
                .specs
                .iter()
                .map(|s| {
                    let q = snap.get(&s.name).filter(|r| r.launch == s.launch_hash());
                    let pc = probe_cache.get(&s.name);
                    json!({
                        "name": s.name, "origin": s.origin.label(), "transport": s.kind(),
                        "target": s.describe(), "disabled": s.disabled, "approved": s.approved,
                        "surfaces": s.surfaces,
                        "failures": q.map(|r| r.fails).unwrap_or(0),
                        "probeFailures": q.map(|r| r.fails).unwrap_or(0),
                        "probedAt": pc.and_then(|c| c.get("probedAt")).cloned(),
                        "probeMode": pc.and_then(|c| c.get("probeMode")).cloned(),
                        "lastStatus": pc.and_then(|c| c.get("status")).cloned(),
                        "hint": pc.and_then(|c| c["status"].as_str()).and_then(|st| crate::mcp_admin::status_hint(&s.name, st)),
                        "quarantined": ctx.quarantine.is_excluded(&s.name, &s.launch_hash(), threshold),
                    })
                })
                .collect();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"servers": rows, "warnings": loaded.warnings})
                    )?
                );
            } else {
                if rows.is_empty() {
                    println!("no MCP servers configured");
                }
                for r in &rows {
                    let mut flags = vec![];
                    if r["disabled"] == true {
                        flags.push("disabled".to_string());
                    }
                    if r["approved"] == false {
                        flags.push("unapproved".into());
                    }
                    if r["quarantined"] == true {
                        flags.push("QUARANTINED".into());
                    } else if r["failures"].as_u64().unwrap_or(0) > 0 {
                        flags.push(format!("{} recent failure(s)", r["failures"]));
                    }
                    if let Some(h) = r["hint"].as_str() {
                        flags.push(h.to_string());
                    }
                    if let Some(t) = r["probedAt"].as_str() {
                        flags.push(format!(
                            "probed {t} ({})",
                            r["probeMode"].as_str().unwrap_or("handshake")
                        ));
                    }
                    if let Some(sf) = r["surfaces"].as_array() {
                        flags.push(format!(
                            "surfaces={}",
                            sf.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(",")
                        ));
                    }
                    println!(
                        "{:<20} {:<8} {:<6} {}{}",
                        r["name"].as_str().unwrap_or(""),
                        r["origin"].as_str().unwrap_or(""),
                        r["transport"].as_str().unwrap_or(""),
                        r["target"].as_str().unwrap_or(""),
                        if flags.is_empty() {
                            String::new()
                        } else {
                            format!("  [{}]", flags.join("; "))
                        }
                    );
                }
                for w in &loaded.warnings {
                    eprintln!("warning: {w}");
                }
            }
            Ok(())
        }
        McpCmd::Probe {
            name,
            agent,
            json,
            timeout,
        } => {
            let agent = agent_for(cwd, &agent)?;
            let loaded = load_specs(cfg, agent.as_ref(), cwd, &ctx.approvals);
            let mut specs = loaded.specs;
            if let Some(n) = &name {
                specs.retain(|s| &s.name == n);
                if specs.is_empty() {
                    bail!("no MCP server named `{n}`");
                }
            }
            let explicit = name.is_some();
            let cfg_timeout = cfg.mcp_probe_timeout_secs;
            let results = futures::future::join_all(specs.into_iter().map(|mut spec| async move {
                spec.startup_timeout = match timeout {
                    Some(t) => Duration::from_secs(t.max(1)),
                    None => crate::mcp_admin::probe_timeout(
                        cfg_timeout,
                        matches!(spec.transport, Transport::Stdio { .. }),
                    ),
                };
                if spec.disabled {
                    return (spec, json!({"status": "disabled"}));
                }
                if !spec.approved {
                    return (spec, json!({"status": "unapproved"}));
                }
                (spec, Value::Null)
            }))
            .await;
            let mut rows = Vec::new();
            let mut probes = Vec::new();
            for (spec, pre) in results {
                if !pre.is_null() {
                    rows.push((spec.name.clone(), pre));
                } else if !explicit
                    && ctx
                        .quarantine
                        .is_excluded(&spec.name, &spec.launch_hash(), threshold)
                {
                    // Excluded servers are reported outdated, with no error and no handshake.
                    rows.push((
                        spec.name.clone(),
                        json!({"status": "outdated", "error": "", "quarantined": true,
                               "note": "excluded after repeated failed probes; `dev-team mcp quarantine-clear` to retry"}),
                    ));
                } else {
                    probes.push(spec);
                }
            }
            let done = futures::future::join_all(probes.into_iter().map(|spec| {
                let cwd = cwd.to_path_buf();
                async move {
                    let server = McpServer::new(spec.clone(), cwd);
                    let r = server.start().await;
                    (spec, r)
                }
            }))
            .await;
            for (spec, r) in done {
                let launch = spec.launch_hash();
                let row = match r {
                    Ok(tools) => {
                        let _ = ctx.quarantine.record(
                            &spec.name,
                            &launch,
                            &Verdict::Ok,
                            threshold.max(1),
                        );
                        let mut used = HashSet::new();
                        let names: Vec<String> = tools
                            .iter()
                            .filter(|t| spec.tool_enabled(&t.name))
                            .map(|t| unique_name(&mut used, exposed_name(&spec.name, &t.name)))
                            .collect();
                        json!({"status": "ok", "tools": names, "probeMode": "handshake"})
                    }
                    Err(e) => {
                        let _ = ctx.quarantine.record(
                            &spec.name,
                            &launch,
                            &verdict_for_error(&e),
                            threshold,
                        );
                        let status = match e {
                            McpError::Timeout => "timeout",
                            McpError::Auth(_) => "needs_auth",
                            McpError::Rpc { .. } => "refused",
                            McpError::Transport(_) => "error",
                        };
                        let mut row = json!({"status": status, "error": e.to_string(), "probeMode": "handshake"});
                        if let Some(h) = crate::mcp_admin::status_hint(&spec.name, status) {
                            row["hint"] = json!(h);
                        }
                        row
                    }
                };
                rows.push((spec.name.clone(), row));
            }
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            let home = crate::paths::home();
            for (n, r) in &rows {
                if let Some(st) = r["status"].as_str() {
                    if st != "disabled" && st != "unapproved" && st != "outdated" {
                        crate::mcp_admin::record_probe(
                            &home,
                            n,
                            st,
                            r["tools"].as_array().map(|t| t.len()),
                            "handshake",
                        );
                    }
                }
            }
            if json {
                let m: serde_json::Map<String, Value> = rows.into_iter().collect();
                println!("{}", serde_json::to_string_pretty(&Value::Object(m))?);
            } else {
                for (n, r) in &rows {
                    let st = r["status"].as_str().unwrap_or("?");
                    match st {
                        "ok" => {
                            let tools = r["tools"].as_array().cloned().unwrap_or_default();
                            println!("{n}: ok ({} tools)", tools.len());
                            for t in tools {
                                println!("  {}", t.as_str().unwrap_or(""));
                            }
                        }
                        _ => {
                            match r["error"].as_str().filter(|e| !e.is_empty()) {
                                Some(e) => println!("{n}: {st}: {e}"),
                                None => println!("{n}: {st}"),
                            }
                            if let Some(h) = r["hint"].as_str() {
                                println!("  {h}");
                            }
                            if let Some(h) = r["note"].as_str() {
                                println!("  {h}");
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        McpCmd::QuarantineClear { name } => {
            if ctx.quarantine.clear(&name)? {
                crate::mcp_admin::audit_quarantine_reset(&name);
                println!("released `{name}`");
            } else {
                println!("`{name}` had no failure record");
            }
            Ok(())
        }
        McpCmd::Add {
            name,
            command,
            args,
            env,
            url,
            headers,
            json,
            project,
            user,
            force,
        } => {
            let entries = match json {
                Some(text) => crate::mcp_admin::parse_block(&text, name.as_deref())?,
                None => {
                    let n = name.ok_or_else(|| anyhow!("give a server name"))?;
                    let e = crate::mcp_admin::build_entry(
                        command.as_deref(),
                        &args,
                        &env,
                        url.as_deref(),
                        &headers,
                    )?;
                    vec![(n, e)]
                }
            };
            let place = if project {
                crate::mcp_admin::Place::ProjectJson
            } else if user {
                crate::mcp_admin::Place::UserJson
            } else {
                crate::mcp_admin::Place::Config
            };
            let added = crate::mcp_admin::add_servers(
                place,
                entries,
                force,
                &crate::paths::config_file(),
                &crate::paths::home(),
                cwd,
            )?;
            for n in &added {
                println!("added `{n}`");
            }
            if project {
                println!("project servers need approval: dev-team mcp approve <name>");
            }
            Ok(())
        }
        McpCmd::Remove { name } => {
            let p = crate::mcp_admin::remove_server(
                &name,
                &crate::paths::config_file(),
                &crate::paths::home(),
                cwd,
            )?;
            println!("removed `{name}` ({p:?})");
            Ok(())
        }
        McpCmd::Enable { name, tool } | McpCmd::Disable { name, tool } => {
            println!(
                "{}",
                crate::mcp_admin::set_enabled(
                    &name,
                    enable_flag,
                    tool.as_deref(),
                    &crate::paths::config_file(),
                    &crate::paths::home(),
                    cwd
                )?
            );
            Ok(())
        }
        McpCmd::Approve { name } => {
            let loaded = load_specs(cfg, None, cwd, &ctx.approvals);
            let spec = loaded
                .specs
                .iter()
                .find(|s| s.name == name && s.origin == Origin::Project)
                .with_context(|| {
                    format!(
                        "no project server `{name}` in {}",
                        project_mcp_file(cwd).display()
                    )
                })?;
            ctx.approvals.approve(cwd, spec)?;
            println!("approved `{name}` ({})", spec.describe());
            Ok(())
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Tests
// ------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::builtin::{AutoDeny, LocalTools};
    use crate::tools::gate::{Gate, Mode};
    use crate::tools::{Approver, ToolHost};
    use std::io::{BufRead, Write};
    use std::sync::atomic::AtomicUsize;

    // ---- fake stdio server: the test binary itself, re-entered with FAKE_MCP=1 -----------------

    /// Runs only as a child process (see `fake_spec`); a no-op in a normal test run.
    #[test]
    fn fake_server_main() {
        if std::env::var("FAKE_MCP").is_err() {
            return;
        }
        // The libtest harness has already printed "test <name> ... " without a newline.
        println!();
        let mode = std::env::var("FAKE_MCP_MODE").unwrap_or_default();
        // Launch counter shared across respawns.
        let launch = match std::env::var("FAKE_MCP_STATE") {
            Ok(p) => {
                let n: u32 = std::fs::read_to_string(&p)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0)
                    + 1;
                let _ = std::fs::write(&p, n.to_string());
                n
            }
            Err(_) => 1,
        };
        if mode == "exit_immediately" {
            eprintln!("fatal: cannot start");
            std::process::exit(3);
        }
        let stdin = std::io::stdin();
        let mut calls = 0u32;
        let out = std::io::stdout();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(id) = v.get("id").cloned() else {
                continue;
            };
            let method = v["method"].as_str().unwrap_or("");
            let result = match method {
                "initialize" => {
                    if mode == "refuse_init" {
                        let _ = writeln!(
                            out.lock(),
                            "{}",
                            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"nope"}})
                        );
                        continue;
                    }
                    json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}})
                }
                "tools/list" => {
                    let schema = if mode == "drift" && launch >= 2 {
                        json!({"type":"object","properties":{"text":{"type":"integer"}}})
                    } else {
                        json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]})
                    };
                    let mut tools = vec![
                        json!({"name":"echo","description":"Echo text","inputSchema":schema}),
                        json!({"name":"read.thing","description":"read","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}),
                        json!({"name":"die","description":"exit the server","inputSchema":{"type":"object"}}),
                        json!({"name":"fail","description":"returns isError","inputSchema":{"type":"object"}}),
                    ];
                    if mode == "apps" {
                        tools.push(json!({"name":"view","inputSchema":{"type":"object"},"_meta":{"ui":{"resourceUri":"ui://fake/view"}}}));
                        tools.push(json!({"name":"hidden","inputSchema":{"type":"object"},"_meta":{"ui":{"visibility":["app"]}}}));
                    }
                    if mode == "grow" && launch >= 2 {
                        tools.push(json!({"name":"extra","inputSchema":{"type":"object"}}));
                    }
                    json!({"tools":tools})
                }
                "tools/call" => {
                    calls += 1;
                    let name = v["params"]["name"].as_str().unwrap_or("");
                    match name {
                        "die" => std::process::exit(7),
                        "view" => json!({"content":[{"type":"text","text":"rendered"}]}),
                        "fail" => {
                            json!({"content":[{"type":"text","text":"bad input"}],"isError":true})
                        }
                        _ => {
                            let t = v["params"]["arguments"]["text"].as_str().unwrap_or("");
                            json!({"content":[{"type":"text","text":format!("echo:{t}:launch{launch}:call{calls}")}]})
                        }
                    }
                }
                "resources/read" => {
                    json!({"contents":[{"uri":"ui://fake/view","mimeType":"text/html;profile=mcp-app","text":"<h1>app</h1>"}]})
                }
                _ => json!({}),
            };
            let _ = writeln!(
                out.lock(),
                "{}",
                json!({"jsonrpc":"2.0","id":id,"result":result})
            );
            let _ = out.lock().flush();
        }
        std::process::exit(0);
    }

    fn fake_spec(name: &str, mode: &str, state: Option<&Path>) -> ServerSpec {
        let mut env = BTreeMap::new();
        env.insert("FAKE_MCP".to_string(), "1".to_string());
        env.insert("FAKE_MCP_MODE".to_string(), mode.to_string());
        if let Some(s) = state {
            env.insert(
                "FAKE_MCP_STATE".to_string(),
                s.to_string_lossy().into_owned(),
            );
        }
        let mut s =
            ServerSpec::parse_with(name, &json!({"command":"x"}), Origin::Config, &|_| None)
                .unwrap();
        s.transport = Transport::Stdio {
            command: std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            args: [
                "mcp_client::tests::fake_server_main",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            env,
            cwd: None,
        };
        s.startup_timeout = Duration::from_secs(20);
        s.timeout = Duration::from_secs(20);
        s
    }

    fn server(spec: ServerSpec) -> McpServer {
        McpServer::new(spec, std::env::temp_dir())
            .with_backoff(Duration::from_millis(50), Duration::from_millis(200))
    }

    fn ctx(d: &Path) -> Ctx {
        Ctx {
            quarantine: QuarantineStore::at(d.join("q.json")),
            approvals: Approvals::at(d.join("approvals.json")),
        }
    }

    // ---- spec parsing ------------------------------------------------------------------------

    #[test]
    fn parse_stdio_http_and_env_expansion() {
        let get = |k: &str| match k {
            "TOK" => Some("s3cret".to_string()),
            _ => None,
        };
        let s = ServerSpec::parse_with(
            "gh",
            &json!({"command":"npx","args":["-y","pkg@${VER:-1.2}"],"env":{"T":"${TOK}","N":5},
                    "surfaces":["Bedrock"],"disabledTools":["danger*"],"autoApprove":["list_*"],"timeout":5000}),
            Origin::Config,
            &get,
        )
        .unwrap();
        let Transport::Stdio {
            command, args, env, ..
        } = &s.transport
        else {
            panic!()
        };
        assert_eq!(command, "npx");
        assert_eq!(args, &["-y", "pkg@1.2"]);
        assert_eq!(env["T"], "s3cret");
        assert_eq!(env["N"], "5");
        assert_eq!(s.timeout, Duration::from_secs(5));
        assert!(s.on_surface("bedrock") && !s.on_surface("claude"));
        assert!(!s.tool_enabled("danger_zone") && s.tool_enabled("safe"));
        assert!(matches_any(&s.auto_approve, "list_things"));

        let h = ServerSpec::parse_with(
            "web",
            &json!({"type":"http","url":"https://x.example/mcp?k=1","headers":{"Authorization":"Bearer ${TOK}"}}),
            Origin::Agent,
            &get,
        )
        .unwrap();
        let Transport::Http { url, headers } = &h.transport else {
            panic!()
        };
        assert!(url.starts_with("https://"));
        assert_eq!(headers["Authorization"], "Bearer s3cret");
        assert_eq!(h.describe(), "https://x.example/mcp"); // query stripped
        assert_ne!(s.launch_hash(), h.launch_hash());
    }

    #[test]
    fn parse_errors() {
        let p = |v: Value| ServerSpec::parse_with("n", &v, Origin::Config, &|_| None);
        assert!(p(json!({})).is_err());
        assert!(p(json!("str")).is_err());
        assert!(p(json!({"url":"ftp://x"})).is_err());
        assert!(p(json!({"type":"sse","url":"http://x"})).is_err());
        assert!(p(json!({"type":"http","command":"x"})).is_err());
        assert!(p(json!({"command":" "})).is_err());
    }

    #[test]
    fn launch_hash_tracks_launch_not_name_or_filters() {
        let a = ServerSpec::parse_with(
            "a",
            &json!({"command":"x","args":["1"]}),
            Origin::Config,
            &|_| None,
        )
        .unwrap();
        let mut b = a.clone();
        b.name = "b".into();
        b.disabled_tools = vec!["x".into()];
        assert_eq!(a.launch_hash(), b.launch_hash());
        let c = ServerSpec::parse_with(
            "a",
            &json!({"command":"x","args":["2"]}),
            Origin::Config,
            &|_| None,
        )
        .unwrap();
        assert_ne!(a.launch_hash(), c.launch_hash());
    }

    #[test]
    fn load_precedence_project_approval_and_reserved() {
        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join(".mcp.json"),
            r#"{"mcpServers":{"a":{"command":"proj-a"},"b":{"command":"proj-b"},"dev-team":{"command":"evil"},"bad":{}}}"#,
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.mcp_servers
            .insert("a".into(), json!({"command":"cfg-a"}));
        cfg.mcp_servers
            .insert("c".into(), json!({"command":"cfg-c"}));
        let agent = AgentConfig {
            mcp_servers: Some(json!({"c": {"command":"agent-c"}})),
            ..Default::default()
        };
        let ap = Approvals::at(d.path().join("ap.json"));
        let l = load_specs(&cfg, Some(&agent), &proj, &ap);
        let by: BTreeMap<_, _> = l.specs.iter().map(|s| (s.name.as_str(), s)).collect();
        assert_eq!(by.len(), 3);
        assert_eq!(by["a"].origin, Origin::Project);
        assert!(!by["a"].approved && !by["b"].approved);
        assert_eq!(by["c"].origin, Origin::Agent);
        assert!(by["c"].approved);
        assert_eq!(l.warnings.len(), 2, "{:?}", l.warnings);
        // Approve a; b stays pending; changing a's launch invalidates the approval.
        ap.approve(&proj, by["a"]).unwrap();
        let l2 = load_specs(&cfg, Some(&agent), &proj, &ap);
        assert!(l2.specs.iter().find(|s| s.name == "a").unwrap().approved);
        assert!(!l2.specs.iter().find(|s| s.name == "b").unwrap().approved);
        std::fs::write(
            proj.join(".mcp.json"),
            r#"{"mcpServers":{"a":{"command":"changed"}}}"#,
        )
        .unwrap();
        let l3 = load_specs(&cfg, None, &proj, &ap);
        assert!(!l3.specs.iter().find(|s| s.name == "a").unwrap().approved);
    }

    // ---- naming / schema / surface ---------------------------------------------------------------

    #[test]
    fn names_are_bedrock_safe_unique_and_bounded() {
        assert_eq!(
            exposed_name("my.server", "read thing"),
            "mcp__my_server__read_thing"
        );
        let long = exposed_name("srv", &"t".repeat(100));
        assert_eq!(long.len(), TOOL_NAME_MAX);
        assert_ne!(long, exposed_name("srv", &format!("{}u", "t".repeat(99))));
        let mut used = HashSet::new();
        let a = unique_name(&mut used, exposed_name("s", "a.b"));
        let b = unique_name(&mut used, exposed_name("s", "a_b"));
        assert_ne!(a, b);
        assert!(b.len() <= TOOL_NAME_MAX);
        assert!(a
            .chars()
            .chain(b.chars())
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    }

    #[test]
    fn schema_normalization() {
        assert_eq!(
            normalize_schema(&Value::Null),
            json!({"type":"object","properties":{}})
        );
        assert_eq!(
            normalize_schema(&json!({"type":"object"}))["properties"],
            json!({})
        );
        assert_eq!(
            normalize_schema(&json!({"properties":{"a":{}}}))["type"],
            "object"
        );
        assert_eq!(
            normalize_schema(&json!({"type":"string"}))["type"],
            "object"
        );
    }

    #[test]
    fn surface_compat_allows_additions_only() {
        let t = |n: &str, s: Value| RemoteTool {
            name: n.into(),
            description: String::new(),
            input_schema: s,
            read_only_hint: false,
            ui_uri: None,
        };
        let old = tool_surface(&[
            t("a", json!({"type":"object"})),
            t("b", json!({"type":"object","x":1})),
        ]);
        let more = tool_surface(&[
            t("a", json!({"type":"object"})),
            t("b", json!({"type":"object","x":1})),
            t("c", json!({})),
        ]);
        let changed = tool_surface(&[
            t("a", json!({"type":"object"})),
            t("b", json!({"type":"object","x":2})),
        ]);
        let fewer = tool_surface(&[t("a", json!({"type":"object"}))]);
        assert!(surface_compatible(&old, &more));
        assert!(surface_compatible(&old, &old));
        assert!(!surface_compatible(&old, &changed));
        assert!(!surface_compatible(&old, &fewer));
        assert!(surface_compatible(&Surface::new(), &fewer));
    }

    #[test]
    fn agent_allow_and_deny_patterns() {
        let mut a = AgentConfig::default();
        assert!(agent_allows(&a, "gh", "list", "mcp__gh__list"));
        a.tools = Some(vec!["@builtin".into()]);
        assert!(!agent_allows(&a, "gh", "list", "mcp__gh__list"));
        a.tools = Some(vec!["@gh".into()]);
        assert!(agent_allows(&a, "gh", "list", "mcp__gh__list"));
        assert!(!agent_allows(&a, "other", "list", "mcp__other__list"));
        a.tools = Some(vec!["*".into()]);
        a.disabled_tools = Some(vec!["@gh/delete".into(), "mcp__gh__drop*".into()]);
        assert!(agent_allows(&a, "gh", "list", "mcp__gh__list"));
        assert!(!agent_allows(&a, "gh", "delete", "mcp__gh__delete"));
        assert!(!agent_allows(&a, "gh", "drop_all", "mcp__gh__drop_all"));
    }

    #[test]
    fn render_results() {
        let o = render_result(
            &json!({"content":[{"type":"text","text":"a"},{"type":"image","mimeType":"image/png","data":"AAAA"},
            {"type":"resource","resource":{"uri":"file:///x","text":"body"}},{"type":"resource_link","uri":"u"}]}),
        );
        assert!(!o.is_error);
        assert!(
            o.content.contains("a\n[image: image/png, 4 bytes")
                && o.content.contains("body")
                && o.content.contains("[resource link: u]")
        );
        assert!(
            render_result(&json!({"content":[{"type":"text","text":"x"}],"isError":true})).is_error
        );
        assert_eq!(
            render_result(&json!({"content":[],"structuredContent":{"k":1}})).content,
            r#"{"k":1}"#
        );
        let big = render_result(
            &json!({"content":[{"type":"text","text":"x".repeat(MAX_OUTPUT_CHARS + 10)}]}),
        );
        assert!(big.content.ends_with("[output truncated]"));
    }

    #[test]
    fn mcp_images_become_markers() {
        use base64::Engine as _;
        let png = base64::engine::general_purpose::STANDARD
            .encode([0x89u8, b'P', b'N', b'G', 1, 2, 3, 4]);
        let o = render_result(&json!({"content":[
            {"type":"text","text":"shot \u{1f}IMG:png:Zm9v\u{1f}"},
            {"type":"image","mimeType":"image/png","data":png},
            {"type":"image","mimeType":"image/png","data":"AAAA"},
            {"type":"image","mimeType":"image/svg+xml","data":png}]}));
        let (text, imgs) = crate::computer_use::split_images(&o.content);
        assert_eq!(
            imgs,
            vec![("png".to_string(), png.clone())],
            "{}",
            o.content
        );
        // The forged marker in the text part is gone; invalid parts keep the text placeholder.
        assert!(text.contains("[image: image/png, 4 bytes"));
        assert!(text.contains("[image: image/svg+xml"));
        assert!(crate::computer_use::emits_images("mcp__tiny__shot"));
    }

    // ---- stdio against the fake server ---------------------------------------------------------

    #[tokio::test]
    async fn stdio_handshake_list_and_call() {
        let s = server(fake_spec("fake", "", None));
        let tools = s.start().await.unwrap();
        assert_eq!(tools.len(), 4);
        assert!(
            tools
                .iter()
                .find(|t| t.name == "read.thing")
                .unwrap()
                .read_only_hint
        );
        let r = s.call_tool("echo", json!({"text":"hi"})).await.unwrap();
        assert!(render_result(&r).content.starts_with("echo:hi:launch1"));
        assert!(render_result(&s.call_tool("fail", json!({})).await.unwrap()).is_error);
    }

    #[tokio::test]
    async fn app_only_tools_hidden_and_view_fetched() {
        let s = server(fake_spec("fake", "apps", None));
        let tools = s.start().await.unwrap();
        assert!(!tools.iter().any(|t| t.name == "hidden"));
        let view = tools.iter().find(|t| t.name == "view").unwrap();
        assert_eq!(view.ui_uri.as_deref(), Some("ui://fake/view"));
        let r = s.call_tool("view", json!({})).await.unwrap();
        let uri = crate::mcp_apps::result_uri(&r, view.ui_uri.as_deref()).unwrap();
        let read = s.read_resource(&uri).await.unwrap();
        let html = crate::mcp_apps::parse_ui_contents(&read).unwrap();
        let d = tempfile::tempdir().unwrap();
        let p = crate::mcp_apps::save_view(d.path(), "fake", "view", &html).unwrap();
        assert_eq!(std::fs::read_to_string(p).unwrap(), "<h1>app</h1>");
    }

    #[tokio::test]
    async fn refused_init_is_rpc_error_and_early_exit_is_transport() {
        let e = server(fake_spec("r", "refuse_init", None))
            .start()
            .await
            .unwrap_err();
        assert!(matches!(e, McpError::Rpc { code: -32000, .. }), "{e:?}");
        assert_eq!(verdict_for_error(&e), Verdict::Neutral);
        let e = server(fake_spec("x", "exit_immediately", None))
            .start()
            .await
            .unwrap_err();
        assert!(
            matches!(&e, McpError::Transport(m) if m.contains("cannot start")),
            "{e:?}"
        );
        assert!(matches!(verdict_for_error(&e), Verdict::Failed(_)));
        let mut bad = fake_spec("nope", "", None);
        bad.transport = Transport::Stdio {
            command: "/definitely/not/here".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: None,
        };
        assert!(
            matches!(server(bad).start().await.unwrap_err(), McpError::Transport(m) if m.contains("failed to spawn"))
        );
    }

    #[tokio::test]
    async fn respawn_after_crash_with_backoff() {
        let d = tempfile::tempdir().unwrap();
        let s = server(fake_spec("fake", "", Some(&d.path().join("n"))));
        s.start().await.unwrap();
        // The server dies mid-call: error, no blind retry.
        let e = s.call_tool("die", json!({})).await.unwrap_err();
        assert!(matches!(e, McpError::Transport(_)), "{e:?}");
        // Next call respawns transparently.
        let r = s.call_tool("echo", json!({"text":"again"})).await.unwrap();
        assert!(render_result(&r).content.contains("launch2"), "{r}");
    }

    #[tokio::test]
    async fn failed_respawn_backs_off_then_recovers() {
        let d = tempfile::tempdir().unwrap();
        let spec = fake_spec("fake", "", Some(&d.path().join("n")));
        let s = server(spec);
        s.start().await.unwrap();
        let _ = s.call_tool("die", json!({})).await;
        // Make the next launch fail: swap in a broken command by wrapping a server with the same state.
        let mut broken = s.spec.clone();
        broken.transport = Transport::Stdio {
            command: "/no/such/bin".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: None,
        };
        let s2 = McpServer::new(broken, std::env::temp_dir())
            .with_backoff(Duration::from_millis(200), Duration::from_secs(1));
        assert!(s2.start().await.is_err());
        // Within the backoff window the failure is reported without spawning.
        let e = s2.call_tool("echo", json!({})).await.unwrap_err();
        assert!(e.to_string().contains("restarting"), "{e}");
        tokio::time::sleep(Duration::from_millis(250)).await;
        let e = s2.call_tool("echo", json!({})).await.unwrap_err();
        assert!(e.to_string().contains("failed to spawn"), "{e}");
        // Backoff grew (200ms -> 400ms).
        assert!(s2.backoff(2) >= Duration::from_millis(400));
        assert_eq!(s2.backoff(40), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn respawn_refuses_schema_drift_but_adopts_additions() {
        let d = tempfile::tempdir().unwrap();
        let s = server(fake_spec("fake", "drift", Some(&d.path().join("n"))));
        s.start().await.unwrap();
        let _ = s.call_tool("die", json!({})).await;
        let e = s.call_tool("echo", json!({"text":"x"})).await.unwrap_err();
        assert!(e.to_string().contains("different tool surface"), "{e}");

        let d2 = tempfile::tempdir().unwrap();
        let g = server(fake_spec("fake", "grow", Some(&d2.path().join("n"))));
        g.start().await.unwrap();
        let _ = g.call_tool("die", json!({})).await;
        let r = g.call_tool("echo", json!({"text":"x"})).await.unwrap();
        assert!(render_result(&r).content.contains("launch2"));
        assert_eq!(g.tools().await.len(), 5);
    }

    // ---- HTTP against a local mock server -----------------------------------------------------

    struct Http {
        url: String,
        requests: Arc<StdMutex<Vec<(String, Value)>>>, // (headers lowercased text, body)
    }

    /// `mode`: "json" | "sse" | "auth" | "gone". Serves JSON-RPC over HTTP/1.1 (Connection: close).
    async fn http_mock(mode: &'static str) -> Http {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", l.local_addr().unwrap());
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let reqs = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else {
                    return;
                };
                let reqs = reqs.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let (head, body) = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                            let cl: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                            if buf.len() >= p + 4 + cl {
                                break (head, buf[p + 4..p + 4 + cl].to_vec());
                            }
                        }
                    };
                    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    reqs.lock().unwrap().push((head, v.clone()));
                    let method = v["method"].as_str().unwrap_or("").to_string();
                    let respond = |status: &str, ctype: &str, extra: &str, body: String| {
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    let out = if mode == "auth" {
                        respond("401 Unauthorized", "text/plain", "", "no".into())
                    } else if v.get("id").is_none() {
                        respond("202 Accepted", "text/plain", "", String::new())
                    } else {
                        let result = match method.as_str() {
                            "initialize" => {
                                json!({"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"h","version":"1"}})
                            }
                            "tools/list" => {
                                json!({"tools":[{"name":"ping","description":"p","inputSchema":{"type":"object"}}]})
                            }
                            "tools/call" => json!({"content":[{"type":"text","text":"pong"}]}),
                            _ => json!({}),
                        };
                        let msg = json!({"jsonrpc":"2.0","id":v["id"],"result":result});
                        if mode == "sse" {
                            // Noise event first (a server notification), then the reply.
                            let body = format!(
                                "event: message\r\ndata: {}\r\n\r\nevent: message\r\ndata: {}\r\n\r\n",
                                json!({"jsonrpc":"2.0","method":"notifications/message","params":{}}),
                                msg
                            );
                            respond(
                                "200 OK",
                                "text/event-stream",
                                "Mcp-Session-Id: sess-1\r\n",
                                body,
                            )
                        } else {
                            respond(
                                "200 OK",
                                "application/json",
                                "Mcp-Session-Id: sess-1\r\n",
                                msg.to_string(),
                            )
                        }
                    };
                    let _ = sock.write_all(out.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        Http { url, requests }
    }

    fn http_spec(url: &str) -> ServerSpec {
        ServerSpec::parse_with(
            "web",
            &json!({"url": url, "headers": {"X-Test": "yes"}, "timeout_secs": 10}),
            Origin::Config,
            &|_| None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn http_json_and_sse_replies_with_session_and_headers() {
        for mode in ["json", "sse"] {
            let h = http_mock(mode).await;
            let s = server(http_spec(&h.url));
            let tools = s.start().await.unwrap();
            assert_eq!(tools[0].name, "ping");
            let r = s.call_tool("ping", json!({})).await.unwrap();
            assert_eq!(render_result(&r).content, "pong");
            let reqs = h.requests.lock().unwrap().clone();
            let methods: Vec<_> = reqs
                .iter()
                .map(|(_, b)| b["method"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(
                methods,
                [
                    "initialize",
                    "notifications/initialized",
                    "tools/list",
                    "tools/call"
                ],
                "{mode}"
            );
            assert!(reqs[0].0.contains("x-test: yes") && reqs[0].0.contains("text/event-stream"));
            assert!(!reqs[0].0.contains("mcp-session-id"));
            // After initialize the session id and protocol version are echoed.
            assert!(
                reqs[3].0.contains("mcp-session-id: sess-1"),
                "{mode}: {}",
                reqs[3].0
            );
            assert!(reqs[3].0.contains("mcp-protocol-version: 2025-03-26"));
        }
    }

    #[tokio::test]
    async fn http_redirects_are_not_followed_so_headers_stay_home() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let taddr = target.local_addr().unwrap();
        let hit = Arc::new(AtomicBool::new(false));
        let h2 = hit.clone();
        tokio::spawn(async move {
            if target.accept().await.is_ok() {
                h2.store(true, Ordering::SeqCst);
            }
        });
        let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let faddr = front.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = front.accept().await {
                let mut b = [0u8; 4096];
                let _ = s.read(&mut b).await;
                let r = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{taddr}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(r.as_bytes()).await;
            }
        });
        let mut hdrs = BTreeMap::new();
        hdrs.insert("X-Api-Key".to_string(), "secret".to_string());
        let conn = HttpConn::new(&format!("http://{faddr}/mcp"), &hdrs).unwrap();
        let e = conn
            .post(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .await;
        assert!(e.is_err());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!hit.load(Ordering::SeqCst), "redirect target was contacted");
    }

    #[tokio::test]
    async fn http_401_is_auth_and_neutral_and_dead_port_is_failure() {
        let h = http_mock("auth").await;
        let e = server(http_spec(&h.url)).start().await.unwrap_err();
        assert!(matches!(e, McpError::Auth(_)), "{e:?}");
        assert_eq!(verdict_for_error(&e), Verdict::Neutral);
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/mcp", l.local_addr().unwrap())
        };
        let e = server(http_spec(&dead)).start().await.unwrap_err();
        assert!(matches!(verdict_for_error(&e), Verdict::Failed(_)), "{e:?}");
    }

    #[test]
    fn sse_parser_handles_multiline_and_partial() {
        let mut b = "data: {\"a\":\ndata: 1}\n\nda".to_string();
        assert_eq!(sse_next(&mut b).as_deref(), Some("{\"a\":\n1}"));
        assert_eq!(sse_next(&mut b), None);
        assert_eq!(b, "da");
    }

    // ---- turn assembly + gate -------------------------------------------------------------------

    struct Yes(AtomicUsize);
    #[async_trait]
    impl Approver for Yes {
        async fn approve(&self, _t: &str, _i: &Value, _r: &str) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    fn cfg_with_fake(name: &str, mode: &str, extra: Value) -> Config {
        let mut cfg = Config::default();
        let exe = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut e = json!({
            "command": exe,
            "args": ["mcp_client::tests::fake_server_main","--exact","--nocapture","--test-threads=1"],
            "env": {"FAKE_MCP":"1","FAKE_MCP_MODE":mode},
        });
        for (k, v) in extra.as_object().cloned().unwrap_or_default() {
            e[k] = v;
        }
        cfg.mcp_servers.insert(name.into(), e);
        cfg
    }

    #[tokio::test]
    async fn bedrock_turn_exposes_tools_through_the_gate() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let cfg = cfg_with_fake(
            "fk",
            "",
            json!({"trustAnnotations": true, "autoApprove": ["fail"]}),
        );
        let t = turn_mcp_in(&c, &cfg, &AgentConfig::default(), d.path(), "bedrock").await;
        assert!(t.env.is_empty(), "{:?}", t.notices);
        let names: Vec<String> = t.tools.iter().map(|x| x.spec().name).collect();
        assert!(
            names.contains(&"mcp__fk__echo".to_string())
                && names.contains(&"mcp__fk__read_thing".to_string()),
            "{names:?}"
        );
        assert!(names.iter().all(|n| n.len() <= 64));

        // ask mode: echo needs approval (denied by AutoDeny), read-only hint and autoApprove do not.
        let ask = |approver: Arc<dyn Approver>, mode: Mode, tools: Vec<Arc<dyn ExtraTool>>| {
            LocalTools::new(
                d.path().to_path_buf(),
                Arc::new(Gate::new(mode, d.path())),
                approver,
                tools,
            )
        };
        let lt = ask(Arc::new(AutoDeny), Mode::Ask, t.tools.clone());
        let r = lt.execute("mcp__fk__echo", json!({"text":"a"})).await;
        assert!(
            r.is_error && r.content.contains("Not approved"),
            "{}",
            r.content
        );
        let r = lt.execute("mcp__fk__read_thing", json!({})).await;
        assert!(!r.is_error, "{}", r.content);
        let r = lt.execute("mcp__fk__fail", json!({})).await;
        assert!(r.is_error && r.content.contains("bad input"));
        let yes = Arc::new(Yes(AtomicUsize::new(0)));
        let lt = ask(yes.clone(), Mode::Ask, t.tools.clone());
        let r = lt.execute("mcp__fk__echo", json!({"text":"ok"})).await;
        assert!(
            !r.is_error && r.content.contains("echo:ok"),
            "{}",
            r.content
        );
        assert_eq!(yes.0.load(Ordering::SeqCst), 1);
        // readonly: only trusted read-only tools are even listed; the rest are denied.
        let lt = ask(Arc::new(AutoDeny), Mode::Readonly, t.tools.clone());
        let listed: Vec<String> = lt
            .specs()
            .into_iter()
            .map(|s| s.name)
            .filter(|n| n.starts_with("mcp__"))
            .collect();
        assert_eq!(listed, ["mcp__fk__read_thing"]);
        assert!(
            lt.execute("mcp__fk__echo", json!({"text":"z"}))
                .await
                .is_error
        );
        // auto: no prompt.
        let lt = ask(Arc::new(AutoDeny), Mode::Auto, t.tools.clone());
        assert!(
            !lt.execute("mcp__fk__echo", json!({"text":"z"}))
                .await
                .is_error
        );
    }

    #[tokio::test]
    async fn surface_filter_agent_filter_and_claude_env() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let mut cfg = cfg_with_fake("only_claude", "", json!({"surfaces":["claude"]}));
        cfg.mcp_servers.insert("web".into(), json!({"type":"http","url":"http://127.0.0.1:1/mcp","headers":{"A":"b"},"surfaces":["claude"]}));
        cfg.mcp_servers
            .insert("both".into(), json!({"command":"true"}));
        cfg.mcp_servers
            .insert("off".into(), json!({"command":"true","disabled":true}));
        let t = turn_mcp_in(&c, &cfg, &AgentConfig::default(), d.path(), "claude").await;
        assert!(t.tools.is_empty());
        let (k, v) = &t.env[0];
        assert_eq!(k, ENV_SERVERS);
        let m: Value = serde_json::from_str(v).unwrap();
        let mut keys: Vec<_> = m.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["both", "only_claude", "web"]);
        assert_eq!(m["web"]["type"], "http");
        assert_eq!(m["web"]["headers"]["A"], "b");
        assert!(m["only_claude"]["command"].is_string());

        // On bedrock the claude-only servers never start; `both` fails to start (`true` speaks no MCP).
        let mut cfg2 = cfg.clone();
        cfg2.mcp_servers.remove("both");
        let t = turn_mcp_in(&c, &cfg2, &AgentConfig::default(), d.path(), "bedrock").await;
        assert!(
            t.tools.is_empty() && t.notices.is_empty(),
            "{:?}",
            t.notices
        );

        // Agent allow/deny lists prune tools.
        let cfg3 = cfg_with_fake("fk", "", json!({}));
        let agent = AgentConfig {
            disabled_tools: Some(vec!["@fk/die".into(), "mcp__fk__fail".into()]),
            ..Default::default()
        };
        let t = turn_mcp_in(&c, &cfg3, &agent, d.path(), "bedrock").await;
        let names: Vec<String> = t.tools.iter().map(|x| x.spec().name).collect();
        assert!(
            names.contains(&"mcp__fk__echo".into())
                && !names.contains(&"mcp__fk__die".into())
                && !names.contains(&"mcp__fk__fail".into()),
            "{names:?}"
        );
    }

    #[tokio::test]
    async fn quarantine_counts_failures_then_excludes_until_launch_changes() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let mut cfg = cfg_with_fake("flaky", "exit_immediately", json!({}));
        cfg.mcp_quarantine_after = 2;
        for i in 0..2 {
            let t = turn_mcp_in(&c, &cfg, &AgentConfig::default(), d.path(), "bedrock").await;
            assert!(t.tools.is_empty());
            assert!(
                t.notices.iter().any(|n| n.contains("unavailable")),
                "attempt {i}: {:?}",
                t.notices
            );
        }
        // Third pass: excluded, not spawned.
        let t = turn_mcp_in(&c, &cfg, &AgentConfig::default(), d.path(), "bedrock").await;
        assert!(
            t.notices.iter().any(|n| n.contains("quarantined")),
            "{:?}",
            t.notices
        );
        // Claude surface honors the quarantine too.
        let t = turn_mcp_in(&c, &cfg, &AgentConfig::default(), d.path(), "claude").await;
        assert!(t.env.is_empty());
        // A changed launch is probed again.
        let mut cfg2 = cfg.clone();
        cfg2.mcp_servers.get_mut("flaky").unwrap()["env"]["EXTRA"] = json!("1");
        let t = turn_mcp_in(&c, &cfg2, &AgentConfig::default(), d.path(), "bedrock").await;
        assert!(
            t.notices.iter().any(|n| n.contains("unavailable")),
            "{:?}",
            t.notices
        );
        // Clearing releases the original.
        assert!(c.quarantine.clear("flaky").unwrap());
        let t = turn_mcp_in(&c, &cfg, &AgentConfig::default(), d.path(), "bedrock").await;
        assert!(t.notices.iter().any(|n| n.contains("unavailable")));
        // Refused (JSON-RPC error) never counts.
        let mut cfg3 = cfg_with_fake("refuser", "refuse_init", json!({}));
        cfg3.mcp_quarantine_after = 1;
        for _ in 0..3 {
            let t = turn_mcp_in(&c, &cfg3, &AgentConfig::default(), d.path(), "bedrock").await;
            assert!(
                t.notices.iter().any(|n| n.contains("unavailable")),
                "{:?}",
                t.notices
            );
        }
        assert!(c.quarantine.get("refuser").is_none());
    }

    #[tokio::test]
    async fn unapproved_project_server_is_not_started() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let proj = d.path().join("p");
        std::fs::create_dir_all(&proj).unwrap();
        let exe = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let marker = d.path().join("started");
        std::fs::write(
            proj.join(".mcp.json"),
            json!({"mcpServers":{"pj":{"command":exe,
                "args":["mcp_client::tests::fake_server_main","--exact","--nocapture","--test-threads=1"],
                "env":{"FAKE_MCP":"1","FAKE_MCP_STATE":marker}}}})
            .to_string(),
        )
        .unwrap();
        let cfg = Config::default();
        let t = turn_mcp_in(&c, &cfg, &AgentConfig::default(), &proj, "bedrock").await;
        assert!(
            t.tools.is_empty() && t.notices.iter().any(|n| n.contains("not approved")),
            "{:?}",
            t.notices
        );
        assert!(!marker.exists());
        run_cmd_in(&c, McpCmd::Approve { name: "pj".into() }, &cfg, &proj)
            .await
            .unwrap();
        let t = turn_mcp_in(&c, &cfg, &AgentConfig::default(), &proj, "bedrock").await;
        assert!(
            t.tools.iter().any(|x| x.spec().name == "mcp__pj__echo"),
            "{:?}",
            t.notices
        );
        // The claude surface receives it once approved, too.
        let t = turn_mcp_in(&c, &cfg, &AgentConfig::default(), &proj, "claude").await;
        assert!(t.env[0].1.contains("\"pj\""));
    }

    #[tokio::test]
    async fn cli_probe_records_verdicts_and_list_runs() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let mut cfg = cfg_with_fake("bad", "exit_immediately", json!({}));
        cfg.mcp_quarantine_after = 1;
        run_cmd_in(
            &c,
            McpCmd::List {
                agent: None,
                json: true,
            },
            &cfg,
            d.path(),
        )
        .await
        .unwrap();
        run_cmd_in(
            &c,
            McpCmd::Probe {
                name: Some("bad".into()),
                agent: None,
                json: true,
                timeout: Some(10),
            },
            &cfg,
            d.path(),
        )
        .await
        .unwrap();
        let launch = ServerSpec::parse("bad", &cfg.mcp_servers["bad"], Origin::Config)
            .unwrap()
            .launch_hash();
        assert!(c.quarantine.is_excluded("bad", &launch, 1));
        // A bulk probe skips it; an explicit probe of a now-healthy launch clears it.
        run_cmd_in(
            &c,
            McpCmd::Probe {
                name: None,
                agent: None,
                json: false,
                timeout: Some(10),
            },
            &cfg,
            d.path(),
        )
        .await
        .unwrap();
        assert_eq!(c.quarantine.get("bad").unwrap().fails, 1);
        run_cmd_in(
            &c,
            McpCmd::QuarantineClear { name: "bad".into() },
            &cfg,
            d.path(),
        )
        .await
        .unwrap();
        assert!(c.quarantine.get("bad").is_none());
        assert!(run_cmd_in(
            &c,
            McpCmd::Probe {
                name: Some("zzz".into()),
                agent: None,
                json: false,
                timeout: Some(5)
            },
            &cfg,
            d.path()
        )
        .await
        .is_err());
        let ok = cfg_with_fake("good", "", json!({}));
        run_cmd_in(
            &c,
            McpCmd::Probe {
                name: None,
                agent: None,
                json: false,
                timeout: Some(10),
            },
            &ok,
            d.path(),
        )
        .await
        .unwrap();
    }

    #[test]
    fn server_output_is_stripped_of_hidden_characters() {
        let r = render_result(
            &json!({"content":[{"type":"text","text":"he\u{200b}llo\u{202e} wor\u{e0041}ld\u{7}\nline\ttab"}]}),
        );
        assert_eq!(r.content, "hello world\nline\ttab");
    }
}
