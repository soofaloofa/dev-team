//! Enforcement of the agent-spec tool fields (`tools`, `allowedTools`/`autoApprove`,
//! `disabledTools`/`excludedTools`, `toolsSettings`, `hooks`, `memoryMode`) for the in-process
//! agent loop. The model-visible spec list and host dispatch are both filtered, so a tool the
//! agent does not hold cannot be called by name either.
//!
//! Pattern vocabulary (one list for `tools`, `disabledTools` and `allowedTools`):
//! `*` everything, `@builtin` the built-in file/shell tools, `@crew` the dev-team crew tools,
//! `@server` / `@server/tool` an MCP server or one of its tools, exact tool names, globs
//! (`cron_*`, `mcp__gh__*`) and the kiro-cli spellings (`read`, `write`, `shell`, `fs_read`,
//! `fs_write`, `execute_bash`, `web_fetch`).
use crate::agents::AgentConfig;
use crate::hooks::Hook;
use crate::tools::gate::GateRules;
use crate::tools::{Approver, ToolHost, ToolOutput};
use crate::types::ToolSpec;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

pub const BUILTIN: &[&str] = &[
    "bash",
    "read_file",
    "write_file",
    "edit_file",
    "grep",
    "glob",
    "list_dir",
];

/// Tools that touch long-term memory; withheld in `incognito` memory mode.
const MEMORY_TOOLS: &[&str] = &[
    "remember",
    "learn",
    "memory_recall",
    "memory_list",
    "learn_list",
    "learn_update",
    "learn_remove",
    "knowledge_search",
];

fn kiro_alias(p: &str) -> Option<&'static [&'static str]> {
    Some(match p {
        "read" | "fs_read" => &["read_file", "list_dir", "glob", "grep"],
        "write" | "fs_write" => &["write_file", "edit_file"],
        "shell" | "execute_bash" | "execute_cmd" => &["bash"],
        "web_fetch" | "webfetch" => &["web_fetch"],
        "web_search" | "websearch" => &["web_search"],
        _ => return None,
    })
}

fn glob(pat: &str, s: &str) -> bool {
    globset::Glob::new(pat)
        .map(|g| g.compile_matcher().is_match(s))
        .unwrap_or(false)
}

fn mcp_parts(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix("mcp__")?.split_once("__")
}

/// Does `pattern` select the tool called `name`?
pub fn pattern_matches(pattern: &str, name: &str) -> bool {
    let p = pattern.trim();
    if p.is_empty() {
        return false;
    }
    if p == "*" {
        return true;
    }
    let mcp = mcp_parts(name);
    if let Some(r) = p.strip_prefix('@') {
        return match r {
            "builtin" => BUILTIN.contains(&name),
            "crew" | "dev-team" => mcp.is_none() && !BUILTIN.contains(&name),
            _ => match mcp {
                Some((server, tool)) => {
                    r == server
                        || r == format!("{server}/{tool}")
                        || glob(r, &format!("{server}/{tool}"))
                }
                None => false,
            },
        };
    }
    if p == name || glob(p, name) {
        return true;
    }
    kiro_alias(p).is_some_and(|names| names.contains(&name))
}

fn any(list: &[String], name: &str) -> bool {
    list.iter().any(|p| pattern_matches(p, name))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolFilter {
    /// `None` = unspecified (everything); `Some(vec![])` = no tools at all.
    pub tools: Option<Vec<String>>,
    pub disabled: Vec<String>,
    pub incognito: bool,
    /// Spawn `shadow` memory: reads work, writes (remember/learn*) are withheld.
    pub shadow: bool,
}

impl ToolFilter {
    /// The agent's filter plus what the session's spawn options add (shadow memory).
    pub fn for_session(a: &AgentConfig, session_id: &str) -> Option<Self> {
        let shadow = crate::spawn_opts::overrides_for(session_id).is_some_and(|o| o.shadow_memory);
        let mut f = Self::from_agent(a).unwrap_or_default();
        f.shadow = shadow;
        (f.tools.is_some() || !f.disabled.is_empty() || f.incognito || f.shadow).then_some(f)
    }

    /// `None` when the agent restricts nothing.
    pub fn from_agent(a: &AgentConfig) -> Option<Self> {
        let f = Self {
            tools: a.tools.clone(),
            disabled: a.disabled_tools.clone().unwrap_or_default(),
            incognito: a
                .memory_mode
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("incognito")),
            shadow: false,
        };
        (f.tools.is_some() || !f.disabled.is_empty() || f.incognito).then_some(f)
    }

    pub fn allows(&self, name: &str) -> bool {
        if self.incognito && MEMORY_TOOLS.contains(&name) {
            return false;
        }
        if self.shadow && matches!(name, "remember" | "learn" | "learn_update" | "learn_remove") {
            return false;
        }
        if any(&self.disabled, name) {
            return false;
        }
        match &self.tools {
            None => true,
            Some(l) => any(l, name),
        }
    }
}

