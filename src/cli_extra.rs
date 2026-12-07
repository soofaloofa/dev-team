//! Top-level commands from KiroCrew's grouped help that are not tied to the chat engine:
//! `trace`, `ledger-sweep`, `tmp reclaim`, `sandbox`, `resource-subs`, `manifest`, `open`, `agent`.
//! Everything here works offline and without a configured backend.
use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Subcommand, Debug)]
pub enum ExtraCmd {
    /// Per-turn span files: `trace show <key>` draws a turn waterfall, `trace list`.
    Trace {
        #[command(subcommand)]
        cmd: crate::trace::TraceCmd,
    },
    /// List finished session/work ledgers (dry run); `--purge` deletes them (never an MCP tool).
    LedgerSweep(LedgerSweepArgs),
    /// Temp-dir housekeeping.
    Tmp {
        #[command(subcommand)]
        cmd: TmpCmd,
    },
    /// OS sandbox profile: check this host, show the profile, install hints.
    Sandbox {
        #[command(subcommand)]
        cmd: SandboxCmd,
    },
    /// MCP resource subscriptions: list, remove.
    ResourceSubs {
        #[command(subcommand)]
        cmd: SubsCmd,
    },
    /// Print the Slack app manifest for the messaging gateway.
    Manifest(ManifestArgs),
    /// Print (and open) the deep link to a session.
    Open {
        /// Session id or prefix.
        session: String,
        /// Only print the link.
        #[arg(long)]
        print: bool,
    },
    /// One agent: validate its spec, pin it as the default.
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },
}

