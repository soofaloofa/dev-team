//! Two-level governance: POLICY (the ceiling) intersected with PROFILE (a per-surface / per-agent
//! scope). The rule is "the tightest boundary wins".
//!
//! * Level 1, **policy**: operator-authored TOML loaded once at boot from locations the agent does
//!   not own. Tiers (each present one participates; precedence only decides audit labels because
//!   every tier can only tighten):
//!     1. system file `/etc/dev-team/policy.toml` (must be root-owned and not group/world-writable,
//!        in a directory with the same property),
//!     2. `$DEV_TEAM_POLICY` (the local operator channel),
//!     3. `<home>/policy.toml`.
//!
//!   A present-but-unreadable/invalid/untrusted tier does **not** degrade to ungoverned: the whole
//!   process boots in lockdown (every tool call denied, reason names the file).
//!
//! * Level 2, **profile**: `<home>/profiles/<name>.toml`, bound by policy `[bindings]` to a surface
//!   (`cli`, `cron`, `subagent`, ...) or an agent (`task:<agent>`). A profile can only narrow.
//!
//! Composition is by construction monotone: the effective permission is the conjunction of every
//! layer, so no layer, however it is written, can re-allow what another denies (deny is a union,
//! an allow-list is an intersection, ordinal controls take the stricter value, booleans are ANDed).
//! The agent cannot edit any of the files: they are added to the gate's protected paths.
//!
//! Policy file shape (every key optional; unknown keys are an error so typos fail closed):
//! ```toml
//! version = 1
//! [approval]  min = "ask"                 # loosest permitted mode: auto < ask < readonly
//! [sandbox]   min = "standard"            # off < standard < strict
//!             require_isolation = true    # refuse bash when no OS sandbox backend exists
//!             network = false             # cut network inside the sandbox
//!             env_scrub_prefixes = ["MYCO_"]; hide = ["~/secrets"]; write = ["/data/out"]
//! [commands]  deny = ["git push --force*", "argv:git push --force*", "re:^curl .*evil"]
//!             allow = ["git status*"]     # optional: when set, ONLY these commands may run
//! [paths]     deny = ["~/.config/**"]; allow = ["/work/**"]; read_only = ["/work/vendor/**"]
//! [tools]     deny = ["web_*"]            # tool names (case-insensitive globs)
//! [mcp]       deny = ["shell-server"]     # `server` covers every tool, `server/tool` one tool
//! [spawn]     enabled = false             # or  agents.allow = ["reviewer"]
//! redact_patterns = ["ACME-[0-9]{8}"]     # ADD-only extra redaction regexes (policy only)
//! [bindings]  cron = "unattended"; "task:reviewer" = "readonly-reviewer"
//! ```
use crate::sandbox::Tier;
use crate::tools::gate::Mode;
use anyhow::{anyhow, Context, Result};
use globset::{Glob, GlobMatcher};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