/// A `ToolHost` that shows and runs only the tools the agent spec allows.
pub struct FilteredTools {
    inner: Arc<dyn ToolHost>,
    filter: ToolFilter,
}

impl FilteredTools {
    pub fn new(inner: Arc<dyn ToolHost>, filter: ToolFilter) -> Self {
        Self { inner, filter }
    }
}

#[async_trait]
impl ToolHost for FilteredTools {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner
            .specs()
            .into_iter()
            .filter(|s| self.filter.allows(&s.name))
            .collect()
    }
    async fn execute(&self, name: &str, input: Value) -> ToolOutput {
        if !self.filter.allows(name) {
            return ToolOutput::err(format!(
                "Tool `{name}` is not available to this agent (its spec excludes it)."
            ));
        }
        self.inner.execute(name, input).await
    }
}

/// Approver that pre-approves tools the agent lists in `allowedTools` / `autoApprove`. It is only
/// consulted for `Ask` decisions, so deny rules and the governance ceiling still win.
pub struct PreApprover {
    inner: Arc<dyn Approver>,
    allowed: Vec<String>,
}

impl PreApprover {
    /// Wrap `inner` unless the agent pre-approves nothing, or governance forbids lifting the
    /// approval requirement (`clamp_mode(Auto)` is stricter than `Auto`).
    pub fn wrap(
        inner: Arc<dyn Approver>,
        agent: &AgentConfig,
        ceiling_allows_auto: bool,
    ) -> Arc<dyn Approver> {
        match &agent.allowed_tools {
            Some(l) if !l.is_empty() && ceiling_allows_auto => Arc::new(Self {
                inner,
                allowed: l.clone(),
            }),
            _ => inner,
        }
    }
}

#[async_trait]
impl Approver for PreApprover {
    async fn approve(&self, tool: &str, input: &Value, reason: &str) -> bool {
        any(&self.allowed, tool) || self.inner.approve(tool, input, reason).await
    }
}

/// `toolsSettings` -> extra gate allow rules (`allowedCommands` for the shell tool,
/// `allowedPaths` for read/write tools). Deny rules and the ceiling still apply.
pub fn gate_rules(a: &AgentConfig) -> GateRules {
    let mut r = GateRules::default();
    let Some(Value::Object(m)) = &a.tools_settings else {
        return r;
    };
    let strs = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    for (tool, cfg) in m {
        match tool.as_str() {
            "shell" | "execute_bash" | "execute_cmd" | "bash" => {
                r.allow_commands.extend(strs(cfg.get("allowedCommands")));
            }
            "read" | "fs_read" | "write" | "fs_write" | "read_file" | "write_file" => {
                r.allow_paths.extend(strs(cfg.get("allowedPaths")));
            }
            _ => {}
        }
    }
    r
}

fn pascal(event: &str) -> Option<&'static str> {
    Some(match event.to_ascii_lowercase().as_str() {
        "agentspawn" => "AgentSpawn",
        "userpromptsubmit" => "UserPromptSubmit",
        "pretooluse" => "PreToolUse",
        "posttooluse" => "PostToolUse",
        "stop" => "Stop",
        _ => return None,
    })
}

fn tool_matcher(m: &str) -> String {
    match kiro_alias(m) {
        Some(names) => names.join("|"),
        None => m.to_string(),
    }
}