#[derive(Args, Debug, Clone)]
pub struct LedgerSweepArgs {
    /// Delete the finished ledgers listed (irreversible; without it nothing is touched).
    #[arg(long)]
    pub purge: bool,
    /// With --purge: only ledgers idle at least this many days.
    #[arg(long, default_value_t = 30)]
    pub older_than_days: u64,
    /// With --purge: also delete ledgers that cannot be read at all.
    #[arg(long)]
    pub purge_unreadable: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum TmpCmd {
    /// Remove idle temp trees you own (checked: no symlinks, no other owners, no live files).
    Reclaim {
        paths: Vec<PathBuf>,
        /// List what would be removed.
        #[arg(long)]
        dry_run: bool,
        /// A tree with a file modified this recently (seconds) is considered in use.
        #[arg(long, default_value_t = 300)]
        idle_secs: u64,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum SandboxCmd {
    /// Is a sandbox backend usable on this host (exit 1 when not)?
    Check,
    /// Print the profile the standard/strict tier would apply to the current directory.
    Profile {
        #[arg(long, default_value = "standard")]
        tier: String,
    },
    /// Install guidance for this OS (sandbox-exec ships with macOS; bubblewrap on Linux).
    Install,
}

#[derive(Subcommand, Debug, Clone)]
pub enum SubsCmd {
    /// List subscriptions (server, uri, session).
    List,
    /// Remove one subscription by id, or all of a server's with `--server`.
    Remove {
        id: Option<String>,
        #[arg(long)]
        server: Option<String>,
    },
}

#[derive(Args, Debug, Clone)]
pub struct ManifestArgs {
    /// Display name of the bot (the alias people @mention).
    #[arg(long, default_value = "dev-team")]
    pub alias: String,
    /// Public https base URL of this gateway (request URLs are `<url>/slack/events`).
    #[arg(long, default_value = "https://YOUR-HOST")]
    pub url: String,
}

#[derive(Subcommand, Debug, Clone)]
pub enum AgentCmd {
    /// Check one agent spec (or all); same as `agents validate`.
    Validate {
        target: Option<String>,
        /// Print the JSON Schema of an agent spec and exit.
        #[arg(long)]
        print_schema: bool,
        /// Do not warn about unknown fields.
        #[arg(long)]
        allow_unknown_fields: bool,
    },
    /// Start new sessions with this agent when none is named (`agent.default_agent`).
    Pin { name: String },
    /// Remove the pin.
    Unpin,
}

/// Run a command; the return value is the process exit code.
pub fn run(cmd: ExtraCmd, cwd: &Path) -> Result<i32> {
    match cmd {
        ExtraCmd::Trace { cmd } => {
            println!(
                "{}",
                crate::trace::run_cmd(cmd, &crate::trace::trace_dir())?
            );
            Ok(0)
        }
        ExtraCmd::LedgerSweep(a) => {
            let store = crate::store::sessions::SessionStore::default_location();
            let root = store.root().to_path_buf();
            let rep = ledger_sweep(
                &root,
                &|id| session_state(&store, id),
                &a,
                SystemTime::now(),
            );
            print!("{}", rep.render(&a));
            Ok(if rep.failed > 0 { 1 } else { 0 })
        }
        ExtraCmd::Tmp {
            cmd:
                TmpCmd::Reclaim {
                    paths,
                    dry_run,
                    idle_secs,
                },
        } => {
            if paths.is_empty() {
                bail!("give at least one path");
            }
            let roots = tmp_roots();
            let mut bad = 0;
            for p in &paths {
                match reclaim(p, &roots, Duration::from_secs(idle_secs), dry_run) {
                    Ok(Reclaimed::Removed(n)) => println!("removed {} ({n} file(s))", p.display()),
                    Ok(Reclaimed::WouldRemove(n)) => {
                        println!("would remove {} ({n} file(s))", p.display())
                    }
                    Ok(Reclaimed::Busy) => {
                        println!("skipped {}: in use (recently modified)", p.display());
                        bad += 1;
                    }
                    Err(e) => {
                        eprintln!("refused {}: {e}", p.display());
                        bad += 1;
                    }
                }
            }
            Ok(if bad > 0 { 1 } else { 0 })
        }
        ExtraCmd::Sandbox { cmd } => sandbox_cmd(cmd, cwd),
        ExtraCmd::ResourceSubs { cmd } => {
            println!("{}", subs_cmd(cmd, &subs_file())?);
            Ok(0)
        }
        ExtraCmd::Manifest(a) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&slack_manifest(&a.alias, &a.url))?
            );
            Ok(0)
        }
        ExtraCmd::Open { session, print } => {
            let store = crate::store::sessions::SessionStore::default_location();
            let id = store.resolve(&session)?;
            let link = session_link(&id);
            println!("{link}");
            if !print && link.starts_with("http") {
                let opener = if cfg!(target_os = "macos") {
                    "open"
                } else {
                    "xdg-open"
                };
                let _ = std::process::Command::new(opener)
                    .arg(&link)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
            Ok(0)
        }
        ExtraCmd::Agent { cmd } => agent_cmd(cmd, cwd),
    }
}

// ---------------------------------------------------------------- ledger-sweep

#[derive(Debug, Clone, PartialEq)]
pub struct LedgerRow {
    pub path: PathBuf,
    pub kind: &'static str,
    pub session: String,
    pub status: LedgerStatus,
    pub age_days: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerStatus {
    /// Every item is closed, or the owning session is gone/archived.
    Finished,
    Active,
    Unreadable,
}

#[derive(Debug, Default)]
pub struct SweepReport {
    pub rows: Vec<LedgerRow>,
    pub purged: Vec<PathBuf>,
    pub failed: usize,
}

/// Owning session state: `Some(closed)`, `None` when the session no longer exists.
pub fn session_state(store: &crate::store::sessions::SessionStore, id: &str) -> Option<bool> {
    store.meta(id).ok().map(|m| m.closed)
}

pub fn ledger_sweep(
    root: &Path,
    session: &dyn Fn(&str) -> Option<bool>,
    a: &LedgerSweepArgs,
    now: SystemTime,
) -> SweepReport {
    let mut rep = SweepReport::default();
    let Ok(rd) = std::fs::read_dir(root) else {
        return rep;
    };
    let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    files.sort();
    for p in files {
        let Some(name) = p.file_name().and_then(|n| n.to_str()).map(String::from) else {
            continue;
        };
        let (kind, sid) = if let Some(s) = name.strip_suffix(".work.jsonl") {
            ("work", s.to_string())
        } else if let Some(s) = name.strip_suffix(".ledger.jsonl") {
            ("session", s.to_string())
        } else {
            continue;
        };
        let md = std::fs::metadata(&p).ok();
        let bytes = md.as_ref().map(|m| m.len()).unwrap_or(0);
        let age_days = md
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs() / 86_400)
            .unwrap_or(0);
        let text = std::fs::read_to_string(&p).unwrap_or_default();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let good = lines
            .iter()
            .filter(|l| serde_json::from_str::<Value>(l).is_ok())
            .count();
        let status = if !lines.is_empty() && good == 0 {
            LedgerStatus::Unreadable
        } else {
            match session(&sid) {
                // Session removed or archived: nothing will write this ledger again.
                None | Some(true) => LedgerStatus::Finished,
                Some(false) => {
                    if kind == "work" {
                        let board = crate::work_ledger::WorkLedger::new(root).fold(&sid);
                        if !board.items.is_empty()
                            && board.items.values().all(|i| i.state != "open")
                        {
                            LedgerStatus::Finished
                        } else {
                            LedgerStatus::Active
                        }
                    } else {
                        LedgerStatus::Active
                    }
                }
            }
        };
        rep.rows.push(LedgerRow {
            path: p,
            kind,
            session: sid,
            status,
            age_days,
            bytes,
        });
    }
    if a.purge {
        for r in &rep.rows {
            let eligible = match r.status {
                LedgerStatus::Finished => r.age_days >= a.older_than_days,
                LedgerStatus::Unreadable => a.purge_unreadable,
                LedgerStatus::Active => false,
            };
            if !eligible {
                continue;
            }
            match std::fs::remove_file(&r.path) {
                Ok(()) => rep.purged.push(r.path.clone()),
                Err(_) => rep.failed += 1,
            }
        }
    }
    rep
}

impl SweepReport {
    pub fn render(&self, a: &LedgerSweepArgs) -> String {
        let mut o = String::new();
        let shown: Vec<_> = self
            .rows
            .iter()
            .filter(|r| r.status != LedgerStatus::Active)
            .collect();
        if shown.is_empty() {
            o.push_str("no finished ledgers\n");
        }
        for r in shown {
            o.push_str(&format!(
                "{:<10} {:<8} {}\t{}d old\t{} bytes\t{}\n",
                match r.status {
                    LedgerStatus::Finished => "finished",
                    LedgerStatus::Unreadable => "unreadable",
                    LedgerStatus::Active => "active",
                },
                r.kind,
                r.session,
                r.age_days,
                r.bytes,
                r.path.display()
            ));
        }
        if a.purge {
            o.push_str(&format!("purged {} ledger(s)", self.purged.len()));
            if self.failed > 0 {
                o.push_str(&format!(", {} failed to delete", self.failed));
            }
            o.push('\n');
        } else {
            o.push_str(
                "dry run: nothing deleted. `dev-team ledger-sweep --purge --older-than-days N` deletes finished ledgers (irreversible).\n",
            );
        }
        o
    }
}

// ---------------------------------------------------------------- tmp reclaim

#[derive(Debug, PartialEq)]
pub enum Reclaimed {
    Removed(usize),
    WouldRemove(usize),
    Busy,
}

/// Directories under which `tmp reclaim` may delete.
pub fn tmp_roots() -> Vec<PathBuf> {
    let mut v = vec![
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        crate::paths::home().join("tmp"),
    ];
    if let Ok(c) = std::fs::canonicalize(std::env::temp_dir()) {
        v.push(c);
    }
    if let Ok(c) = std::fs::canonicalize("/tmp") {
        v.push(c);
    }
    v
}

fn owned_by_me(md: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // The owner of a file we just created is us.
    static ME: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    let me = *ME.get_or_init(|| {
        let p = std::env::temp_dir().join(format!(".dt-uid-{}", std::process::id()));
        let uid = std::fs::write(&p, b"")
            .ok()
            .and_then(|_| std::fs::metadata(&p).ok())
            .map(|m| m.uid());
        let _ = std::fs::remove_file(&p);
        uid
    });
    me == Some(md.uid())
}

fn walk(p: &Path, idle: Duration, files: &mut usize) -> Result<bool> {
    let md = std::fs::symlink_metadata(p)?;
    if md.file_type().is_symlink() {
        // Links are removed, never followed.
        *files += 1;
        return Ok(true);
    }
    if !owned_by_me(&md) {
        bail!("{} is not owned by you", p.display());
    }
    let recent = md
        .modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .map(|d| d < idle)
        .unwrap_or(false);
    if md.is_dir() {
        let mut ok = !recent;
        for e in std::fs::read_dir(p)? {
            ok &= walk(&e?.path(), idle, files)?;
        }
        Ok(ok)
    } else {
        *files += 1;
        Ok(!recent)
    }
}

pub fn reclaim(path: &Path, roots: &[PathBuf], idle: Duration, dry: bool) -> Result<Reclaimed> {
    if !path.is_absolute() {
        bail!("path must be absolute");
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("path must not contain `..`");
    }
    let md = std::fs::symlink_metadata(path).context("no such path")?;
    if md.file_type().is_symlink() {
        bail!("refusing to follow a symlink");
    }
    let parent = path.parent().ok_or_else(|| anyhow!("no parent"))?;
    let parent = std::fs::canonicalize(parent)?;
    let inside = roots.iter().any(|r| {
        std::fs::canonicalize(r)
            .map(|r| parent == r || parent.starts_with(&r))
            .unwrap_or(false)
    });
    if !inside {
        bail!("not under a temp directory");
    }
    let canon_roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .collect();
    let target = parent.join(path.file_name().ok_or_else(|| anyhow!("no file name"))?);
    if canon_roots.contains(&target) {
        bail!("refusing to remove a temp root");
    }
    let mut n = 0;
    if !walk(path, idle, &mut n)? {
        return Ok(Reclaimed::Busy);
    }
    if dry {
        return Ok(Reclaimed::WouldRemove(n));
    }
    if md.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(Reclaimed::Removed(n))
}

// ---------------------------------------------------------------- sandbox

fn sandbox_cmd(cmd: SandboxCmd, cwd: &Path) -> Result<i32> {
    use crate::sandbox::{detect, Backend, PlanInput, Tier};
    match cmd {
        SandboxCmd::Check => {
            let tier = crate::governance::user_sandbox_tier();
            match detect() {
                Some(b) => {
                    let (name, path) = match &b {
                        Backend::SandboxExec(p) => ("sandbox-exec (seatbelt)", p),
                        Backend::Bwrap(p) => ("bubblewrap", p),
                    };
                    println!("backend: {name} at {}", path.display());
                    println!("configured tier: {}", tier.as_str());
                    if let Backend::SandboxExec(p) = &b {
                        let ok = std::process::Command::new(p)
                            .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false);
                        println!("smoke test: {}", if ok { "ok" } else { "FAILED" });
                        return Ok(if ok { 0 } else { 1 });
                    }
                    Ok(0)
                }
                None => {
                    println!(
                        "no sandbox backend on this host (configured tier: {})",
                        tier.as_str()
                    );
                    println!("see `dev-team sandbox install`");
                    Ok(1)
                }
            }
        }
        SandboxCmd::Profile { tier } => {
            let tier: Tier = tier.parse()?;
            let input = PlanInput {
                tier,
                cwd: cwd.to_path_buf(),
                home: dirs::home_dir(),
                dev_team_home: crate::paths::home(),
                hide: vec![],
                write: vec![],
                network: true,
            };
            if cfg!(target_os = "macos") {
                print!("{}", crate::sandbox::seatbelt_profile(&input));
            } else {
                println!(
                    "{}",
                    crate::sandbox::bwrap_args(&input, &|p| p.exists(), &|p| p.is_dir()).join(" ")
                );
            }
            Ok(0)
        }
        SandboxCmd::Install => {
            if cfg!(target_os = "macos") {
                println!(
                    "sandbox-exec ships with macOS (/usr/bin/sandbox-exec); nothing to install."
                );
            } else {
                println!("install bubblewrap: `apt install bubblewrap`, `dnf install bubblewrap` or `apk add bubblewrap`.");
            }
            println!("then enable it: dev-team config set sandbox standard   (or strict)");
            Ok(0)
        }
    }
}