// ------------------------------------------------------------------ spec (TOML shape)

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuleSpec {
    pub allow: Option<Vec<String>>,
    pub deny: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PathSpec {
    pub allow: Option<Vec<String>>,
    pub deny: Vec<String>,
    /// Readable but never writable.
    pub read_only: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApprovalSpec {
    pub min: Option<Mode>,
    /// Permitted modes (`ask`, `readonly`, `auto`); a request outside the set moves to the
    /// nearest permitted stricter mode. Intersected across layers.
    pub allowed: Option<Vec<Mode>>,
    /// Ceiling, in seconds, on an auto-approve ("yolo") grant. The smallest across layers wins.
    pub auto_grant_max_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FsSpec {
    pub read: RuleSpec,
    pub write: RuleSpec,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetSpec {
    /// Host globs (`*.example.com`). When set, only these hosts may be reached (intersected
    /// across layers); `deny_hosts` always wins.
    pub allow_hosts: Option<Vec<String>>,
    pub deny_hosts: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CronSpec {
    /// `false` forbids creating or running scheduled work at all.
    pub enabled: Option<bool>,
    /// Allow/deny globs over the shell command of a command-style job or queued task.
    pub commands: RuleSpec,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeatureSpec {
    /// `false` disables the feature's tools entirely.
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxSpec {
    pub min: Option<Tier>,
    pub require_isolation: bool,
    /// `false` denies network inside the sandbox; absent leaves it to other layers.
    pub network: Option<bool>,
    pub env_scrub_prefixes: Vec<String>,
    pub hide: Vec<String>,
    pub write: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpawnSpec {
    pub enabled: Option<bool>,
    pub agents: RuleSpec,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Spec {
    pub version: Option<u32>,
    pub approval: ApprovalSpec,
    pub sandbox: SandboxSpec,
    pub commands: RuleSpec,
    pub paths: PathSpec,
    pub tools: RuleSpec,
    pub mcp: RuleSpec,
    pub spawn: SpawnSpec,
    pub filesystem: FsSpec,
    pub network: NetSpec,
    pub cron: CronSpec,
    pub browser: FeatureSpec,
    pub computer_use: FeatureSpec,
    pub redact_patterns: Vec<String>,
    pub bindings: BTreeMap<String, String>,
}

impl Spec {
    pub fn parse(text: &str) -> Result<Spec> {
        toml::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| anyhow!("{e}"))
    }
}

// ------------------------------------------------------------------ matchers

/// A command rule: shell glob over the command (or any simple command of it), `re:<regex>`, or
/// `argv:<program> <arg-glob>...` matched on the real argv.
pub enum CmdPat {
    Re(Regex),
    Glob(GlobMatcher),
    Argv(crate::argv::ArgvPattern),
}

impl CmdPat {
    pub fn new(p: &str) -> Result<Self> {
        if let Some(re) = p.strip_prefix("re:") {
            Ok(CmdPat::Re(Regex::new(re)?))
        } else if let Some(a) = p.strip_prefix("argv:") {
            Ok(CmdPat::Argv(crate::argv::ArgvPattern::new(a.trim())?))
        } else {
            Ok(CmdPat::Glob(Glob::new(p)?.compile_matcher()))
        }
    }
    pub fn is_match(&self, s: &str) -> bool {
        match self {
            CmdPat::Re(r) => r.is_match(s),
            CmdPat::Glob(g) => g.is_match(s),
            CmdPat::Argv(a) => a.is_match(s),
        }
    }
}

struct Named<T> {
    text: String,
    pat: T,
}

struct PathPat {
    glob: GlobMatcher,
    basename_only: bool,
}

impl PathPat {
    fn new(p: &str, home: Option<&Path>) -> Result<Self> {
        let expanded = match (p.strip_prefix("~/"), home) {
            (Some(rest), Some(h)) => format!("{}/{}", h.display(), rest),
            _ => p.to_string(),
        };
        Ok(PathPat {
            basename_only: !expanded.contains('/'),
            glob: Glob::new(&expanded)?.compile_matcher(),
        })
    }
    fn is_match(&self, p: &Path, cwd: &Path) -> bool {
        if self.basename_only {
            return p
                .file_name()
                .map(|n| self.glob.is_match(Path::new(n)))
                .unwrap_or(false);
        }
        self.glob.is_match(p)
            || p.strip_prefix(cwd)
                .map(|r| self.glob.is_match(r))
                .unwrap_or(false)
    }
}

/// Case-insensitive identifier glob; `server` also covers `server/<tool>`.
struct NamePat(GlobMatcher);

impl NamePat {
    fn new(p: &str) -> Result<Self> {
        Ok(NamePat(
            Glob::new(&p.to_ascii_lowercase())?.compile_matcher(),
        ))
    }
    fn is_match(&self, item: &str) -> bool {
        let item = item.to_ascii_lowercase();
        self.0.is_match(&item)
            || item
                .split_once('/')
                .map(|(server, _)| self.0.is_match(server))
                .unwrap_or(false)
    }
}

struct Rules<T> {
    allow: Option<Vec<Named<T>>>,
    deny: Vec<Named<T>>,
}

fn compile<T>(list: &[String], f: impl Fn(&str) -> Result<T>, what: &str) -> Result<Vec<Named<T>>> {
    list.iter()
        .map(|t| {
            Ok(Named {
                text: t.clone(),
                pat: f(t).with_context(|| format!("bad {what} pattern `{t}`"))?,
            })
        })
        .collect()
}

fn compile_rules<T>(
    s: &RuleSpec,
    f: impl Fn(&str) -> Result<T> + Copy,
    what: &str,
) -> Result<Rules<T>> {
    Ok(Rules {
        allow: s.allow.as_ref().map(|a| compile(a, f, what)).transpose()?,
        deny: compile(&s.deny, f, what)?,
    })
}

// ------------------------------------------------------------------ layers

/// One compiled level (a policy tier or a profile).
pub struct Layer {
    pub name: String,
    pub spec: Spec,
    mode_min: Option<Mode>,
    tier_min: Option<Tier>,
    commands: Rules<CmdPat>,
    paths: Rules<PathPat>,
    read_only: Vec<Named<PathPat>>,
    tools: Rules<NamePat>,
    mcp: Rules<NamePat>,
    spawn_enabled: bool,
    agents: Rules<NamePat>,
    hide: Vec<String>,
    write: Vec<String>,
    fs_read: Rules<PathPat>,
    fs_write: Rules<PathPat>,
    allow_hosts: Option<Vec<GlobMatcher>>,
    deny_hosts: Vec<Named<GlobMatcher>>,
    cron_commands: Rules<CmdPat>,
}

fn host_glob(p: &str) -> Result<GlobMatcher> {
    Ok(Glob::new(&p.to_ascii_lowercase())?.compile_matcher())
}

impl Layer {
    pub fn compile(name: &str, spec: Spec, home: Option<&Path>) -> Result<Layer> {
        let path = |s: &str| PathPat::new(s, home);
        Ok(Layer {
            name: name.to_string(),
            mode_min: spec.approval.min,
            tier_min: spec.sandbox.min,
            commands: compile_rules(&spec.commands, CmdPat::new, "command")?,
            paths: Rules {
                allow: spec
                    .paths
                    .allow
                    .as_ref()
                    .map(|a| compile(a, path, "path"))
                    .transpose()?,
                deny: compile(&spec.paths.deny, path, "path")?,
            },
            read_only: compile(&spec.paths.read_only, path, "path")?,
            tools: compile_rules(&spec.tools, NamePat::new, "tool")?,
            mcp: compile_rules(&spec.mcp, NamePat::new, "mcp")?,
            spawn_enabled: spec.spawn.enabled.unwrap_or(true),
            agents: compile_rules(&spec.spawn.agents, NamePat::new, "agent")?,
            hide: spec.sandbox.hide.clone(),
            write: spec.sandbox.write.clone(),
            fs_read: compile_rules(&spec.filesystem.read, path, "filesystem.read")?,
            fs_write: compile_rules(&spec.filesystem.write, path, "filesystem.write")?,
            allow_hosts: spec
                .network
                .allow_hosts
                .as_ref()
                .map(|a| {
                    a.iter()
                        .map(|h| host_glob(h).with_context(|| format!("bad host pattern `{h}`")))
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?,
            deny_hosts: compile(&spec.network.deny_hosts, host_glob, "host")?,
            cron_commands: compile_rules(&spec.cron.commands, CmdPat::new, "cron command")?,
            spec,
        })
    }
}

fn rank(m: Mode) -> u8 {
    match m {
        Mode::Auto => 0,
        Mode::Ask => 1,
        Mode::Readonly => 2,
    }
}

/// Nearest permitted mode that is at least as strict as `m` (else the strictest permitted).
fn clamp_to_allowed(m: Mode, allowed: &[Mode]) -> Mode {
    if allowed.contains(&m) {
        return m;
    }
    allowed
        .iter()
        .copied()
        .filter(|a| rank(*a) >= rank(m))
        .min_by_key(|a| rank(*a))
        .or_else(|| allowed.iter().copied().max_by_key(|a| rank(*a)))
        .unwrap_or(Mode::Readonly)
}

/// The stricter of two approval modes (`auto < ask < readonly`).
pub fn stricter(a: Mode, b: Mode) -> Mode {
    if rank(b) > rank(a) {
        b
    } else {
        a
    }
}

// ------------------------------------------------------------------ effective

/// policy ∩ profile for one surface/agent: what a `Gate` consults.
pub struct Effective {
    pub surface: String,
    layers: Vec<Arc<Layer>>,
    lockdown: Option<String>,
    protected: Vec<PathBuf>,
}

impl Effective {
    /// No governance configured.
    pub fn open() -> Self {
        Effective {
            surface: "cli".into(),
            layers: vec![],
            lockdown: None,
            protected: vec![],
        }
    }
    /// Fail-closed: every tool call is denied with `reason`.
    pub fn lockdown(reason: impl Into<String>) -> Self {
        Effective {
            lockdown: Some(reason.into()),
            ..Self::open()
        }
    }
    pub fn from_layers(surface: &str, layers: Vec<Arc<Layer>>, protected: Vec<PathBuf>) -> Self {
        Effective {
            surface: surface.into(),
            layers,
            lockdown: None,
            protected,
        }
    }
    pub fn is_governed(&self) -> bool {
        self.lockdown.is_some() || !self.layers.is_empty()
    }
    pub fn lockdown_reason(&self) -> Option<&str> {
        self.lockdown.as_deref()
    }
    pub fn layer_names(&self) -> Vec<&str> {
        self.layers.iter().map(|l| l.name.as_str()).collect()
    }
    /// Files and directories (policy, profiles) the agent may neither read nor write.
    pub fn protected_paths(&self) -> &[PathBuf] {
        &self.protected
    }

    /// Add a narrower layer (a profile, or a child agent's scope). Never widens.
    pub fn narrowed(&self, layer: Arc<Layer>) -> Effective {
        let mut layers = self.layers.clone();
        layers.push(layer);
        Effective {
            surface: self.surface.clone(),
            layers,
            lockdown: self.lockdown.clone(),
            protected: self.protected.clone(),
        }
    }

    /// Strictest approval mode any layer permits, applied to a requested `mode`.
    pub fn clamp_mode(&self, mode: Mode) -> Mode {
        let mut m = mode;
        for l in &self.layers {
            if let Some(min) = l.mode_min {
                m = stricter(m, min);
            }
            if let Some(allowed) = &l.spec.approval.allowed {
                m = clamp_to_allowed(m, allowed);
            }
        }
        if self.lockdown.is_some() {
            m = Mode::Readonly;
        }
        m
    }

    /// Longest an auto-approve grant may last, in seconds (smallest across layers).
    pub fn auto_grant_max_secs(&self) -> Option<u64> {
        self.layers
            .iter()
            .filter_map(|l| l.spec.approval.auto_grant_max_secs)
            .min()
    }

    /// Is the host reachable under every layer? `Err` carries the reason (layer and rule).
    pub fn check_host(&self, host: &str) -> Result<(), String> {
        if let Some(r) = &self.lockdown {
            return Err(r.clone());
        }
        let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
        for l in &self.layers {
            if let Some(d) = l.deny_hosts.iter().find(|d| d.pat.is_match(&h)) {
                return Err(format!("{}: host `{h}` denied by `{}`", l.name, d.text));
            }
            if let Some(a) = &l.allow_hosts {
                if !a.iter().any(|a| a.is_match(&h)) {
                    return Err(format!(
                        "{}: host `{h}` is not on the permitted list",
                        l.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// Host of `url` checked with [`check_host`]; non-URL input is checked as a bare host.
    pub fn check_url(&self, url: &str) -> Result<(), String> {
        let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
        let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
        let auth = auth.rsplit('@').next().unwrap_or(auth);
        let host = if let Some(r) = auth.strip_prefix('[') {
            r.split(']').next().unwrap_or(r)
        } else {
            auth.split(':').next().unwrap_or(auth)
        };
        self.check_host(host)
    }

    /// May scheduled work (cron job, queued task, heartbeat task) be created or run? `command`
    /// is the shell command of a command-style job.
    pub fn permits_cron(&self, command: Option<&str>) -> Result<(), String> {
        if let Some(r) = &self.lockdown {
            return Err(r.clone());
        }
        for l in &self.layers {
            if l.spec.cron.enabled == Some(false) {
                return Err(format!("{}: scheduled work is disabled", l.name));
            }
            let Some(c) = command else { continue };
            if let Some(d) = l.cron_commands.deny.iter().find(|d| d.pat.is_match(c)) {
                return Err(format!("{}: cron command denied by `{}`", l.name, d.text));
            }
            if let Some(a) = &l.cron_commands.allow {
                if !a.iter().any(|a| a.pat.is_match(c)) {
                    return Err(format!(
                        "{}: cron command is outside the permitted list",
                        l.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// May the named feature (`browser`, `computer_use`) be used at all?
    pub fn permits_feature(&self, feature: &str) -> Result<(), String> {
        if let Some(r) = &self.lockdown {
            return Err(r.clone());
        }
        for l in &self.layers {
            let f = match feature {
                "browser" => &l.spec.browser,
                "computer_use" => &l.spec.computer_use,
                _ => continue,
            };
            if f.enabled == Some(false) {
                return Err(format!("{}: {feature} is disabled", l.name));
            }
        }
        Ok(())
    }

    /// Sandbox tier: the user's choice raised to every layer's floor.
    pub fn sandbox_tier(&self, requested: Tier) -> Tier {
        self.layers
            .iter()
            .filter_map(|l| l.tier_min)
            .fold(requested, Tier::max)
    }
    pub fn require_isolation(&self) -> bool {
        self.layers.iter().any(|l| l.spec.sandbox.require_isolation)
    }
    /// Network inside the sandbox: allowed unless any layer says `network = false`.
    pub fn network_allowed(&self) -> bool {
        self.layers
            .iter()
            .all(|l| l.spec.sandbox.network != Some(false))
    }
    pub fn scrub_prefixes(&self) -> Vec<String> {
        self.layers
            .iter()
            .flat_map(|l| l.spec.sandbox.env_scrub_prefixes.clone())
            .collect()
    }
    pub fn sandbox_hide(&self, home: Option<&Path>) -> Vec<PathBuf> {
        self.expand(self.layers.iter().flat_map(|l| l.hide.iter()), home)
    }
    pub fn sandbox_write(&self, home: Option<&Path>) -> Vec<PathBuf> {
        self.expand(self.layers.iter().flat_map(|l| l.write.iter()), home)
    }
    fn expand<'a>(
        &self,
        it: impl Iterator<Item = &'a String>,
        home: Option<&Path>,
    ) -> Vec<PathBuf> {
        it.map(|s| match (s.strip_prefix("~/"), home) {
            (Some(r), Some(h)) => h.join(r),
            _ => PathBuf::from(s),
        })
        .collect()
    }
    /// Extra redaction regexes the policy adds (add-only; handed to the redaction module).
    pub fn redact_patterns(&self) -> Vec<String> {
        self.layers
            .iter()
            .flat_map(|l| l.spec.redact_patterns.clone())
            .collect()
    }

    /// Deny reason if `cmd` hits a deny rule or falls outside an allow-list of any layer.
    pub fn deny_command(&self, cmd: &str) -> Option<String> {
        if let Some(r) = &self.lockdown {
            return Some(r.clone());
        }
        if self.layers.is_empty() {
            return None;
        }
        let simple: Vec<String> = crate::argv::split_simple(cmd)
            .into_iter()
            .map(|w| w.join(" "))
            .collect();
        for l in &self.layers {
            for d in &l.commands.deny {
                if d.pat.is_match(cmd) || simple.iter().any(|s| d.pat.is_match(s)) {
                    return Some(format!(
                        "{}: command matches deny rule `{}`",
                        l.name, d.text
                    ));
                }
            }
            if let Some(allow) = &l.commands.allow {
                let ok = !simple.is_empty()
                    && simple
                        .iter()
                        .all(|s| allow.iter().any(|a| a.pat.is_match(s)));
                if !ok {
                    return Some(format!(
                        "{}: command is outside the permitted command list",
                        l.name
                    ));
                }
            }
        }
        None
    }

    fn under_protected(&self, p: &Path) -> bool {
        self.protected.iter().any(|d| p.starts_with(d))
    }

    /// True if `p` is protected or matches a deny rule (read and write).
    pub fn path_denied(&self, p: &Path, cwd: &Path) -> bool {
        self.under_protected(p)
            || self
                .layers
                .iter()
                .any(|l| l.paths.deny.iter().any(|d| d.pat.is_match(p, cwd)))
    }

    /// Violation of an allow-list or read-only rule for `p` (deny rules are in `path_denied`).
    pub fn path_violation(&self, p: &Path, cwd: &Path, write: bool) -> Option<String> {
        for l in &self.layers {
            if write {
                if let Some(r) = l.read_only.iter().find(|r| r.pat.is_match(p, cwd)) {
                    return Some(format!(
                        "{}: `{}` is read-only (`{}`)",
                        l.name,
                        p.display(),
                        r.text
                    ));
                }
            }
            if let Some(allow) = &l.paths.allow {
                if !allow.iter().any(|a| a.pat.is_match(p, cwd)) {
                    return Some(format!(
                        "{}: `{}` is outside the permitted paths",
                        l.name,
                        p.display()
                    ));
                }
            }
            // Direction-specific rulesets: `[filesystem.read]` always, `[filesystem.write]` for writes.
            let dirs: &[(&str, &Rules<PathPat>)] = if write {
                &[("read", &l.fs_read), ("write", &l.fs_write)]
            } else {
                &[("read", &l.fs_read)]
            };
            for (what, r) in dirs {
                if let Some(d) = r.deny.iter().find(|d| d.pat.is_match(p, cwd)) {
                    return Some(format!(
                        "{}: `{}` denied by filesystem.{what} rule `{}`",
                        l.name,
                        p.display(),
                        d.text
                    ));
                }
                if let Some(allow) = &r.allow {
                    if !allow.iter().any(|a| a.pat.is_match(p, cwd)) {
                        return Some(format!(
                            "{}: `{}` is outside filesystem.{what} permitted paths",
                            l.name,
                            p.display()
                        ));
                    }
                }
            }
        }
        None
    }

    /// Deny reason for a tool by name. `canonical` is the dev-team name for built-ins.
    pub fn deny_tool(&self, tool: &str, canonical: Option<&str>) -> Option<String> {
        if let Some(r) = &self.lockdown {
            return Some(r.clone());
        }
        let mcp = tool.strip_prefix("mcp__").and_then(|r| {
            let (server, t) = r.split_once("__")?;
            Some(format!("{server}/{t}"))
        });
        let lower = tool.to_ascii_lowercase();
        if lower.starts_with("browser") || lower.starts_with("mcp__dev-team__browser") {
            if let Err(e) = self.permits_feature("browser") {
                return Some(e);
            }
        }
        if lower.starts_with("computer") || lower.starts_with("mcp__dev-team__computer") {
            if let Err(e) = self.permits_feature("computer_use") {
                return Some(e);
            }
        }
        if matches!(
            lower.as_str(),
            "cron_add" | "cron_create" | "taskq_add" | "taskq_enqueue"
        ) {
            if let Err(e) = self.permits_cron(None) {
                return Some(e);
            }
        }
        for l in &self.layers {
            let mut names = vec![tool];
            if let Some(c) = canonical {
                names.push(c);
            }
            if let Some(d) = l
                .tools
                .deny
                .iter()
                .find(|d| names.iter().any(|n| d.pat.is_match(n)))
            {
                return Some(format!("{}: tool `{tool}` denied by `{}`", l.name, d.text));
            }
            if let Some(allow) = &l.tools.allow {
                if !names
                    .iter()
                    .any(|n| allow.iter().any(|a| a.pat.is_match(n)))
                {
                    return Some(format!(
                        "{}: tool `{tool}` is not on the permitted list",
                        l.name
                    ));
                }
            }
            if let Some(m) = &mcp {
                if let Some(d) = l.mcp.deny.iter().find(|d| d.pat.is_match(m)) {
                    return Some(format!("{}: mcp `{m}` denied by `{}`", l.name, d.text));
                }
                if let Some(allow) = &l.mcp.allow {
                    if !allow.iter().any(|a| a.pat.is_match(m)) {
                        return Some(format!(
                            "{}: mcp `{m}` is not on the permitted list",
                            l.name
                        ));
                    }
                }
            }
        }
        None
    }

    /// May an MCP server (by name, before it is spawned) be used at all?
    pub fn permits_mcp_server(&self, server: &str) -> bool {
        self.lockdown.is_none()
            && self.layers.iter().all(|l| {
                !l.mcp.deny.iter().any(|d| d.pat.is_match(server))
                    && l.mcp
                        .allow
                        .as_ref()
                        .map(|a| a.iter().any(|a| a.pat.is_match(server)))
                        .unwrap_or(true)
            })
    }

    /// May this run spawn a subagent named `agent`?
    pub fn permits_spawn(&self, agent: &str) -> Result<(), String> {
        if let Some(r) = &self.lockdown {
            return Err(r.clone());
        }
        for l in &self.layers {
            if !l.spawn_enabled {
                return Err(format!("{}: spawning subagents is disabled", l.name));
            }
            if let Some(d) = l.agents.deny.iter().find(|d| d.pat.is_match(agent)) {
                return Err(format!(
                    "{}: agent `{agent}` denied by `{}`",
                    l.name, d.text
                ));
            }
            if let Some(a) = &l.agents.allow {
                if !a.iter().any(|a| a.pat.is_match(agent)) {
                    return Err(format!(
                        "{}: agent `{agent}` is not on the permitted list",
                        l.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// Human/JSON summary for `governance show`.
    pub fn summary(&self) -> serde_json::Value {
        let cnt = |f: &dyn Fn(&Layer) -> usize| self.layers.iter().map(|l| f(l)).sum::<usize>();
        serde_json::json!({
            "surface": self.surface,
            "governed": self.is_governed(),
            "lockdown": self.lockdown,
            "layers": self.layer_names(),
            "approval_min": self.layers.iter().filter_map(|l| l.mode_min).fold(None::<Mode>, |a, m| Some(a.map(|a| stricter(a, m)).unwrap_or(m))).map(|m| m.as_str()),
            "sandbox_min": self.sandbox_tier(Tier::Off).as_str(),
            "require_isolation": self.require_isolation(),
            "network_allowed": self.network_allowed(),
            "deny_commands": cnt(&|l| l.commands.deny.len()),
            "command_allowlists": self.layers.iter().filter(|l| l.commands.allow.is_some()).count(),
            "deny_paths": cnt(&|l| l.paths.deny.len()),
            "read_only_paths": cnt(&|l| l.read_only.len()),
            "protected_paths": self.protected.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        })
    }
}

// ------------------------------------------------------------------ loading

/// Where policy and profiles come from. Tests build this by hand; production uses `from_env`.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    /// Root-owned system policy.
    pub system: Option<PathBuf>,
    pub env: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub profiles_dir: Option<PathBuf>,
    /// Enforce root ownership / non-writability of the system tier (always true in production).
    pub enforce_trust: bool,
    pub user_home: Option<PathBuf>,
}

pub fn system_policy_path() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into()))
            .join("dev-team")
            .join("policy.toml")
    } else {
        PathBuf::from("/etc/dev-team/policy.toml")
    }
}

impl Sources {
    pub fn from_env() -> Sources {
        Sources {
            system: Some(system_policy_path()),
            env: std::env::var_os("DEV_TEAM_POLICY")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            home: Some(crate::paths::home().join("policy.toml")),
            profiles_dir: Some(crate::paths::home().join("profiles")),
            enforce_trust: true,
            user_home: dirs::home_dir(),
        }
    }
}

/// Refuse a policy file the agent's account could have written.
#[cfg(unix)]
pub fn check_trust(path: &Path, require_root: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    anyhow::ensure!(md.is_file(), "{} is not a regular file", path.display());
    anyhow::ensure!(
        md.mode() & 0o022 == 0,
        "{} is writable by group/other",
        path.display()
    );
    if require_root {
        anyhow::ensure!(md.uid() == 0, "{} is not root-owned", path.display());
        if let Some(dir) = path.parent() {
            let dm = std::fs::metadata(dir)?;
            anyhow::ensure!(
                dm.mode() & 0o022 == 0 && dm.uid() == 0,
                "{} is not a root-owned, non-writable directory",
                dir.display()
            );
        }
    }
    Ok(())
}
#[cfg(not(unix))]
pub fn check_trust(_path: &Path, _require_root: bool) -> Result<()> {
    Ok(())
}

/// Real spelling of a path that may not exist yet (canonical parent + file name).
fn canon(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    match (p.parent(), p.file_name()) {
        (Some(d), Some(n)) => std::fs::canonicalize(d)
            .map(|d| d.join(n))
            .unwrap_or_else(|_| p.to_path_buf()),
        _ => p.to_path_buf(),
    }
}

/// Loaded policy tiers plus the profile store.
pub struct Governance {
    layers: Vec<Arc<Layer>>,
    bindings: BTreeMap<String, String>,
    profiles_dir: Option<PathBuf>,
    protected: Vec<PathBuf>,
    user_home: Option<PathBuf>,
    error: Option<String>,
}

impl Governance {
    pub fn ungoverned() -> Self {
        Governance {
            layers: vec![],
            bindings: BTreeMap::new(),
            profiles_dir: None,
            protected: vec![],
            user_home: None,
            error: None,
        }
    }

    /// Load every present tier. Any present-but-bad tier makes the result a lockdown.
    pub fn load(src: &Sources) -> Governance {
        let mut g = Governance {
            layers: vec![],
            bindings: BTreeMap::new(),
            profiles_dir: src.profiles_dir.clone(),
            protected: vec![],
            user_home: src.user_home.clone(),
            error: None,
        };
        for (label, path, root) in [
            ("policy(system)", &src.system, true),
            ("policy(env)", &src.env, false),
            ("policy(home)", &src.home, false),
        ] {
            let Some(path) = path else { continue };
            if let Some(parent) = path.parent() {
                // The agent must not edit (or even enumerate) governance files.
                if label != "policy(home)" || !path.starts_with(crate::paths::home()) {
                    g.protected.push(path.clone());
                    if label == "policy(system)" {
                        g.protected.push(parent.to_path_buf());
                    }
                }
            }
            match std::fs::read_to_string(path) {
                Ok(text) => {
                    let r = (|| -> Result<Layer> {
                        if src.enforce_trust {
                            check_trust(path, root)?;
                        }
                        let spec = Spec::parse(&text)?;
                        for (k, v) in &spec.bindings {
                            g.bindings.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                        Layer::compile(label, spec, src.user_home.as_deref())
                    })();
                    match r {
                        Ok(l) => g.layers.push(Arc::new(l)),
                        Err(e) => {
                            g.error = Some(format!("{label} {}: {e:#}", path.display()));
                            return g;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    g.error = Some(format!("{label} {}: {e}", path.display()));
                    return g;
                }
            }
        }
        if let Some(d) = &src.profiles_dir {
            g.protected.push(d.clone());
        }
        // Protect every spelling: gate checks see both the lexical and the symlink-resolved path.
        let real: Vec<PathBuf> = g.protected.iter().map(|p| canon(p)).collect();
        for r in real {
            if !g.protected.contains(&r) {
                g.protected.push(r);
            }
        }
        g
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub fn is_governed(&self) -> bool {
        self.error.is_some() || !self.layers.is_empty()
    }
    pub fn bindings(&self) -> &BTreeMap<String, String> {
        &self.bindings
    }

    fn load_profile(&self, name: &str) -> Result<Layer> {
        anyhow::ensure!(
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                && !name.contains(".."),
            "invalid profile name `{name}`"
        );
        let dir = self
            .profiles_dir
            .as_ref()
            .ok_or_else(|| anyhow!("no profiles directory"))?;
        let path = dir.join(format!("{name}.toml"));
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("profile `{name}` ({})", path.display()))?;
        let spec = Spec::parse(&text).with_context(|| format!("profile `{name}`"))?;
        anyhow::ensure!(
            spec.bindings.is_empty(),
            "a profile cannot carry [bindings]"
        );
        Layer::compile(&format!("profile({name})"), spec, self.user_home.as_deref())
    }

    /// policy ∩ surface profile ∩ agent profile. A bound profile that cannot be loaded denies the
    /// whole surface (there is no fallback that could be looser than the profile it replaces).
    pub fn effective_for(&self, surface: &str, agent: Option<&str>) -> Effective {
        if let Some(e) = &self.error {
            let mut eff = Effective::lockdown(format!("governance policy unusable: {e}"));
            eff.surface = surface.into();
            return eff;
        }
        let mut eff = Effective::from_layers(surface, self.layers.clone(), self.protected.clone());
        let mut keys = vec![surface.to_string()];
        if matches!(surface, "slack" | "telegram" | "webhook") {
            keys.push("messaging".into());
        }
        if let Some(a) = agent {
            keys.push(format!("task:{a}"));
        }
        for k in keys {
            if let Some(name) = self.bindings.get(&k) {
                match self.load_profile(name) {
                    Ok(l) => eff = eff.narrowed(Arc::new(l)),
                    Err(e) => {
                        let mut l = Effective::lockdown(format!(
                            "profile bound to `{k}` is unusable: {e:#}"
                        ));
                        l.surface = surface.into();
                        return l;
                    }
                }
            }
        }
        eff
    }

    /// Scope for a subagent: the parent's boundary narrowed by the child's agent profile. The
    /// parent must be allowed to spawn that agent; a child can never exceed its parent.
    pub fn spawn_scope(&self, parent: &Effective, child_agent: &str) -> Result<Effective, String> {
        parent.permits_spawn(child_agent)?;
        let mut scope = parent.narrowed_clone();
        // Subagents also run under the `subagent` surface profile, then the agent's own.
        for (key, what) in [
            ("subagent".to_string(), "subagent surface".to_string()),
            (
                format!("task:{child_agent}"),
                format!("agent `{child_agent}`"),
            ),
        ] {
            if let Some(name) = self.bindings.get(&key) {
                match self.load_profile(name) {
                    Ok(l) => scope = scope.narrowed(Arc::new(l)),
                    Err(e) => return Err(format!("profile for {what} unusable: {e:#}")),
                }
            }
        }
        Ok(scope)
    }
}

impl Effective {
    fn narrowed_clone(&self) -> Effective {
        Effective {
            surface: self.surface.clone(),
            layers: self.layers.clone(),
            lockdown: self.lockdown.clone(),
            protected: self.protected.clone(),
        }
    }
}

static BOOT: OnceLock<Governance> = OnceLock::new();

/// Process-wide governance, loaded once.
pub fn boot() -> &'static Governance {
    BOOT.get_or_init(|| Governance::load(&Sources::from_env()))
}

/// Effective governance for the current surface (`DEV_TEAM_SURFACE`, default `cli`).
pub fn effective() -> Arc<Effective> {
    let surface = std::env::var("DEV_TEAM_SURFACE").unwrap_or_else(|_| "cli".into());
    Arc::new(boot().effective_for(&surface, None))
}

/// Surface name for a run at `depth` (0 = the user's own session, deeper = subagent).
pub fn surface_for(depth: u32) -> String {
    if depth > 0 {
        "subagent".into()
    } else {
        SURFACE
            .try_with(|s| s.clone())
            .unwrap_or_else(|_| std::env::var("DEV_TEAM_SURFACE").unwrap_or_else(|_| "cli".into()))
    }
}

tokio::task_local! {
    static SURFACE: String;
}

/// Every surface a policy `[bindings]` key may name. `cli` and `subagent` are the interactive
/// and delegated ones; the rest are set by the unattended entry points via [`with_surface`].
pub const SURFACES: &[&str] = &[
    "cli",
    "subagent",
    "cron",
    "heartbeat",
    "taskq",
    "monitor",
    "workflow",
    "task",
    "http",
    "slack",
    "telegram",
    "webhook",
    "messaging",
    "fleet",
];

tokio::task_local! {
    static APPROVAL_OVERRIDE: String;
}

/// Run `fut` with a per-run approval mode (`ask` | `auto` | `readonly`) that wins over both the
/// agent's own setting and the global config (unattended jobs pin their own policy).
pub async fn with_approval<F: std::future::Future>(mode: Option<&str>, fut: F) -> F::Output {
    match mode.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => APPROVAL_OVERRIDE.scope(m.to_string(), fut).await,
        None => fut.await,
    }
}

/// The approval mode pinned by an enclosing [`with_approval`], if any.
pub fn approval_override() -> Option<String> {
    APPROVAL_OVERRIDE.try_with(|m| m.clone()).ok()
}

/// Run `fut` with governance surface `surface` (consulted by `surface_for` for depth-0 turns
/// started inside it). Nested calls take the innermost surface.
pub async fn with_surface<F: std::future::Future>(surface: &str, fut: F) -> F::Output {
    SURFACE.scope(surface.to_string(), fut).await
}

/// The user's own sandbox preference: `DEV_TEAM_SANDBOX`, else `sandbox = "..."` in config.toml.
pub fn user_sandbox_tier() -> Tier {
    if let Some(t) = std::env::var("DEV_TEAM_SANDBOX")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return t;
    }
    std::fs::read_to_string(crate::paths::config_file())
        .ok()
        .and_then(|s| s.parse::<toml::Table>().ok())
        .and_then(|t| t.get("sandbox").and_then(|v| v.as_str().map(String::from)))
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(crate::sandbox::default_tier)
}

// ------------------------------------------------------------------ CLI

#[derive(clap::Subcommand, Debug)]
pub enum GovCmd {
    /// Show the effective governance (policy tiers, bound profiles, sandbox availability).
    Show {
        #[arg(long, default_value = "cli")]
        surface: String,
        #[arg(long)]
        agent: Option<String>,
    },
    /// Ask the gate what it would decide for a tool call, e.g. `check bash '{"command":"ls"}'`.
    Check {
        tool: String,
        /// Tool input as JSON.
        input: String,
        #[arg(long, default_value = "ask")]
        mode: String,
        /// Structured decision (verdict, rule id, reason).
        #[arg(long)]
        json: bool,
    },
    /// Trace which layer and rule decide an item: `explain command "git push --force"`.
    /// Scopes: command, tool, mcp, path (read), path-write, spawn, host, cron, feature, approval.
    Explain {
        /// Scope of the item (omit with --batch).
        scope: Option<String>,
        /// The item: a command line, tool name, path, URL/host, agent name, ...
        item: Option<String>,
        #[arg(long, default_value = "cli")]
        surface: String,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        json: bool,
        /// JSON-lines file of `{"scope","item","surface"?,"agent"?}` (`-` = stdin).
        #[arg(long)]
        batch: Option<String>,
    },
    /// Parse the policy and every profile; exit 1 if anything is invalid (a bad policy locks
    /// everything down, so check before deploying).
    Validate,
    /// List the built-in deny rules with ids (what `[deny_rules] disabled` and overrides name).
    Rules {
        #[arg(long)]
        json: bool,
    },
    /// Open (or close with `off`) a time-boxed auto-approve window: `yolo 6h`, `yolo off`.
    /// Capped by policy `approval.auto_grant_max_secs`; survives restarts; never overrides a deny.
    Yolo { duration: String },
}

/// One traced decision.
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct Decision {
    pub scope: String,
    pub item: String,
    pub surface: String,
    pub agent: Option<String>,
    /// `allow` or `deny`.
    pub verdict: String,
    pub layer: Option<String>,
    pub rule: Option<String>,
    pub reason: String,
    /// A deny that names a rule (as opposed to a missing allow).
    pub explicit_deny: bool,
}

/// Split `layer: message` and pull the last backticked rule out of a governance reason.
fn parse_reason(eff: &Effective, reason: &str) -> (Option<String>, Option<String>) {
    let layer = reason
        .split_once(": ")
        .map(|(l, _)| l.to_string())
        .filter(|l| eff.layer_names().contains(&l.as_str()));
    let rule = if reason.contains("denied by") || reason.contains("rule") {
        reason
            .rsplit('`')
            .nth(1)
            .map(String::from)
            .filter(|r| !r.is_empty())
    } else {
        crate::denyrules::rule_id_of(reason).map(String::from)
    };
    (layer, rule)
}

pub fn explain(
    g: &Governance,
    scope: &str,
    item: &str,
    surface: &str,
    agent: Option<&str>,
) -> Result<Decision> {
    let eff = g.effective_for(surface, agent);
    let cwd = std::env::current_dir().unwrap_or_default();
    let verdict: Option<String> = match scope {
        "command" => eff.deny_command(item).or_else(|| {
            crate::denyrules::evaluate(item)
                .into_iter()
                .next()
                .map(|h| format!("deny rule {}", h.refusal()))
        }),
        "tool" => eff.deny_tool(item, None),
        "mcp" => eff.deny_tool(&format!("mcp__{}", item.replace('/', "__")), None),
        "path" | "path-read" => eff
            .path_denied(Path::new(item), &cwd)
            .then(|| format!("`{item}` is protected or denied"))
            .or_else(|| eff.path_violation(Path::new(item), &cwd, false)),
        "path-write" => eff
            .path_denied(Path::new(item), &cwd)
            .then(|| format!("`{item}` is protected or denied"))
            .or_else(|| eff.path_violation(Path::new(item), &cwd, true)),
        "spawn" => eff.permits_spawn(item).err(),
        "host" => eff.check_url(item).err(),
        "cron" => eff.permits_cron(Some(item)).err(),
        "feature" => eff.permits_feature(item).err(),
        "approval" => {
            let want: Mode = item.parse().map_err(|_| anyhow!("unknown approval mode `{item}`"))?;
            let got = eff.clamp_mode(want);
            (got != want).then(|| format!("mode `{item}` is raised to `{}`", got.as_str()))
        }
        other => anyhow::bail!(
            "unknown scope `{other}` (command, tool, mcp, path, path-write, spawn, host, cron, feature, approval)"
        ),
    };
    let (layer, rule) = verdict
        .as_deref()
        .map(|r| parse_reason(&eff, r))
        .unwrap_or((None, None));
    Ok(Decision {
        scope: scope.into(),
        item: item.into(),
        surface: surface.into(),
        agent: agent.map(String::from),
        verdict: if verdict.is_some() { "deny" } else { "allow" }.into(),
        explicit_deny: rule.is_some(),
        layer,
        rule,
        reason: verdict.unwrap_or_else(|| "no layer objects".into()),
    })
}

/// Every profile file and the policy tiers, parsed as the loader would. Returns problems.
pub fn validate(g: &Governance) -> Vec<String> {
    let mut problems = vec![];
    if let Some(e) = g.error() {
        problems.push(format!("policy: {e}"));
    }
    if let Some(dir) = &g.profiles_dir {
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut names: Vec<String> = rd
                .flatten()
                .filter_map(|e| e.file_name().to_str().map(String::from))
                .filter_map(|n| n.strip_suffix(".toml").map(String::from))
                .collect();
            names.sort();
            for n in names {
                if let Err(e) = g.load_profile(&n) {
                    problems.push(format!("profile `{n}`: {e:#}"));
                }
            }
        }
    }
    for (k, v) in &g.bindings {
        if let Err(e) = g.load_profile(v) {
            problems.push(format!("binding `{k}` -> `{v}`: {e:#}"));
        }
    }
    problems
}

pub fn run_cmd(cmd: GovCmd) -> Result<()> {
    match cmd {
        GovCmd::Show { surface, agent } => {
            let g = boot();
            let eff = g.effective_for(&surface, agent.as_deref());
            let v = serde_json::json!({
                "summary": eff.summary(),
                "bindings": g.bindings(),
                "surfaces": SURFACES,
                "sandbox_backend": format!("{:?}", crate::sandbox::detect()),
                "user_sandbox_tier": user_sandbox_tier().as_str(),
                "system_policy": system_policy_path().display().to_string(),
            });
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        GovCmd::Check {
            tool,
            input,
            mode,
            json,
        } => {
            let input: serde_json::Value = serde_json::from_str(&input)?;
            let cwd = std::env::current_dir()?;
            let gate = crate::tools::gate::Gate::new(mode.parse()?, cwd);
            let d = gate.check(&tool, &input);
            if json {
                let (verdict, reason) = match &d {
                    crate::tools::Decision::Allow => ("allow", String::new()),
                    crate::tools::Decision::Ask(r) => ("ask", r.clone()),
                    crate::tools::Decision::Deny(r) => ("deny", r.clone()),
                };
                println!(
                    "{}",
                    serde_json::json!({
                        "verdict": verdict,
                        "reason": reason,
                        "rule_id": crate::denyrules::rule_id_of(&reason),
                    })
                );
            } else {
                println!("{d:?}");
            }
        }
        GovCmd::Explain {
            scope,
            item,
            surface,
            agent,
            json,
            batch,
        } => {
            let g = boot();
            if let Some(src) = batch {
                let text = if src == "-" {
                    let mut s = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
                    s
                } else {
                    std::fs::read_to_string(&src).with_context(|| format!("read {src}"))?
                };
                let mut errors = 0;
                for (i, line) in text.lines().enumerate() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let out = serde_json::from_str::<serde_json::Value>(line)
                        .map_err(|e| anyhow!("{e}"))
                        .and_then(|v| {
                            let s = |k: &str| v.get(k).and_then(|x| x.as_str());
                            explain(
                                g,
                                s("scope").ok_or_else(|| anyhow!("missing `scope`"))?,
                                s("item").ok_or_else(|| anyhow!("missing `item`"))?,
                                s("surface").unwrap_or(&surface),
                                s("agent").or(agent.as_deref()),
                            )
                        });
                    match out {
                        Ok(d) => println!("{}", serde_json::to_string(&d)?),
                        Err(e) => {
                            errors += 1;
                            println!(
                                "{}",
                                serde_json::json!({"line": i + 1, "error": e.to_string()})
                            );
                        }
                    }
                }
                if errors > 0 {
                    anyhow::bail!("{errors} line(s) could not be explained");
                }
                return Ok(());
            }
            let (Some(scope), Some(item)) = (scope, item) else {
                anyhow::bail!("usage: governance explain <scope> <item> (or --batch FILE|-)");
            };
            let d = explain(g, &scope, &item, &surface, agent.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&d)?);
            } else {
                println!(
                    "{}: {} {} on surface {}{}\n  layer: {}\n  rule:  {}\n  why:   {}",
                    d.verdict.to_uppercase(),
                    d.scope,
                    d.item,
                    d.surface,
                    d.agent
                        .as_deref()
                        .map(|a| format!(" (agent {a})"))
                        .unwrap_or_default(),
                    d.layer.as_deref().unwrap_or("-"),
                    d.rule.as_deref().unwrap_or("-"),
                    d.reason
                );
            }
        }
        GovCmd::Validate => {
            let g = boot();
            let problems = validate(g);
            if problems.is_empty() {
                println!("OK: policy and all profiles parse");
            } else {
                for p in &problems {
                    println!("INVALID {p}");
                }
                if g.error().is_some() {
                    println!("note: an invalid policy fails closed: every tool call is denied until it is fixed");
                }
                anyhow::bail!("{} problem(s) found", problems.len());
            }
        }
        GovCmd::Rules { json } => {
            let s = crate::denyrules::Settings::load();
            if json {
                let v: Vec<_> = crate::denyrules::CATALOG
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "id": r.id, "class": r.class, "description": r.description,
                            "instead": r.instead, "waivable": r.waivable,
                            "disabled": s.is_disabled(r.id),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                for r in crate::denyrules::CATALOG {
                    println!(
                        "{:<28} {:<17} {}{}{}",
                        r.id,
                        r.class,
                        r.description,
                        if r.waivable { "" } else { " [not waivable]" },
                        if s.is_disabled(r.id) {
                            " [disabled]"
                        } else {
                            ""
                        }
                    );
                }
            }
        }
        GovCmd::Yolo { duration } => {
            if duration == "off" {
                crate::trust::yolo_clear()?;
                println!("auto-approve window closed");
            } else {
                let secs = crate::trust::parse_duration(&duration)?;
                let got = crate::trust::yolo_set(secs)?;
                println!("auto-approve window open for {got}s (denials still apply)");
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::Decision;
    use serde_json::json;

    struct Fx {
        d: tempfile::TempDir,
    }

    impl Fx {
        fn new() -> Fx {
            Fx {
                d: tempfile::tempdir().unwrap(),
            }
        }
        fn file(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.d.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        }
        fn src(&self) -> Sources {
            Sources {
                profiles_dir: Some(self.d.path().join("profiles")),
                ..Default::default()
            }
        }
    }

    fn gate_with(eff: Effective, mode: Mode, cwd: &Path) -> crate::tools::gate::Gate {
        crate::tools::gate::Gate::new(mode, cwd)
            .with_audit_path(cwd.join("audit.jsonl"))
            .with_governance(Arc::new(eff))
    }

    #[test]
    fn spec_rejects_unknown_keys_and_parses_shape() {
        assert!(Spec::parse("approvall = 1").is_err());
        assert!(Spec::parse("[approval]\nmin = \"loud\"").is_err());
        let s = Spec::parse(
            "\u{feff}version=1\n[approval]\nmin=\"ask\"\n[commands]\ndeny=[\"a\"]\nallow=[\"b\"]\n[spawn]\nenabled=false\n",
        )
        .unwrap();
        assert_eq!(s.approval.min, Some(Mode::Ask));
        assert_eq!(s.commands.allow.as_deref(), Some(&["b".to_string()][..]));
        assert_eq!(s.spawn.enabled, Some(false));
    }

    #[test]
    fn tiers_compose_by_tightening_only() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.system = Some(fx.file("sys/policy.toml", "[approval]\nmin=\"ask\"\n[commands]\ndeny=[\"git push*\"]\n[sandbox]\nmin=\"standard\"\n"));
        src.env = Some(fx.file("env.toml", "[approval]\nmin=\"auto\"\n[sandbox]\nmin=\"off\"\n[commands]\ndeny=[\"npm publish*\"]\n"));
        src.home = Some(fx.file("home.toml", "[approval]\nmin=\"readonly\"\n"));
        let g = Governance::load(&src);
        assert!(g.error().is_none(), "{:?}", g.error());
        let e = g.effective_for("cli", None);
        // the loosest request is clamped to the strictest tier
        assert_eq!(e.clamp_mode(Mode::Auto), Mode::Readonly);
        // a later tier saying auto/off cannot lower the system tier's floor
        assert_eq!(e.sandbox_tier(Tier::Off), Tier::Standard);
        assert!(e.deny_command("git push origin").is_some());
        assert!(e.deny_command("npm publish").is_some());
        assert!(e.deny_command("ls").is_none());
        // only the env tier: auto stays auto
        let mut only_env = fx.src();
        only_env.env = src.env.clone();
        let e = Governance::load(&only_env).effective_for("cli", None);
        assert_eq!(e.clamp_mode(Mode::Auto), Mode::Auto);
    }

    #[test]
    fn bad_policy_fails_closed_everywhere() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file("p.toml", "this is = = not toml"));
        let g = Governance::load(&src);
        assert!(g.error().is_some());
        let e = g.effective_for("cli", None);
        assert!(e.lockdown_reason().is_some());
        assert_eq!(e.clamp_mode(Mode::Auto), Mode::Readonly);
        let cwd = fx.d.path().canonicalize().unwrap();
        let gate = gate_with(e, Mode::Auto, &cwd);
        for (t, i) in [
            ("bash", json!({"command":"ls"})),
            ("read_file", json!({"path":"x"})),
            ("whatever", json!({})),
        ] {
            assert!(matches!(gate.check(t, &i), Decision::Deny(_)), "{t}");
        }
        // unknown key = typo = lockdown, not silently ignored
        let mut src = fx.src();
        src.home = Some(fx.file("q.toml", "[approvl]\nmin=\"ask\"\n"));
        assert!(Governance::load(&src).error().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn trust_check_rejects_writable_policy() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fx::new();
        let p = fx.file("w.toml", "");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(check_trust(&p, false).is_err());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(check_trust(&p, false).is_ok());
        // owned by the test user, not root
        assert!(check_trust(&p, true).is_err());
        let mut src = fx.src();
        src.system = Some(p);
        src.enforce_trust = true;
        assert!(Governance::load(&src).error().is_some());
    }

    #[tokio::test]
    async fn cron_bound_profile_narrows_cron_turn_not_cli() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "policy.toml",
            "[bindings]\ncron=\"tight\"\nmessaging=\"tight\"\n",
        ));
        fx.file("profiles/tight.toml", "[approval]\nmin=\"readonly\"\n");
        let g = Governance::load(&src);
        assert_eq!(surface_for(0), "cli");
        let s = with_surface("cron", async { surface_for(0) }).await;
        assert_eq!(s, "cron");
        let nested = with_surface("cron", async { surface_for(1) }).await;
        assert_eq!(nested, "subagent");
        assert_eq!(
            g.effective_for(&s, None).clamp_mode(Mode::Auto),
            Mode::Readonly
        );
        assert_eq!(
            g.effective_for(&surface_for(0), None)
                .clamp_mode(Mode::Auto),
            Mode::Auto
        );
        // slack inherits the `messaging` binding
        assert_eq!(
            g.effective_for("slack", None).clamp_mode(Mode::Auto),
            Mode::Readonly
        );
    }

    #[test]
    fn host_cron_feature_fs_and_approval_rules_only_narrow() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "policy.toml",
            r#"
[approval]
allowed = ["ask", "readonly"]
auto_grant_max_secs = 600
[network]
allow_hosts = ["*.example.com", "example.com"]
deny_hosts = ["evil.example.com"]
[cron]
commands.allow = ["echo *"]
[browser]
enabled = false
[filesystem.write]
deny = ["/etc/**"]
[filesystem.read]
deny = ["/secret/**"]
[bindings]
cron = "tight"
"#,
        ));
        fx.file(
            "profiles/tight.toml",
            "[network]\nallow_hosts = [\"example.com\"]\n[approval]\nauto_grant_max_secs = 60\n",
        );
        let g = Governance::load(&src);
        assert!(g.error().is_none(), "{:?}", g.error());
        let e = g.effective_for("cli", None);
        assert_eq!(
            e.clamp_mode(Mode::Auto),
            Mode::Ask,
            "auto not permitted -> nearest stricter"
        );
        assert!(e.check_host("docs.example.com").is_ok());
        assert!(e.check_host("evil.example.com").is_err());
        assert!(e.check_host("other.org").is_err());
        assert!(e
            .check_url("https://user@docs.example.com:8443/x?y")
            .is_ok());
        assert!(e.check_url("https://other.org/x").is_err());
        // a profile narrows the allowed hosts further and the grant ceiling
        let c = g.effective_for("cron", None);
        assert!(c.check_host("docs.example.com").is_err());
        assert!(c.check_host("example.com").is_ok());
        assert_eq!(c.auto_grant_max_secs(), Some(60));
        assert_eq!(e.auto_grant_max_secs(), Some(600));
        assert!(e.permits_cron(Some("echo hi")).is_ok());
        assert!(e.permits_cron(Some("rm -rf x")).is_err());
        assert!(e.permits_feature("browser").is_err());
        assert!(e.permits_feature("computer_use").is_ok());
        assert!(e.deny_tool("browser_open", None).is_some());
        let cwd = Path::new("/work");
        assert!(e
            .path_violation(Path::new("/etc/passwd"), cwd, true)
            .is_some());
        assert!(e
            .path_violation(Path::new("/etc/passwd"), cwd, false)
            .is_none());
        assert!(e
            .path_violation(Path::new("/secret/k"), cwd, false)
            .is_some());
        assert!(e
            .path_violation(Path::new("/secret/k"), cwd, true)
            .is_some());
    }

    #[test]
    fn explain_names_layer_and_rule_and_validate_finds_bad_profiles() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "policy.toml",
            "[commands]\ndeny = [\"git push*\"]\n[bindings]\ncron = \"broken\"\n",
        ));
        fx.file("profiles/ok.toml", "[spawn]\nenabled = false\n");
        fx.file("profiles/broken.toml", "bogus_key = 1\n");
        let g = Governance::load(&src);
        let d = explain(&g, "command", "git push origin x", "cli", None).unwrap();
        assert_eq!(d.verdict, "deny");
        assert!(d.explicit_deny);
        assert_eq!(d.rule.as_deref(), Some("git push*"));
        assert!(d.layer.is_some());
        let d = explain(&g, "command", "ls", "cli", None).unwrap();
        assert_eq!(d.verdict, "allow");
        let d = explain(&g, "command", "terraform destroy", "cli", None).unwrap();
        assert_eq!(d.verdict, "deny");
        assert!(d.reason.contains("infra.terraform_destroy"));
        assert!(explain(&g, "nonsense", "x", "cli", None).is_err());
        let problems = validate(&g);
        assert!(
            problems.iter().any(|p| p.contains("broken")),
            "{problems:?}"
        );
        assert!(!problems.iter().any(|p| p.contains("`ok`")));
    }

    #[test]
    fn profiles_only_narrow() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "policy.toml",
            "[approval]\nmin=\"ask\"\n[commands]\nallow=[\"git *\", \"ls*\"]\ndeny=[\"git push*\"]\n[bindings]\ncron=\"wide\"\nsubagent=\"tight\"\n",
        ));
        // a profile that tries to widen everything
        fx.file(
            "profiles/wide.toml",
            "[approval]\nmin=\"auto\"\n[sandbox]\nmin=\"off\"\n[commands]\nallow=[\"*\"]\ndeny=[]\n[spawn]\nenabled=true\n",
        );
        fx.file(
            "profiles/tight.toml",
            "[approval]\nmin=\"readonly\"\n[commands]\ndeny=[\"git commit*\"]\n",
        );
        let g = Governance::load(&src);
        let wide = g.effective_for("cron", None);
        assert_eq!(
            wide.clamp_mode(Mode::Auto),
            Mode::Ask,
            "profile cannot loosen policy"
        );
        assert!(
            wide.deny_command("rm -rf build").is_some(),
            "allow-list still binds"
        );
        assert!(wide.deny_command("git push").is_some(), "deny still binds");
        assert!(wide.deny_command("git status").is_none());
        let tight = g.effective_for("subagent", None);
        assert_eq!(tight.clamp_mode(Mode::Auto), Mode::Readonly);
        assert!(tight.deny_command("git commit -m x").is_some());
        // unbound surface: policy alone
        assert_eq!(
            g.effective_for("gateway", None).clamp_mode(Mode::Auto),
            Mode::Ask
        );
    }

    #[test]
    fn unusable_bound_profile_denies_the_surface() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file("policy.toml", "[bindings]\ncron=\"missing\"\n"));
        let g = Governance::load(&src);
        assert!(g.effective_for("cron", None).lockdown_reason().is_some());
        assert!(g.effective_for("cli", None).lockdown_reason().is_none());
        fx.file("profiles/bad.toml", "[bindings]\ncli=\"x\"\n");
        let mut src = fx.src();
        src.home = Some(fx.file("policy2.toml", "[bindings]\ncli=\"bad\"\n"));
        assert!(Governance::load(&src)
            .effective_for("cli", None)
            .lockdown_reason()
            .is_some());
        // path traversal in a profile name
        let mut src = fx.src();
        src.home = Some(fx.file("policy3.toml", "[bindings]\ncli=\"../policy\"\n"));
        assert!(Governance::load(&src)
            .effective_for("cli", None)
            .lockdown_reason()
            .is_some());
    }

    #[test]
    fn spawn_scopes_never_exceed_parent() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "policy.toml",
            "[spawn.agents]\nallow=[\"reviewer\",\"worker\"]\ndeny=[\"worker\"]\n[bindings]\n\"task:reviewer\"=\"ro\"\n",
        ));
        fx.file(
            "profiles/ro.toml",
            "[approval]\nmin=\"readonly\"\n[spawn]\nenabled=false\n",
        );
        let g = Governance::load(&src);
        let parent = g.effective_for("cli", None);
        assert!(parent.permits_spawn("reviewer").is_ok());
        assert!(
            parent.permits_spawn("worker").is_err(),
            "deny beats allow in a level"
        );
        assert!(parent.permits_spawn("other").is_err());
        let child = g.spawn_scope(&parent, "reviewer").unwrap();
        assert_eq!(child.clamp_mode(Mode::Auto), Mode::Readonly);
        assert!(
            child.permits_spawn("reviewer").is_err(),
            "child profile disables spawning"
        );
        assert!(g.spawn_scope(&parent, "other").is_err());
    }

    #[test]
    fn spawn_scope_inherits_parent_profile_and_subagent_surface() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file("policy.toml", "[bindings]\ncli=\"locked\"\n"));
        fx.file("profiles/locked.toml", "[approval]\nmin=\"readonly\"\n");
        let g = Governance::load(&src);
        let parent = g.effective_for("cli", None);
        assert_eq!(parent.clamp_mode(Mode::Auto), Mode::Readonly);
        // No `subagent`/`task:` binding: the child must still carry the parent's limits.
        let child = g.spawn_scope(&parent, "anyone").unwrap();
        assert_eq!(child.clamp_mode(Mode::Auto), Mode::Readonly);
    }

    #[test]
    fn mcp_and_tool_rules() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "policy.toml",
            "[mcp]\ndeny=[\"shell\",\"fs/write\"]\n[tools]\ndeny=[\"WebFetch\"]\n",
        ));
        let e = Governance::load(&src).effective_for("cli", None);
        assert!(e.deny_tool("mcp__shell__run", None).is_some());
        assert!(e.deny_tool("mcp__fs__write", None).is_some());
        assert!(e.deny_tool("mcp__fs__read", None).is_none());
        assert!(e.deny_tool("webfetch", None).is_some(), "case-insensitive");
        assert!(e.deny_tool("Bash", Some("bash")).is_none());
        assert!(!e.permits_mcp_server("shell"));
        assert!(e.permits_mcp_server("fs"));
    }

    #[test]
    fn gate_enforces_ceiling_over_user_allow_rules_and_auto_mode() {
        let fx = Fx::new();
        let cwd = fx.d.path().canonicalize().unwrap();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "policy.toml",
            "[approval]\nmin=\"ask\"\n[commands]\ndeny=[\"argv:git push --force*\", \"terraform apply*\"]\n[paths]\ndeny=[\"**/prod.tfvars\"]\nread_only=[\"**/vendor/**\"]\n",
        ));
        let e = Governance::load(&src).effective_for("cli", None);
        let rules = crate::tools::gate::GateRules {
            allow_commands: vec!["terraform *".into(), "git *".into()],
            allow_paths: vec!["**".into()],
            ..Default::default()
        };
        let gate = gate_with(e, Mode::Auto, &cwd).with_rules(&rules).unwrap();
        assert_eq!(
            gate.mode(),
            Mode::Ask,
            "auto request clamped by the ceiling"
        );
        let bash = |c: &str| gate.check("bash", &json!({"command": c}));
        assert!(matches!(
            bash("terraform apply -auto-approve"),
            Decision::Deny(_)
        ));
        assert!(matches!(
            bash("sudo git -C r push --force origin x"),
            Decision::Deny(_)
        ));
        assert!(matches!(
            bash("bash -c 'cd x && git push -f --force'"),
            Decision::Deny(_)
        ));
        assert!(!matches!(bash("git push origin x"), Decision::Deny(_)));
        let p = cwd.join("infra/prod.tfvars");
        assert!(matches!(
            gate.check("read_file", &json!({"path": p.to_str().unwrap()})),
            Decision::Deny(_)
        ));
        assert!(matches!(bash("cat infra/prod.tfvars"), Decision::Deny(_)));
        let v = cwd.join("vendor/lib.rs");
        assert!(matches!(
            gate.check(
                "write_file",
                &json!({"path": v.to_str().unwrap(), "content": "x"})
            ),
            Decision::Deny(_)
        ));
        assert!(!matches!(
            gate.check("read_file", &json!({"path": v.to_str().unwrap()})),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn policy_files_are_protected_from_the_agent() {
        let fx = Fx::new();
        let cwd = fx.d.path().canonicalize().unwrap();
        let mut src = fx.src();
        let pol = fx.file("etc/policy.toml", "[approval]\nmin=\"ask\"\n");
        src.env = Some(pol.clone());
        let e = Governance::load(&src).effective_for("cli", None);
        let gate = gate_with(e, Mode::Auto, &cwd);
        let w = gate.check(
            "write_file",
            &json!({"path": pol.to_str().unwrap(), "content": "x"}),
        );
        assert!(matches!(w, Decision::Deny(_)), "{w:?}");
        let c = gate.check(
            "bash",
            &json!({"command": format!("echo '' > {}", pol.display())}),
        );
        assert!(matches!(c, Decision::Deny(_)), "{c:?}");
        let r = gate.check(
            "read_file",
            &json!({"path": cwd.join("profiles/x.toml").to_str().unwrap()}),
        );
        assert!(
            matches!(r, Decision::Deny(_)),
            "profiles dir protected: {r:?}"
        );
    }

    #[test]
    fn path_allowlist_blocks_outside_and_symlink_escape() {
        let fx = Fx::new();
        let cwd = fx.d.path().canonicalize().unwrap();
        let work = cwd.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let secret = cwd.join("secret.txt");
        std::fs::write(&secret, "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, work.join("link")).unwrap();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "policy.toml",
            &format!("[paths]\nallow=[\"{}/work/**\"]\n", cwd.display()),
        ));
        let e = Governance::load(&src).effective_for("cli", None);
        let gate = gate_with(e, Mode::Auto, &cwd);
        std::fs::write(work.join("a.txt"), "x").unwrap();
        let ok = gate.check(
            "read_file",
            &json!({"path": work.join("a.txt").to_str().unwrap()}),
        );
        assert!(!matches!(ok, Decision::Deny(_)), "{ok:?}");
        let out = gate.check("read_file", &json!({"path": secret.to_str().unwrap()}));
        assert!(matches!(out, Decision::Deny(_)));
        #[cfg(unix)]
        {
            let l = gate.check(
                "read_file",
                &json!({"path": work.join("link").to_str().unwrap()}),
            );
            assert!(matches!(l, Decision::Deny(_)), "symlink to outside: {l:?}");
        }
    }

    #[test]
    fn command_allowlist_requires_every_segment() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "policy.toml",
            "[commands]\nallow=[\"git status*\",\"ls*\"]\n",
        ));
        let e = Governance::load(&src).effective_for("cli", None);
        assert!(e.deny_command("git status -s").is_none());
        assert!(e.deny_command("git status && ls -la").is_none());
        assert!(e.deny_command("git status; rm -rf x").is_some());
        assert!(e.deny_command("ls $(rm x)").is_some());
        assert!(e.deny_command("bash -c ls").is_some());
    }

    #[test]
    fn sandbox_and_scrub_settings_compose() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.system = None;
        src.env = Some(fx.file("a.toml", "[sandbox]\nmin=\"strict\"\nrequire_isolation=true\nnetwork=false\nenv_scrub_prefixes=[\"X_\"]\nhide=[\"~/h\"]\n"));
        src.user_home = Some("/home/u".into());
        src.home = Some(fx.file(
            "b.toml",
            "[sandbox]\nmin=\"off\"\nnetwork=true\nwrite=[\"/w\"]\n",
        ));
        let e = Governance::load(&src).effective_for("cli", None);
        assert_eq!(e.sandbox_tier(Tier::Off), Tier::Strict);
        assert!(e.require_isolation());
        assert!(
            !e.network_allowed(),
            "any layer can cut the network; none can restore it"
        );
        assert_eq!(e.scrub_prefixes(), ["X_"]);
        assert_eq!(
            e.sandbox_hide(Some(Path::new("/home/u"))),
            [PathBuf::from("/home/u/h")]
        );
        assert_eq!(e.sandbox_write(None), [PathBuf::from("/w")]);
        // policy tier can only raise the user's own choice
        assert_eq!(
            Effective::open().sandbox_tier(Tier::Standard),
            Tier::Standard
        );
    }
}