/// The agent's `hooks` object (`agentSpawn` / `preToolUse` / `postToolUse` / `userPromptSubmit` /
/// `stop`, each a list of `{command, matcher?, timeout?|timeout_ms?}`) as runnable hooks.
pub fn agent_hooks(a: &AgentConfig) -> Vec<Hook> {
    let Some(Value::Object(m)) = &a.hooks else {
        return vec![];
    };
    let mut out = vec![];
    for (ev, list) in m {
        let (Some(event), Some(items)) = (pascal(ev), list.as_array()) else {
            continue;
        };
        for (i, item) in items.iter().enumerate() {
            let Some(cmd) = item.get("command").and_then(Value::as_str) else {
                continue;
            };
            let timeout = item.get("timeout").and_then(Value::as_u64).or_else(|| {
                item.get("timeout_ms")
                    .and_then(Value::as_u64)
                    .map(|ms| ms.div_ceil(1000))
            });
            let matcher = item
                .get("matcher")
                .and_then(Value::as_str)
                .map(|m| {
                    if matches!(event, "PreToolUse" | "PostToolUse") {
                        tool_matcher(m)
                    } else {
                        m.to_string()
                    }
                })
                .unwrap_or_default();
            out.push(Hook {
                name: format!("agent:{}:{event}:{i}", a.name),
                event: event.into(),
                matcher,
                matcher_mode: String::new(),
                command: cmd.into(),
                timeout,
                enabled: true,
            });
        }
    }
    out
}

/// Global hooks plus the agent's own.
pub fn merged_hooks(a: &AgentConfig) -> Vec<Hook> {
    let mut v = crate::hooks::load();
    v.extend(agent_hooks(a));
    v
}

/// Skill names an agent's `resources` select via `skill://` references: `skill://name`, a glob
/// (`skill://review-*`) or `skill://*`. `None` when no skill resource is present.
pub fn skill_resource_patterns(a: &AgentConfig) -> Option<Vec<String>> {
    let pats: Vec<String> = a
        .resources
        .iter()
        .flatten()
        .filter_map(|r| r.trim().strip_prefix("skill://"))
        .map(|p| {
            // `skill://~/.dev-team/skills/<name>/SKILL.md`-style paths reduce to the skill name.
            let p = p.trim_end_matches("/SKILL.md").trim_end_matches('/');
            p.rsplit('/').next().unwrap_or(p).to_string()
        })
        .filter(|p| !p.is_empty())
        .collect();
    (!pats.is_empty()).then_some(pats)
}