// ---------------------------------------------------------------- resource subscriptions

pub fn subs_file() -> PathBuf {
    crate::paths::home().join("resource-subs.json")
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct Sub {
    pub id: String,
    pub server: String,
    pub uri: String,
    #[serde(default)]
    pub session: String,
}

pub fn load_subs(f: &Path) -> Vec<Sub> {
    std::fs::read_to_string(f)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Record a subscription (idempotent per server+uri+session).
pub fn add_sub(f: &Path, server: &str, uri: &str, session: &str) -> Result<Sub> {
    let _l = crate::store::FileLock::acquire(&f.with_extension("lock"))?;
    let mut all = load_subs(f);
    if let Some(s) = all
        .iter()
        .find(|s| s.server == server && s.uri == uri && s.session == session)
    {
        return Ok(s.clone());
    }
    let s = Sub {
        id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
        server: server.into(),
        uri: uri.into(),
        session: session.into(),
    };
    all.push(s.clone());
    crate::store::atomic_write(f, serde_json::to_string_pretty(&all)?.as_bytes())?;
    Ok(s)
}

pub fn subs_cmd(cmd: SubsCmd, f: &Path) -> Result<String> {
    match cmd {
        SubsCmd::List => {
            let all = load_subs(f);
            if all.is_empty() {
                return Ok("no resource subscriptions".into());
            }
            Ok(all
                .iter()
                .map(|s| format!("{}\t{}\t{}\t{}", s.id, s.server, s.uri, s.session))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        SubsCmd::Remove { id, server } => {
            if id.is_none() && server.is_none() {
                bail!("give a subscription id or --server <name>");
            }
            let _l = crate::store::FileLock::acquire(&f.with_extension("lock"))?;
            let mut all = load_subs(f);
            let before = all.len();
            all.retain(|s| {
                !(id.as_deref().is_some_and(|i| s.id.starts_with(i))
                    || server.as_deref().is_some_and(|v| s.server == v))
            });
            let n = before - all.len();
            if n == 0 {
                bail!("no matching subscription");
            }
            crate::store::atomic_write(f, serde_json::to_string_pretty(&all)?.as_bytes())?;
            Ok(format!("removed {n} subscription(s)"))
        }
    }
}

// ---------------------------------------------------------------- manifest / open

pub fn slack_manifest(alias: &str, base_url: &str) -> Value {
    let base = base_url.trim_end_matches('/');
    let name: String = alias.chars().take(35).collect();
    json!({
        "display_information": {"name": name, "description": "Local-first persistent agent workspace"},
        "features": {
            "app_home": {"home_tab_enabled": false, "messages_tab_enabled": true, "messages_tab_read_only_enabled": false},
            "bot_user": {"display_name": name, "always_online": true}
        },
        "oauth_config": {"scopes": {"bot": [
            "app_mentions:read", "chat:write", "channels:history", "groups:history",
            "im:history", "im:read", "im:write", "users:read"
        ]}},
        "settings": {
            "event_subscriptions": {
                "request_url": format!("{base}/slack/events"),
                "bot_events": ["app_mention", "message.im", "message.channels", "message.groups"]
            },
            "interactivity": {"is_enabled": true, "request_url": format!("{base}/slack/interactive")},
            "org_deploy_enabled": false,
            "socket_mode_enabled": false,
            "token_rotation_enabled": false
        }
    })
}

/// Dashboard link when a gateway is recorded, else a `dev-team://` deep link.
pub fn session_link(id: &str) -> String {
    match crate::gwctl::gateway_addr(&crate::paths::home(), None) {
        Some(a) => format!("http://{a}/#/sessions/{id}"),
        None => format!("dev-team://session/{id}"),
    }
}

// ---------------------------------------------------------------- agent

/// JSON Schema of an agent spec, from the typed fields plus the known extra keys.
pub fn agent_schema() -> Value {
    let mut props = serde_json::Map::new();
    let mut put = |k: &str, t: Value| {
        props.insert(k.into(), t);
    };
    let s = || json!({"type": "string"});
    let arr = || json!({"type": "array", "items": {"type": "string"}});
    for k in [
        "name",
        "description",
        "prompt",
        "promptFile",
        "backend",
        "model",
        "approvalMode",
        "memoryMode",
        "welcomeMessage",
    ] {
        put(k, s());
    }
    put("maxIterations", json!({"type": "integer", "minimum": 1}));
    for k in [
        "skills",
        "tools",
        "allowedTools",
        "disabledTools",
        "resources",
    ] {
        put(k, arr());
    }
    for k in ["toolsSettings", "mcpServers", "hooks"] {
        put(k, json!({"type": "object"}));
    }
    for k in crate::agent_spec::known_extra_keys() {
        props.entry(k.to_string()).or_insert(json!({}));
    }
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "dev-team agent spec",
        "type": "object",
        "properties": props,
        "additionalProperties": true
    })
}

fn agent_cmd(cmd: AgentCmd, cwd: &Path) -> Result<i32> {
    match cmd {
        AgentCmd::Validate {
            target,
            print_schema,
            allow_unknown_fields,
        } => validate_agents(cwd, target.as_deref(), print_schema, allow_unknown_fields),
        AgentCmd::Pin { name } => {
            let dirs = crate::agents::agent_dirs(cwd);
            if name != crate::agents::DEFAULT_AGENT_NAME
                && crate::agent_spec::find_file(&dirs, &name).is_err()
            {
                bail!("no agent named `{name}` (see `dev-team agents list`)");
            }
            crate::config_layers::set_key(
                &crate::paths::config_file(),
                "agent.default_agent",
                &name,
            )?;
            println!("pinned `{name}` as the default agent");
            Ok(0)
        }
        AgentCmd::Unpin => {
            let had = crate::config_layers::unset_key(
                &crate::paths::config_file(),
                "agent.default_agent",
            )?;
            println!(
                "{}",
                if had {
                    "unpinned"
                } else {
                    "no agent was pinned"
                }
            );
            Ok(0)
        }
    }
}

/// Shared by `agents validate` and `agent validate`.
pub fn validate_agents(
    cwd: &Path,
    target: Option<&str>,
    print_schema: bool,
    allow_unknown: bool,
) -> Result<i32> {
    if print_schema {
        println!("{}", serde_json::to_string_pretty(&agent_schema())?);
        return Ok(0);
    }
    let mut found = crate::agent_spec::validate(&crate::agents::agent_dirs(cwd), target)?;
    if allow_unknown {
        found.retain(|f| !f.message.starts_with("unknown field"));
    }
    println!("{}", crate::agent_spec::render_findings(&found));
    Ok(if found.iter().any(|f| f.error) { 1 } else { 0 })
}

// ---------------------------------------------------------------- recent terminal chats

pub const CHAT_RUNS_CAP: usize = 50;
/// Largest message `chat -m -` reads from a pipe.
pub const MESSAGE_STDIN_CAP: usize = 1 << 20;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ChatRun {
    pub id: String,
    pub updated: String,
    pub cwd: String,
    pub agent: String,
    pub first_prompt: String,
    /// `pid:start` token of the process that last wrote the entry (liveness check).
    #[serde(default)]
    pub owner: String,
}

pub fn chat_runs_file() -> PathBuf {
    crate::paths::home().join("cli_chat_runs.json")
}

pub fn load_chat_runs(f: &Path) -> Vec<ChatRun> {
    std::fs::read_to_string(f)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Upsert one chat (newest first, capped at 50), file-locked and atomic.
pub fn record_chat_run(f: &Path, id: &str, cwd: &Path, agent: &str, prompt: &str) -> Result<()> {
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d)?;
    }
    let _l = crate::store::FileLock::acquire(&f.with_extension("lock"))?;
    let mut all = load_chat_runs(f);
    let first = all
        .iter()
        .find(|r| r.id == id)
        .map(|r| r.first_prompt.clone())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| {
            prompt
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .chars()
                .take(120)
                .collect()
        });
    all.retain(|r| r.id != id);
    all.insert(
        0,
        ChatRun {
            id: id.into(),
            updated: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            cwd: cwd.display().to_string(),
            agent: agent.into(),
            first_prompt: first,
            owner: format!("{}:{}", std::process::id(), chrono::Utc::now().timestamp()),
        },
    );
    all.truncate(CHAT_RUNS_CAP);
    crate::store::atomic_write(f, serde_json::to_string_pretty(&all)?.as_bytes())
}

