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
use crate::policy_dist::{OnUnavailable, SigState};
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
    /// `memory add`, `lessons add`, the learn tool, consolidation and auto-skills.
    pub memory_writes: FeatureSpec,
    pub messaging: FeatureSpec,
    pub plugin_install: FeatureSpec,
    pub decisions: FeatureSpec,
    pub external_access: ExtSpec,
    pub redact_patterns: Vec<String>,
    pub bindings: BTreeMap<String, String>,
    /// Central distribution (see `policy_dist`).
    pub distribution: crate::policy_dist::DistSpec,
    pub identity: crate::policy_dist::IdentitySpec,
    /// Refuse unsigned or unverified policy documents (fetched doc and non-system tiers).
    pub require_policy_signature: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExtSpec {
    /// Hosts plugin/skill registry fetches may reach (globs). Absent = no extra restriction.
    pub registry_hosts: Option<Vec<String>>,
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
                "memory_writes" => &l.spec.memory_writes,
                "messaging" => &l.spec.messaging,
                "plugin_install" => &l.spec.plugin_install,
                "decisions" => &l.spec.decisions,
                _ => continue,
            };
            if f.enabled == Some(false) {
                return Err(format!("{}: {feature} is disabled", l.name));
            }
        }
        Ok(())
    }

    /// May a plugin/skill registry at `host` be fetched? Every layer's `external_access.registry_hosts`
    /// allowlist must admit it (and the general network rules still apply separately).
    pub fn check_registry_host(&self, host: &str) -> Result<(), String> {
        if let Some(r) = &self.lockdown {
            return Err(r.clone());
        }
        let host = host.to_ascii_lowercase();
        for l in &self.layers {
            if let Some(allow) = &l.spec.external_access.registry_hosts {
                let ok = allow
                    .iter()
                    .any(|g| host_glob(g).map(|m| m.is_match(&host)).unwrap_or(false));
                if !ok {
                    return Err(format!(
                        "{}: registry host `{host}` is not in external_access.registry_hosts",
                        l.name
                    ));
                }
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
            .chain(crate::platform::redact_patterns())
            .collect()
    }

    /// Deny reason if `cmd` hits a deny rule or falls outside an allow-list of any layer.
    pub fn deny_command(&self, cmd: &str) -> Option<String> {
        if let Some(r) = &self.lockdown {
            return Some(r.clone());
        }
        if let Some(r) = crate::platform::deny_command(cmd) {
            return Some(r);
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
    /// Central policy URL (`DEV_TEAM_POLICY_URL`); a local `[distribution] source` is the fallback.
    pub policy_url: Option<String>,
    /// Where the last-known-good central document is cached (`<home>/policy-cache`).
    pub cache_dir: Option<PathBuf>,
    /// Trusted signing issuers; `None` loads the default trust files.
    pub trust: Option<crate::policy_dist::TrustFile>,
    /// Refuse unsigned policy (`DEV_TEAM_REQUIRE_POLICY_SIGNATURE=1`).
    pub require_signature: bool,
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
            policy_url: std::env::var("DEV_TEAM_POLICY_URL")
                .ok()
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty()),
            cache_dir: Some(crate::policy_dist::cache_dir(&crate::paths::home())),
            trust: None,
            require_signature: matches!(
                std::env::var("DEV_TEAM_REQUIRE_POLICY_SIGNATURE")
                    .unwrap_or_default()
                    .as_str(),
                "1" | "true" | "yes" | "on"
            ),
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
    /// Central distribution state (authority layer), refreshed live.
    dist: Option<Dist>,
    /// Signature state of each local tier, for `governance show`.
    provenance: Vec<(String, SigState)>,
    require_signature: bool,
    trust: crate::policy_dist::TrustFile,
}

/// The centrally distributed document: where it comes from and what is currently in force.
pub struct Dist {
    pub url: String,
    pub on_unavailable: OnUnavailable,
    pub refresh_secs: u64,
    pub cache_dir: PathBuf,
    /// `env` or `policy` (which tier named the source).
    pub origin: String,
    live: std::sync::RwLock<DistLive>,
}

#[derive(Default, Clone)]
struct DistLive {
    layer: Option<Arc<Layer>>,
    /// Set while no usable document is available and the policy says fail closed.
    error: Option<String>,
    degraded: bool,
    sig: Option<SigState>,
    fetched_at: Option<u64>,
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
            dist: None,
            provenance: vec![],
            require_signature: false,
            trust: Default::default(),
        }
    }

    /// Load every present tier. Any present-but-bad tier makes the result a lockdown.
    pub fn load(src: &Sources) -> Governance {
        let trust = src
            .trust
            .clone()
            .unwrap_or_else(crate::policy_dist::TrustFile::load_default);
        let mut g = Governance {
            layers: vec![],
            bindings: BTreeMap::new(),
            profiles_dir: src.profiles_dir.clone(),
            protected: vec![],
            user_home: src.user_home.clone(),
            error: None,
            dist: None,
            provenance: vec![],
            require_signature: src.require_signature,
            trust,
        };
        let mut dist_spec = crate::policy_dist::DistSpec::default();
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
                        let sig = crate::policy_dist::verify(&text, &spec, &g.trust)?;
                        g.require_signature |= spec.require_policy_signature;
                        if g.require_signature && !root && !sig.is_verified() {
                            anyhow::bail!(
                                "require_policy_signature is set and this policy is {}",
                                sig.label()
                            );
                        }
                        g.provenance.push((label.to_string(), sig));
                        for (k, v) in &spec.bindings {
                            g.bindings.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                        let d = &spec.distribution;
                        if dist_spec.source.is_none() {
                            dist_spec.source = d.source.clone();
                        }
                        if dist_spec.on_unavailable.is_none() {
                            dist_spec.on_unavailable = d.on_unavailable.clone();
                        }
                        if dist_spec.refresh_secs.is_none() {
                            dist_spec.refresh_secs = d.refresh_secs;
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
        // Central distribution: env URL wins over a tier's `[distribution] source`.
        let url = src
            .policy_url
            .clone()
            .map(|u| (u, "env"))
            .or_else(|| dist_spec.source.clone().map(|u| (u, "policy")));
        if let (Some((url, origin)), Some(cache)) = (url, src.cache_dir.clone()) {
            match OnUnavailable::parse(dist_spec.on_unavailable.as_deref()) {
                Ok(on) => {
                    g.protected.push(cache.clone());
                    let d = Dist {
                        url,
                        on_unavailable: on,
                        refresh_secs: dist_spec
                            .refresh_secs
                            .unwrap_or(crate::policy_dist::DEFAULT_REFRESH_SECS)
                            .max(5),
                        cache_dir: cache,
                        origin: origin.into(),
                        live: Default::default(),
                    };
                    d.apply_cache(&g.trust, g.require_signature, g.user_home.as_deref());
                    g.dist = Some(d);
                }
                Err(e) => {
                    g.error = Some(format!("policy distribution: {e:#}"));
                    return g;
                }
            }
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

    /// Fetch the central document now (honoring the cache's freshness unless `force`), validate and
    /// cache it, and swap it into force. On failure the cached copy keeps serving; with no copy the
    /// `on_unavailable` policy applies.
    pub async fn refresh_distribution(
        &self,
        force: bool,
    ) -> Result<Option<crate::policy_dist::FetchOutcome>> {
        let Some(d) = &self.dist else {
            return Ok(None);
        };
        let check = |text: &str| -> Result<()> {
            compile_doc(
                text,
                &self.trust,
                self.require_signature,
                self.user_home.as_deref(),
            )
            .map(|_| ())
        };
        let r =
            crate::policy_dist::fetch(&d.url, &d.cache_dir, force, d.refresh_secs, &check).await;
        match r {
            Ok(o) => {
                d.apply_cache(
                    &self.trust,
                    self.require_signature,
                    self.user_home.as_deref(),
                );
                Ok(Some(o))
            }
            Err(e) => {
                let mut live = d.live.write().unwrap_or_else(|p| p.into_inner());
                if live.layer.is_none() {
                    d.mark_unavailable(&mut live, &format!("{e:#}"));
                }
                drop(live);
                d.emit_degraded();
                Err(e)
            }
        }
    }

    pub fn distribution(&self) -> Option<&Dist> {
        self.dist.as_ref()
    }

    /// Provenance of every loaded document for `governance show`.
    pub fn provenance(&self) -> serde_json::Value {
        let mut rows: Vec<serde_json::Value> = vec![];
        if let Some(d) = &self.dist {
            let live = d.live.read().unwrap_or_else(|p| p.into_inner());
            rows.push(serde_json::json!({
                "layer": "policy(central)",
                "source": d.url,
                "signature": live.sig.as_ref().map(|s| s.label()).unwrap_or_else(|| "none loaded".into()),
                "fetched_at": live.fetched_at,
            }));
        }
        for (l, s) in &self.provenance {
            rows.push(serde_json::json!({"layer": l, "signature": s.label()}));
        }
        serde_json::Value::Array(rows)
    }

    /// Overall signature state: the central document's if present, else the strongest local tier's.
    pub fn signature_state(&self) -> String {
        if let Some(d) = &self.dist {
            if let Some(s) = &d.live.read().unwrap_or_else(|p| p.into_inner()).sig {
                return s.label();
            }
        }
        self.provenance
            .first()
            .map(|(_, s)| s.label())
            .unwrap_or_else(|| "unsigned".into())
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub fn is_governed(&self) -> bool {
        self.error.is_some() || !self.layers.is_empty() || self.dist.is_some()
    }
    /// Profile bindings: the central document's win over local tiers'.
    pub fn bindings(&self) -> BTreeMap<String, String> {
        let mut m = self.bindings.clone();
        if let Some(l) = self.dist.as_ref().and_then(|d| d.live_layer()) {
            m.extend(l.spec.bindings.clone());
        }
        m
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
        let mut layers = self.layers.clone();
        if let Some(d) = &self.dist {
            let live = d.live.read().unwrap_or_else(|p| p.into_inner());
            if let Some(e) = &live.error {
                let mut eff = Effective::lockdown(format!("central policy unavailable: {e}"));
                eff.surface = surface.into();
                return eff;
            }
            // The central document is the authority: first layer, local tiers narrow further.
            if let Some(l) = &live.layer {
                layers.insert(0, l.clone());
            }
        }
        let bindings = self.bindings();
        let mut eff = Effective::from_layers(surface, layers, self.protected.clone());
        let mut keys = vec![surface.to_string()];
        if matches!(surface, "slack" | "telegram" | "webhook") {
            keys.push("messaging".into());
        }
        if let Some(a) = agent {
            keys.push(format!("task:{a}"));
        }
        for k in keys {
            if let Some(name) = bindings.get(&k) {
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
            if let Some(name) = self.bindings().get(&key) {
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

/// Parse, verify and compile a central document.
fn compile_doc(
    text: &str,
    trust: &crate::policy_dist::TrustFile,
    require: bool,
    home: Option<&Path>,
) -> Result<(Layer, SigState)> {
    let spec = Spec::parse(text)?;
    let sig = crate::policy_dist::verify(text, &spec, trust)?;
    if (require || spec.require_policy_signature) && !sig.is_verified() {
        anyhow::bail!(
            "central policy must be signed by a trusted issuer but is {}",
            sig.label()
        );
    }
    Ok((Layer::compile("policy(central)", spec, home)?, sig))
}

impl Dist {
    fn live_layer(&self) -> Option<Arc<Layer>> {
        self.live
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .layer
            .clone()
    }

    /// Replace the live state with whatever the cache holds now.
    fn apply_cache(
        &self,
        trust: &crate::policy_dist::TrustFile,
        require: bool,
        home: Option<&Path>,
    ) {
        let mut live = self.live.write().unwrap_or_else(|p| p.into_inner());
        let prev = live.layer.clone();
        let fresh = DistLive::default();
        *live = fresh;
        match crate::policy_dist::read_cache(&self.cache_dir, &self.url) {
            Some((text, meta)) => match compile_doc(&text, trust, require, home) {
                Ok((layer, sig)) => {
                    live.layer = Some(Arc::new(layer));
                    live.sig = Some(sig);
                    live.fetched_at = Some(meta.fetched_at);
                }
                Err(e) => {
                    live.layer = prev;
                    if live.layer.is_none() {
                        self.mark_unavailable(&mut live, &format!("cached policy unusable: {e:#}"));
                    }
                }
            },
            None => {
                live.layer = prev;
                if live.layer.is_none() {
                    self.mark_unavailable(
                        &mut live,
                        "no policy fetched yet; run `dev-team governance fetch`",
                    );
                }
            }
        }
    }

    fn mark_unavailable(&self, live: &mut DistLive, why: &str) {
        match self.on_unavailable {
            OnUnavailable::FailClosed => {
                live.error = Some(format!("{} ({why})", self.url));
            }
            OnUnavailable::Degrade => {
                live.degraded = true;
            }
        }
    }

    pub fn is_degraded(&self) -> bool {
        self.live.read().unwrap_or_else(|p| p.into_inner()).degraded
    }

    /// Audit that enforcement is running without the central ceiling (`on_unavailable: degrade`).
    pub fn emit_degraded(&self) {
        if self.is_degraded() {
            crate::store::sel::emit(
                crate::store::sel::SecurityEvent::new(
                    "governance_degraded",
                    "central_policy",
                    "degraded",
                )
                .with_source("governance")
                .with_resources(&self.url),
            );
        }
    }

    /// JSON for `governance source`.
    pub fn describe(&self) -> serde_json::Value {
        let live = self.live.read().unwrap_or_else(|p| p.into_inner());
        let cache = crate::policy_dist::read_cache(&self.cache_dir, &self.url);
        serde_json::json!({
            "url": self.url,
            "origin": self.origin,
            "on_unavailable": self.on_unavailable.as_str(),
            "refresh_secs": self.refresh_secs,
            "cache_dir": self.cache_dir.display().to_string(),
            "cached": cache.is_some(),
            "fetched_at": cache.as_ref().map(|(_, m)| m.fetched_at),
            "sha256": cache.as_ref().map(|(_, m)| m.sha256.clone()),
            "signature": live.sig.as_ref().map(|s| s.label()),
            "in_force": live.layer.is_some(),
            "degraded": live.degraded,
            "lockdown": live.error,
        })
    }
}

static BOOT: OnceLock<Governance> = OnceLock::new();

/// Process-wide governance, loaded once.
pub fn boot() -> &'static Governance {
    BOOT.get_or_init(|| {
        let g = Governance::load(&Sources::from_env());
        if let Some(d) = g.distribution() {
            d.emit_degraded();
        }
        g
    })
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
        root_surface()
    }
}

/// The surface of the run at the root of this delegation tree (what started the work), whatever
/// the depth of the session asking. A subagent spawned by a cron or task run is still unattended.
pub fn root_surface() -> String {
    SURFACE
        .try_with(|s| s.clone())
        .unwrap_or_else(|_| std::env::var("DEV_TEAM_SURFACE").unwrap_or_else(|_| "cli".into()))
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

/// Surfaces whose turns nobody watches: cron, heartbeat, task queue/runner, monitors, workflows.
pub fn is_unattended(surface: &str) -> bool {
    matches!(
        surface,
        "cron" | "heartbeat" | "taskq" | "task" | "monitor" | "workflow"
    )
}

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
    /// One row per security layer (approval mode, sandbox tier, deny rules, output redaction, SEL
    /// integrity, trust root) with its status and where the setting comes from.
    Posture {
        #[arg(long)]
        json: bool,
    },
    /// Show where the centrally distributed policy comes from (URL, cache, signature, state).
    Source,
    /// Fetch the central policy now, validate it and refresh the last-known-good cache.
    Fetch {
        /// Ignore the cache's freshness and ETag.
        #[arg(long)]
        force: bool,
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

/// The security layers in force, one row each: `{layer, status, source}`.
pub fn posture() -> Vec<serde_json::Value> {
    let g = boot();
    let eff = effective();
    let row = |layer: &str, status: String, source: &str| serde_json::json!({"layer": layer, "status": status, "source": source});
    let cfg = crate::config::Config::load().ok();
    let approval = cfg
        .as_ref()
        .map(|c| c.approval_mode.clone())
        .unwrap_or_else(|| "ask".into());
    let floor = eff.summary()["approval_min"].as_str().map(String::from);
    let user_tier = user_sandbox_tier();
    let tier = eff.sandbox_tier(user_tier);
    let deny = crate::denyrules::Settings::load();
    let disabled = if deny.all_disabled {
        "all waivable rules disabled".to_string()
    } else if deny.disabled.is_empty() {
        format!("{} rules active", crate::denyrules::CATALOG.len())
    } else {
        format!(
            "{} active, {} disabled",
            crate::denyrules::CATALOG.len() - deny.disabled.len(),
            deny.disabled.len()
        )
    };
    let sel = match crate::store::sel::Sel::default_location().verify() {
        Ok(v) => v.integrity().to_string(),
        Err(e) => format!("unverifiable ({e})"),
    };
    vec![
        row(
            "approval",
            match &floor {
                Some(f) => format!("{approval} (policy floor {f})"),
                None => approval,
            },
            if floor.is_some() { "policy" } else { "config" },
        ),
        row(
            "sandbox",
            format!("{} (backend {:?})", tier.as_str(), crate::sandbox::detect()),
            if tier != user_tier {
                "policy"
            } else {
                "config/default"
            },
        ),
        row(
            "deny_rules",
            disabled,
            if deny.disabled.is_empty() && !deny.all_disabled {
                "default"
            } else {
                "config"
            },
        ),
        row(
            "deny_override",
            if deny.no_override {
                "off".into()
            } else {
                "on".into()
            },
            if deny.no_override {
                "config"
            } else {
                "default"
            },
        ),
        row(
            "redaction",
            "always on (credentials masked in output, logs and audit)".into(),
            "built-in",
        ),
        row(
            "untrusted_content",
            "tool output marked, MCP output stripped of hidden characters".into(),
            "built-in",
        ),
        row("sel_integrity", sel, "audit"),
        row(
            "trust_root",
            format!(
                "{} tier(s){}; signature: {}",
                eff.layer_names().len(),
                if g.distribution().is_some() {
                    " + central"
                } else {
                    ""
                },
                g.signature_state()
            ),
            if g.distribution().is_some() {
                "central policy"
            } else {
                "local policy"
            },
        ),
        row(
            "lockdown",
            eff.lockdown_reason()
                .map(|r| format!("ACTIVE: {r}"))
                .unwrap_or_else(|| "off".into()),
            "governance",
        ),
    ]
}

pub fn run_cmd(cmd: GovCmd) -> Result<()> {
    match cmd {
        GovCmd::Posture { json } => {
            let rows = posture();
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for r in &rows {
                    println!(
                        "{:<16} {:<28} {}",
                        r["layer"].as_str().unwrap_or(""),
                        r["status"].as_str().unwrap_or(""),
                        r["source"].as_str().unwrap_or("")
                    );
                }
            }
        }
        GovCmd::Source => {
            let g = boot();
            match g.distribution() {
                Some(d) => println!("{}", serde_json::to_string_pretty(&d.describe())?),
                None => println!("no central policy source configured (set DEV_TEAM_POLICY_URL or [distribution] source)"),
            }
        }
        GovCmd::Fetch { force } => {
            let g = boot();
            anyhow::ensure!(
                g.distribution().is_some(),
                "no central policy source configured (set DEV_TEAM_POLICY_URL or [distribution] source)"
            );
            let fut = g.refresh_distribution(force);
            let r = match tokio::runtime::Handle::try_current() {
                Ok(h) => tokio::task::block_in_place(|| h.block_on(fut)),
                Err(_) => tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(fut),
            };
            let d = g.distribution().expect("checked");
            let row = |outcome: &str, err: &str| {
                crate::store::sel::emit(
                    crate::store::sel::SecurityEvent::new("policy_fetch", "fetch", outcome)
                        .with_source("governance")
                        .with_resources(&d.url)
                        .with_error(err),
                )
            };
            match r {
                Ok(o) => {
                    row("completed", "");
                    println!(
                        "{}",
                        match o {
                            Some(crate::policy_dist::FetchOutcome::Updated { bytes, sha256 }) =>
                                format!("updated: {bytes} bytes, sha256 {sha256}"),
                            Some(crate::policy_dist::FetchOutcome::NotModified) =>
                                "not modified".into(),
                            Some(crate::policy_dist::FetchOutcome::Fresh) =>
                                "cache is fresh (use --force to refetch)".into(),
                            None => "nothing to do".into(),
                        }
                    );
                }
                Err(e) => {
                    row("failed", &format!("{e:#}"));
                    let state = d.describe();
                    if state["in_force"] == true {
                        eprintln!("fetch failed, serving the cached policy: {e:#}");
                    } else {
                        return Err(e.context("fetch failed and no cached policy is available"));
                    }
                }
            }
        }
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
                "signature_state": g.signature_state(),
                "provenance": g.provenance(),
                "central": g.distribution().map(|d| d.describe()),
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

    // ------------------------------------------------------------ central distribution

    /// One-route HTTP mock: serves `body` (or 500 when `None`) with an ETag; counts requests.
    async fn mock_policy_server(
        body: Arc<std::sync::Mutex<Option<String>>>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/policy.toml", l.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                h2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let b = body.lock().unwrap().clone();
                let resp = match b {
                    Some(b) if req.contains("if-none-match: \"v1\"") => {
                        let _ = b;
                        "HTTP/1.1 304 Not Modified\r\nconnection: close\r\n\r\n".to_string()
                    }
                    Some(b) => format!(
                        "HTTP/1.1 200 OK\r\netag: \"v1\"\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}",
                        b.len()
                    ),
                    None => "HTTP/1.1 500 Oops\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (url, hits)
    }

    fn dist_src(fx: &Fx, url: &str) -> Sources {
        let mut s = fx.src();
        s.policy_url = Some(url.to_string());
        s.cache_dir = Some(fx.d.path().join("policy-cache"));
        s.trust = Some(Default::default());
        s
    }

    #[tokio::test]
    async fn central_policy_fetch_cache_failclosed_and_tighten_only() {
        let fx = Fx::new();
        let body = Arc::new(std::sync::Mutex::new(Some(
            "[commands]\ndeny=[\"npm publish*\"]\n".to_string(),
        )));
        let (url, hits) = mock_policy_server(body.clone()).await;
        let mut src = dist_src(&fx, &url);
        src.home = Some(fx.file("home.toml", "[commands]\ndeny=[\"rm -rf*\"]\n"));
        let g = Governance::load(&src);
        // Nothing cached yet and fail_closed (default): lockdown, naming the fix.
        let e = g.effective_for("cli", None);
        assert!(e.lockdown_reason().unwrap().contains("governance fetch"));
        assert!(g.refresh_distribution(false).await.unwrap().is_some());
        let e = g.effective_for("cli", None);
        assert!(e.lockdown_reason().is_none());
        assert_eq!(e.layer_names()[0], "policy(central)");
        // Central + local deny both apply (intersection).
        assert!(e.deny_command("npm publish x").is_some());
        assert!(e.deny_command("rm -rf /tmp/x").is_some());
        // The cache is written, and survives a reload with the server down.
        assert!(fx.d.path().join("policy-cache/policy.toml").exists());
        *body.lock().unwrap() = None;
        let g2 = Governance::load(&src);
        assert!(g2
            .effective_for("cli", None)
            .deny_command("npm publish x")
            .is_some());
        // Server failure with a cache: error returned, cache keeps serving.
        assert!(g2.refresh_distribution(true).await.is_err());
        assert!(g2.effective_for("cli", None).lockdown_reason().is_none());
        // Fresh cache short-circuits without a request; force refetches.
        let n = hits.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            g2.refresh_distribution(false).await.unwrap(),
            Some(crate::policy_dist::FetchOutcome::Fresh)
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), n);
        // The cache dir is protected from the agent.
        assert!(g
            .effective_for("cli", None)
            .protected_paths()
            .iter()
            .any(|p| p.ends_with("policy-cache")));
        let src_json = g2.distribution().unwrap().describe();
        assert_eq!(src_json["in_force"], true);
        assert_eq!(src_json["on_unavailable"], "fail_closed");
    }

    #[tokio::test]
    async fn central_policy_invalid_document_never_replaces_the_cache() {
        let fx = Fx::new();
        let body = Arc::new(std::sync::Mutex::new(Some(
            "[commands]\ndeny=[\"a*\"]\n".into(),
        )));
        let (url, _h) = mock_policy_server(body.clone()).await;
        let g = Governance::load(&dist_src(&fx, &url));
        g.refresh_distribution(true).await.unwrap();
        *body.lock().unwrap() = Some("nonsense = [".into());
        assert!(g.refresh_distribution(true).await.is_err());
        let e = g.effective_for("cli", None);
        assert!(e.lockdown_reason().is_none());
        assert!(e.deny_command("a b").is_some());
        // an unknown key is rejected too
        *body.lock().unwrap() = Some("loosen = true".into());
        assert!(g.refresh_distribution(true).await.is_err());
    }

    #[tokio::test]
    async fn central_policy_degrade_runs_without_the_ceiling_when_unreachable() {
        let fx = Fx::new();
        let body = Arc::new(std::sync::Mutex::new(None));
        let (url, _h) = mock_policy_server(body).await;
        let mut src = dist_src(&fx, &url);
        src.home = Some(fx.file(
            "home.toml",
            "[distribution]\non_unavailable=\"degrade\"\n[commands]\ndeny=[\"zz*\"]\n",
        ));
        let g = Governance::load(&src);
        assert!(g.refresh_distribution(true).await.is_err());
        let e = g.effective_for("cli", None);
        assert!(e.lockdown_reason().is_none());
        assert!(
            e.deny_command("zz top").is_some(),
            "local tiers still apply"
        );
        assert!(g.distribution().unwrap().is_degraded());
        // A bad value is a lockdown, not a silent default.
        let mut bad = dist_src(&fx, &url);
        bad.home = Some(fx.file("bad.toml", "[distribution]\non_unavailable=\"yolo\"\n"));
        assert!(Governance::load(&bad).error().is_some());
    }

    #[tokio::test]
    async fn require_policy_signature_rejects_unsigned_central_document() {
        let fx = Fx::new();
        let signed = |secret: &str| {
            let body = "[commands]\ndeny=[\"q*\"]\n[identity]\nissuer=\"acme\"\n";
            let sig = crate::policy_dist::hmac_signature(secret, body).unwrap();
            format!("{body}signature=\"{sig}\"\n")
        };
        let body = Arc::new(std::sync::Mutex::new(Some(
            "[commands]\ndeny=[\"q*\"]\n".to_string(),
        )));
        let (url, _h) = mock_policy_server(body.clone()).await;
        let mut src = dist_src(&fx, &url);
        src.require_signature = true;
        src.trust = Some(
            crate::policy_dist::TrustFile::parse("[issuers.acme]\nhmac_secret=\"k\"\n").unwrap(),
        );
        let g = Governance::load(&src);
        assert!(
            g.refresh_distribution(true).await.is_err(),
            "unsigned refused"
        );
        assert!(g.effective_for("cli", None).lockdown_reason().is_some());
        *body.lock().unwrap() = Some(signed("wrong"));
        assert!(
            g.refresh_distribution(true).await.is_err(),
            "bad signature refused"
        );
        *body.lock().unwrap() = Some(signed("k"));
        g.refresh_distribution(true).await.unwrap();
        assert!(g.effective_for("cli", None).lockdown_reason().is_none());
        assert!(g.signature_state().contains("verified"));
        assert!(!g.signature_state().contains("UNVERIFIED"));
    }

    #[test]
    fn local_policy_signature_states_and_requirement() {
        let fx = Fx::new();
        let body = "[commands]\ndeny=[\"w*\"]\n[identity]\nissuer=\"acme\"\n";
        let sig = crate::policy_dist::hmac_signature("k", body).unwrap();
        let signed = format!("{body}signature=\"{sig}\"\n");
        let trust =
            crate::policy_dist::TrustFile::parse("[issuers.acme]\nhmac_secret=\"k\"\n").unwrap();
        let mut src = fx.src();
        src.trust = Some(trust.clone());
        src.home = Some(fx.file("signed.toml", &signed));
        let g = Governance::load(&src);
        assert!(g.error().is_none());
        assert!(g.signature_state().contains("verified"));
        // signed but no trust key
        let mut s2 = src.clone();
        s2.trust = Some(Default::default());
        let g2 = Governance::load(&s2);
        assert!(g2.error().is_none());
        assert!(g2.signature_state().contains("UNVERIFIED"));
        // tampered with a key present: lockdown
        let mut s3 = src.clone();
        s3.home = Some(fx.file("t.toml", &signed.replace("w*", "x*")));
        assert!(Governance::load(&s3).error().is_some());
        // require: unsigned refused, unverified refused
        let mut s4 = src.clone();
        s4.require_signature = true;
        s4.home = Some(fx.file("u.toml", "[commands]\ndeny=[\"w*\"]\n"));
        assert!(Governance::load(&s4)
            .error()
            .unwrap()
            .contains("require_policy_signature"));
        let mut s5 = s2.clone();
        s5.require_signature = true;
        assert!(Governance::load(&s5).error().is_some());
        let mut s6 = src.clone();
        s6.require_signature = true;
        assert!(Governance::load(&s6).error().is_none());
    }

    #[test]
    fn memory_writes_and_registry_hosts_are_policy_scopes() {
        let fx = Fx::new();
        let mut src = fx.src();
        src.home = Some(fx.file(
            "p.toml",
            "[memory_writes]\nenabled=false\n[external_access]\nregistry_hosts=[\"*.corp.example\"]\n",
        ));
        let g = Governance::load(&src);
        let e = g.effective_for("cli", None);
        assert!(e.permits_feature("memory_writes").is_err());
        assert!(e.permits_feature("messaging").is_ok());
        assert!(e.check_registry_host("skills.corp.example").is_ok());
        assert!(e.check_registry_host("evil.example").is_err());
    }
}