/// Restrict `skills` to what the agent's `skills` allow-list and `skill://` resources select.
pub fn select_skills(
    a: &AgentConfig,
    skills: Vec<crate::agents::Skill>,
) -> Vec<crate::agents::Skill> {
    let skills = crate::agents::skills_for(a, skills);
    match skill_resource_patterns(a) {
        Some(p) => skills
            .into_iter()
            .filter(|s| {
                p.iter()
                    .any(|x| x == "*" || x == &s.name || glob(x, &s.name))
            })
            .collect(),
        None => skills,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::builtin::{AutoDeny, ExtraTool, LocalTools};
    use crate::tools::gate::{Gate, Mode};
    use serde_json::json;

    fn agent(f: impl FnOnce(&mut AgentConfig)) -> AgentConfig {
        let mut a = AgentConfig {
            name: "t".into(),
            ..Default::default()
        };
        f(&mut a);
        a
    }

    #[test]
    fn patterns() {
        assert!(pattern_matches("*", "bash"));
        assert!(pattern_matches("@builtin", "bash") && !pattern_matches("@builtin", "remember"));
        assert!(pattern_matches("@crew", "remember") && !pattern_matches("@crew", "bash"));
        assert!(!pattern_matches("@crew", "mcp__gh__x"));
        assert!(pattern_matches("@gh", "mcp__gh__list") && !pattern_matches("@gh", "mcp__x__list"));
        assert!(
            pattern_matches("@gh/list", "mcp__gh__list")
                && !pattern_matches("@gh/list", "mcp__gh__del")
        );
        assert!(
            pattern_matches("cron_*", "cron_add") && !pattern_matches("cron_*", "monitor_list")
        );
        assert!(pattern_matches("read", "read_file") && pattern_matches("read", "grep"));
        assert!(pattern_matches("shell", "bash") && pattern_matches("fs_write", "edit_file"));
        assert!(!pattern_matches("", "bash"));
    }

    #[test]
    fn filter_semantics() {
        assert!(ToolFilter::from_agent(&agent(|_| {})).is_none());
        let none = ToolFilter::from_agent(&agent(|a| a.tools = Some(vec![]))).unwrap();
        assert!(
            !none.allows("bash") && !none.allows("remember"),
            "empty tools = no tools"
        );
        let some = ToolFilter::from_agent(&agent(|a| {
            a.tools = Some(vec!["@builtin".into()]);
            a.disabled_tools = Some(vec!["bash".into()]);
        }))
        .unwrap();
        assert!(some.allows("read_file") && !some.allows("bash") && !some.allows("remember"));
        let inc =
            ToolFilter::from_agent(&agent(|a| a.memory_mode = Some("incognito".into()))).unwrap();
        assert!(!inc.allows("remember") && !inc.allows("memory_recall") && inc.allows("bash"));
    }

    #[test]
    fn shadow_memory_blocks_writes_only() {
        crate::spawn_opts::set_overrides(
            "shadow-sess",
            crate::spawn_opts::SessionOverrides {
                shadow_memory: true,
                ..Default::default()
            },
        );
        let f = ToolFilter::for_session(&agent(|_| {}), "shadow-sess").unwrap();
        assert!(
            !f.allows("remember")
                && !f.allows("learn")
                && f.allows("memory_recall")
                && f.allows("bash")
        );
        crate::spawn_opts::clear_overrides("shadow-sess");
        assert!(ToolFilter::for_session(&agent(|_| {}), "shadow-sess").is_none());
    }

    #[test]
    fn spec_fields_parse_from_kiro_json_spellings() {
        let a: AgentConfig = serde_json::from_value(json!({
            "name":"k","tools":["read"],"allowedTools":["read"],"excludedTools":["grep"],
            "toolsSettings":{"execute_bash":{"allowedCommands":["git status"]}},
            "welcomeMessage":"hi","memoryMode":"incognito"
        }))
        .unwrap();
        assert_eq!(a.disabled_tools, Some(vec!["grep".into()]));
        assert_eq!(a.welcome_message.as_deref(), Some("hi"));
        assert_eq!(
            gate_rules(&a).allow_commands,
            vec!["git status".to_string()]
        );
        let f = ToolFilter::from_agent(&a).unwrap();
        assert!(f.allows("read_file") && !f.allows("grep"));
    }

    struct Yes;
    #[async_trait]
    impl Approver for Yes {
        async fn approve(&self, _: &str, _: &Value, _: &str) -> bool {
            true
        }
    }

    struct Fx {
        _d: tempfile::TempDir,
        host: Arc<dyn ToolHost>,
    }

    fn host(a: &AgentConfig, mode: Mode, approver: Arc<dyn Approver>) -> Fx {
        let d = tempfile::tempdir().unwrap();
        let cwd = d.path().canonicalize().unwrap();
        let gate = Gate::new(mode, &cwd)
            .with_audit_path(cwd.join("audit.jsonl"))
            .with_rules(&gate_rules(a))
            .unwrap();
        let approver = PreApprover::wrap(approver, a, true);
        let extra: Vec<Arc<dyn ExtraTool>> = vec![];
        let lt: Arc<dyn ToolHost> = Arc::new(LocalTools::new(cwd, Arc::new(gate), approver, extra));
        let host = match ToolFilter::from_agent(a) {
            Some(f) => Arc::new(FilteredTools::new(lt, f)) as Arc<dyn ToolHost>,
            None => lt,
        };
        Fx { _d: d, host }
    }

    #[tokio::test]
    async fn empty_tools_array_mounts_nothing_and_blocks_dispatch() {
        let a = agent(|a| a.tools = Some(vec![]));
        let fx = host(&a, Mode::Auto, Arc::new(AutoDeny));
        assert!(fx.host.specs().is_empty());
        let o = fx.host.execute("bash", json!({"command":"echo hi"})).await;
        assert!(
            o.is_error && o.content.contains("not available"),
            "{}",
            o.content
        );
    }

    #[tokio::test]
    async fn excluded_tools_are_subtracted_from_specs_and_dispatch() {
        let a = agent(|a| a.disabled_tools = Some(vec!["bash".into(), "write_*".into()]));
        let fx = host(&a, Mode::Auto, Arc::new(AutoDeny));
        let names: Vec<String> = fx.host.specs().into_iter().map(|s| s.name).collect();
        assert!(names.contains(&"read_file".into()));
        assert!(!names.contains(&"bash".into()) && !names.contains(&"write_file".into()));
        assert!(
            fx.host
                .execute("bash", json!({"command":"true"}))
                .await
                .is_error
        );
    }

    #[tokio::test]
    async fn allowed_tools_pre_approve_in_ask_mode_but_only_those() {
        // Without allowedTools the AutoDeny approver blocks a write in ask mode.
        let plain = host(&agent(|_| {}), Mode::Ask, Arc::new(AutoDeny));
        let o = plain
            .host
            .execute("write_file", json!({"path":"a.txt","content":"x"}))
            .await;
        assert!(
            o.is_error && o.content.contains("Not approved"),
            "{}",
            o.content
        );
        // With allowedTools: write is pre-approved, bash is not.
        let a = agent(|a| a.allowed_tools = Some(vec!["write_file".into()]));
        let fx = host(&a, Mode::Ask, Arc::new(AutoDeny));
        let o = fx
            .host
            .execute("write_file", json!({"path":"a.txt","content":"x"}))
            .await;
        assert!(!o.is_error, "{}", o.content);
        let o = fx.host.execute("bash", json!({"command":"touch zz"})).await;
        assert!(
            o.is_error && o.content.contains("Not approved"),
            "{}",
            o.content
        );
    }

    #[tokio::test]
    async fn allowed_tools_never_override_deny_rules() {
        let a = agent(|a| a.allowed_tools = Some(vec!["*".into()]));
        let fx = host(&a, Mode::Ask, Arc::new(AutoDeny));
        let o = fx.host.execute("bash", json!({"command":"rm -rf /"})).await;
        assert!(o.is_error && o.content.contains("Denied"), "{}", o.content);
    }

    #[tokio::test]
    async fn governance_ceiling_blocks_pre_approval() {
        let a = agent(|a| a.allowed_tools = Some(vec!["*".into()]));
        // The ceiling forbids lifting `ask`: the wrapper is not installed.
        let ap = PreApprover::wrap(Arc::new(AutoDeny), &a, false);
        assert!(!ap.approve("bash", &json!({}), "x").await);
        let ap = PreApprover::wrap(Arc::new(AutoDeny), &a, true);
        assert!(ap.approve("bash", &json!({}), "x").await);
        let _ = Yes;
    }

    #[tokio::test]
    async fn tools_settings_allowed_commands_skip_the_prompt() {
        let a = agent(|a| {
            a.tools_settings = Some(json!({"execute_bash":{"allowedCommands":["echo *"]}}))
        });
        let fx = host(&a, Mode::Ask, Arc::new(AutoDeny));
        let o = fx.host.execute("bash", json!({"command":"echo ok"})).await;
        assert!(!o.is_error, "{}", o.content);
        let o = fx.host.execute("bash", json!({"command":"touch q"})).await;
        assert!(o.is_error, "other commands still need approval");
    }

    #[test]
    fn agent_hooks_convert_kiro_events() {
        let a = agent(|a| {
            a.hooks = Some(json!({
                "agentSpawn":[{"command":"git status"}],
                "preToolUse":[{"matcher":"fs_write","command":"check.sh","timeout_ms":2500}],
                "stop":[{"command":"echo done"}],
                "bogusEvent":[{"command":"x"}]
            }))
        });
        let h = agent_hooks(&a);
        assert_eq!(h.len(), 3);
        let pre = h.iter().find(|h| h.event == "PreToolUse").unwrap();
        assert_eq!(
            (pre.matcher.as_str(), pre.timeout),
            ("write_file|edit_file", Some(3))
        );
        assert!(crate::hooks::matches(pre, "edit_file") && !crate::hooks::matches(pre, "bash"));
        assert!(h
            .iter()
            .any(|h| h.event == "AgentSpawn" && h.command == "git status"));
        assert!(h.iter().any(|h| h.event == "Stop"));
        assert!(merged_hooks(&a).len() >= 3);
    }

    #[test]
    fn skill_resources_map_skills_to_agent() {
        let sk = |n: &str| crate::agents::Skill {
            name: n.into(),
            description: String::new(),
            path: n.into(),
        };
        let all = vec![sk("review-pr"), sk("review-api"), sk("deploy")];
        let a = agent(|a| {
            a.resources = Some(vec!["skill://review-*".into(), "file://README.md".into()])
        });
        let names: Vec<_> = select_skills(&a, all.clone())
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, vec!["review-pr", "review-api"]);
        let a = agent(|a| a.resources = Some(vec!["skill://deploy/SKILL.md".into()]));
        assert_eq!(select_skills(&a, all.clone()).len(), 1);
        let a = agent(|_| {});
        assert_eq!(select_skills(&a, all).len(), 3);
    }
}