pub fn render_chat_runs(runs: &[ChatRun]) -> String {
    if runs.is_empty() {
        return "no recent chats".into();
    }
    runs.iter()
        .map(|r| {
            format!(
                "{}\t{}\t{}\t--agent {}\t{}",
                r.id, r.updated, r.cwd, r.agent, r.first_prompt
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The message of `chat -m`: literal text, or `-` for piped stdin (capped at 1 MiB).
pub fn read_message(m: &str, stdin: &mut dyn std::io::Read) -> Result<String> {
    if m.trim() != "-" {
        return Ok(m.to_string());
    }
    use std::io::Read as _;
    let mut buf = Vec::new();
    std::io::Read::take(&mut *stdin, MESSAGE_STDIN_CAP as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > MESSAGE_STDIN_CAP {
        bail!("message on stdin is over 1 MiB");
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Approver that refuses and remembers that a person was needed (`run` exit code 3).
#[derive(Default)]
pub struct AskFlag {
    pub asked: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl crate::tools::Approver for AskFlag {
    async fn approve(&self, tool: &str, _input: &Value, _reason: &str) -> bool {
        if let Ok(mut a) = self.asked.lock() {
            a.push(tool.to_string());
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(purge: bool, days: u64, unreadable: bool) -> LedgerSweepArgs {
        LedgerSweepArgs {
            purge,
            older_than_days: days,
            purge_unreadable: unreadable,
        }
    }

    #[test]
    fn ledger_sweep_classifies_and_purges_only_when_asked() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        // orphan work ledger (session gone), live session ledger, unreadable ledger
        std::fs::write(
            r.join("gone.work.jsonl"),
            "{\"at\":\"t\",\"actor\":\"c\",\"action\":\"x\"}\n",
        )
        .unwrap();
        std::fs::write(r.join("live.ledger.jsonl"), "{\"a\":1}\n").unwrap();
        std::fs::write(r.join("bad.ledger.jsonl"), "not json\n").unwrap();
        std::fs::write(r.join("other.txt"), "x").unwrap();
        let state = |id: &str| match id {
            "live" | "bad" => Some(false),
            _ => None,
        };
        let now = SystemTime::now();
        let rep = ledger_sweep(r, &state, &args(false, 0, false), now);
        assert_eq!(rep.rows.len(), 3);
        let st = |s: &str| rep.rows.iter().find(|x| x.session == s).unwrap().status;
        assert_eq!(st("gone"), LedgerStatus::Finished);
        assert_eq!(st("live"), LedgerStatus::Active);
        assert_eq!(st("bad"), LedgerStatus::Unreadable);
        assert!(
            r.join("gone.work.jsonl").exists(),
            "dry run deletes nothing"
        );
        assert!(rep.render(&args(false, 0, false)).contains("dry run"));
        // purge respects age: nothing is 30 days old yet
        let rep = ledger_sweep(r, &state, &args(true, 30, false), now);
        assert!(rep.purged.is_empty());
        // age check against a future "now"
        let later = now + Duration::from_secs(40 * 86_400);
        let rep = ledger_sweep(r, &state, &args(true, 30, false), later);
        assert_eq!(rep.purged.len(), 1);
        assert!(!r.join("gone.work.jsonl").exists());
        assert!(
            r.join("bad.ledger.jsonl").exists(),
            "unreadable kept without the flag"
        );
        let rep = ledger_sweep(r, &state, &args(true, 30, true), later);
        assert_eq!(rep.purged.len(), 1);
        assert!(r.join("live.ledger.jsonl").exists());
        assert_eq!(rep.failed, 0);
    }

    #[test]
    fn tmp_reclaim_checks_before_deleting() {
        let root = tempfile::tempdir().unwrap();
        let roots = vec![root.path().to_path_buf()];
        let tree = root.path().join("job");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::write(tree.join("sub/f"), "x").unwrap();
        // recently modified: busy
        assert_eq!(
            reclaim(&tree, &roots, Duration::from_secs(300), false).unwrap(),
            Reclaimed::Busy
        );
        assert!(tree.exists());
        // dry run with zero idle window
        assert_eq!(
            reclaim(&tree, &roots, Duration::ZERO, true).unwrap(),
            Reclaimed::WouldRemove(1)
        );
        assert!(tree.exists());
        assert_eq!(
            reclaim(&tree, &roots, Duration::ZERO, false).unwrap(),
            Reclaimed::Removed(1)
        );
        assert!(!tree.exists());
        // refusals
        assert!(
            reclaim(root.path(), &roots, Duration::ZERO, false).is_err(),
            "the root itself"
        );
        assert!(reclaim(Path::new("relative"), &roots, Duration::ZERO, false).is_err());
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("f"), "x").unwrap();
        assert!(
            reclaim(&other.path().join("f"), &roots, Duration::ZERO, false).is_err(),
            "outside temp roots"
        );
        let link = root.path().join("lnk");
        std::os::unix::fs::symlink(other.path(), &link).unwrap();
        assert!(
            reclaim(&link, &roots, Duration::ZERO, false).is_err(),
            "symlink"
        );
        assert!(other.path().join("f").exists());
    }

    #[test]
    fn resource_subs_add_list_remove() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("subs.json");
        assert!(subs_cmd(SubsCmd::List, &f).unwrap().contains("no resource"));
        let a = add_sub(&f, "fs", "file:///a", "s1").unwrap();
        assert_eq!(add_sub(&f, "fs", "file:///a", "s1").unwrap(), a);
        add_sub(&f, "git", "git://x", "s1").unwrap();
        assert!(subs_cmd(SubsCmd::List, &f).unwrap().contains("file:///a"));
        assert!(subs_cmd(
            SubsCmd::Remove {
                id: None,
                server: None
            },
            &f
        )
        .is_err());
        let out = subs_cmd(
            SubsCmd::Remove {
                id: None,
                server: Some("git".into()),
            },
            &f,
        )
        .unwrap();
        assert!(out.contains('1'));
        subs_cmd(
            SubsCmd::Remove {
                id: Some(a.id),
                server: None,
            },
            &f,
        )
        .unwrap();
        assert!(load_subs(&f).is_empty());
    }

    #[test]
    fn manifest_honours_alias_and_urls() {
        let m = slack_manifest("Crewbot", "https://x.example/");
        assert_eq!(m["display_information"]["name"], "Crewbot");
        assert_eq!(
            m["settings"]["event_subscriptions"]["request_url"],
            "https://x.example/slack/events"
        );
        assert_eq!(
            m["settings"]["interactivity"]["request_url"],
            "https://x.example/slack/interactive"
        );
        assert!(m["oauth_config"]["scopes"]["bot"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "chat:write"));
    }

    #[test]
    fn agent_schema_lists_known_fields() {
        let s = agent_schema();
        assert!(s["properties"]["tools"].is_object());
        assert!(s["properties"]["welcomeMessage"].is_object());
        assert!(s["properties"].get("reasoning_effort").is_some());
    }

    #[test]
    fn chat_runs_upsert_cap_and_message_stdin() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("cli_chat_runs.json");
        record_chat_run(&f, "s1", Path::new("/w"), "dev-team", "\nfirst line\nmore").unwrap();
        record_chat_run(&f, "s1", Path::new("/w"), "dev-team", "second").unwrap();
        let r = load_chat_runs(&f);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].first_prompt, "first line", "first prompt line is kept");
        for i in 0..60 {
            record_chat_run(&f, &format!("x{i}"), Path::new("/w"), "a", "p").unwrap();
        }
        let r = load_chat_runs(&f);
        assert_eq!(r.len(), CHAT_RUNS_CAP);
        assert_eq!(r[0].id, "x59");
        assert!(render_chat_runs(&r).contains("--agent a"));
        assert_eq!(read_message("hi", &mut std::io::empty()).unwrap(), "hi");
        assert_eq!(read_message("-", &mut "piped".as_bytes()).unwrap(), "piped");
        let big = vec![b'x'; MESSAGE_STDIN_CAP + 5];
        assert!(read_message("-", &mut big.as_slice()).is_err());
    }
}
