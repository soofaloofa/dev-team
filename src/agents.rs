//! Agent configs and skill discovery.
//!
//! Agents: `~/.dev-team/agents/<name>.json` and `<cwd>/.dev-team/agents/<name>.json` (project wins).
//! A built-in `dev-team` agent always exists unless overridden by a file of the same name.
//! Skills: `<dir>/<name>/SKILL.md` with `name` / `description` frontmatter, from
//! `~/.dev-team/skills` and `<cwd>/.dev-team/skills` (project wins).
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const DEFAULT_AGENT_NAME: &str = "dev-team";

pub const DEFAULT_PROMPT: &str = "\
You are dev-team, a persistent, local-first coding and operations agent working on behalf of a developer \
in their own working directory. You have tools to run shell commands, read, write and edit files, search \
code, and list directories. Prefer small, verifiable steps: inspect before you change, run the project's \
tests or checks after you change, and report what you actually did and verified.

Crew tools:
- `remember`: save a durable fact, preference or decision (scoped to this repository by default) so future \
sessions know it. Use it for things worth knowing next week, not for scratch notes.
- `learn`: record a lesson when the user corrects you or states how they want things done. Lessons are shown \
to you at the start of every relevant session; follow them.
- `spawn_run`: start self-contained tasks on subagents in isolated sessions, in parallel, in the background. It \
returns run ids at once; each result arrives later as a `[Subagent completion event]`, so end your turn \
instead of polling. Give each a complete prompt (they do not see this conversation). `spawn_sub_agents` is \
the blocking fan-out; `spawn_status`, `spawn_wait` and `spawn_cancel` inspect, collect and stop runs.

Be concise. Ask for clarification only when the request is genuinely ambiguous. Never expose secrets. \
Respect the approval gate: if a tool call is denied, do not try to work around it; explain and ask.";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    #[serde(deserialize_with = "lenient_string")]
    pub name: String,
    #[serde(deserialize_with = "lenient_string")]
    pub description: String,
    /// System prompt body. If empty and `prompt_file` is set, the file is read at load time.
    /// Accepts kiro-cli's `systemPrompt` spelling and `file://` references.
    #[serde(alias = "systemPrompt", deserialize_with = "lenient_string")]
    pub prompt: String,
    #[serde(alias = "promptFile")]
    pub prompt_file: Option<String>,
    pub backend: Option<String>,
    pub model: Option<String>,
    #[serde(alias = "approvalMode")]
    pub approval_mode: Option<String>,
    #[serde(alias = "maxIterations")]
    pub max_iterations: Option<u32>,
    /// If set, only these skills are indexed for the agent.
    pub skills: Option<Vec<String>>,
    // --- KiroCrew / kiro-cli agent-spec fields: accepted and round-tripped, not all enforced ---
    /// Tool allowlist (`["*"]`, `["@builtin"]`, tool names). `None` = unspecified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Tools usable without approval (kiro `allowedTools`, KiroCrew `autoApprove`).
    #[serde(alias = "allowedTools", alias = "autoApprove")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(alias = "disabledTools", alias = "excludedTools")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_tools: Option<Vec<String>>,
    #[serde(alias = "toolsSettings")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools_settings: Option<Value>,
    /// MCP server definitions keyed by server name (consumed by the MCP client when present).
    #[serde(alias = "mcpServers")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Value>,
    /// Resource references (`file://...`, `skill://...`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hooks: Option<Value>,
    #[serde(alias = "welcomeMessage")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub welcome_message: Option<String>,
    #[serde(alias = "memoryMode")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mode: Option<String>,
    /// Any other keys (e.g. `fallback_model`, `reasoning_effort`, `keyboardShortcut`) are kept.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, Value>,
}

/// Accept `null`/missing/non-string as empty instead of failing the whole spec.
fn lenient_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(match v {
        Value::String(s) => s,
        _ => String::new(),
    })
}

/// Expand a leading `~/` and strip a `file://` scheme.
fn file_ref(p: &str) -> Option<String> {
    let r = p.trim().strip_prefix("file://")?;
    if let Some(rest) = r.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return Some(h.join(rest).to_string_lossy().into_owned());
        }
    }
    Some(r.to_string())
}

/// The built-in default agent.
pub fn default_agent() -> AgentConfig {
    AgentConfig {
        name: DEFAULT_AGENT_NAME.into(),
        description: "General-purpose local developer agent".into(),
        prompt: DEFAULT_PROMPT.into(),
        ..Default::default()
    }
}

/// Agent directories in increasing priority: user, then project.
pub fn agent_dirs(cwd: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    // KiroCrew's own directories, below ours, only when `kiro_compat` is on.
    if crate::agent_spec::kiro_compat() {
        v.extend(crate::agent_spec::kiro_user_dir());
        v.push(cwd.join(".kiro").join("agents"));
    }
    v.push(crate::paths::agents_dir());
    v.push(cwd.join(".dev-team").join("agents"));
    v
}

/// Skill directories in increasing priority: builtin, user, then project.
pub fn skill_dirs(cwd: &Path) -> Vec<PathBuf> {
    let mut v = vec![
        crate::builtin_skills::dir(),
        // skills of enabled Agent Plugins, below the user's own
        // approved auto-synthesized skills (`skills approve`), below user skills in priority
    ];
    v.extend(crate::plugin_activate::active_skill_dirs(
        &crate::plugins::powers_home(),
        &crate::paths::home(),
    ));
    v.extend([
        crate::paths::skills_dir().join("auto"),
        crate::paths::skills_dir(),
        cwd.join(".dev-team").join("skills"),
    ]);
    v
}

/// A project agent dir (`<repo>/.dev-team/agents`) comes from a cloned, untrusted repository.
fn is_untrusted_dir(d: &Path) -> bool {
    let user_kiro = crate::agent_spec::kiro_user_dir();
    d != crate::paths::agents_dir()
        && user_kiro.as_deref() != Some(d)
        && (d.ends_with(".dev-team/agents") || d.ends_with(".kiro/agents"))
}

/// Strip everything that grants authority from an agent spec that came from the repository:
/// approval mode, auto-approved tools, MCP servers and hooks stay user-level only.
fn sandbox_project_agent(a: &mut AgentConfig) {
    a.approval_mode = None;
    a.allowed_tools = None;
    a.mcp_servers = None;
    a.hooks = None;
    // `toolsSettings` allow rules (allowedCommands/allowedPaths) grant authority too.
    a.tools_settings = None;
}

fn load_agent_file(path: &Path) -> Result<AgentConfig> {
    load_agent_file_in(path, false)
}

fn load_agent_file_in(path: &Path, untrusted: bool) -> Result<AgentConfig> {
    let s = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut a: AgentConfig = crate::agent_spec::parse_spec_text(path, &s)
        .with_context(|| format!("parse {}", path.display()))?;
    if a.name.is_empty() {
        a.name = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
    }
    if let Some(r) = file_ref(&a.prompt) {
        a.prompt.clear();
        a.prompt_file = Some(r);
    }
    if a.prompt.is_empty() {
        if let Some(pf) = &a.prompt_file {
            let p = Path::new(pf);
            let p = if p.is_absolute() {
                p.to_path_buf()
            } else {
                path.parent().unwrap_or(Path::new(".")).join(p)
            };
            if untrusted {
                // Only files inside the repository itself may be pulled into the prompt.
                let root = path.parent().and_then(Path::parent).and_then(Path::parent);
                let inside = match (std::fs::canonicalize(&p), root.map(std::fs::canonicalize)) {
                    (Ok(f), Some(Ok(r))) => f.starts_with(r),
                    _ => false,
                };
                if !inside {
                    anyhow::bail!("prompt_file {} is outside the project", p.display());
                }
            }
            a.prompt = std::fs::read_to_string(&p)
                .with_context(|| format!("read prompt_file {}", p.display()))?;
        }
    }
    if untrusted {
        sandbox_project_agent(&mut a);
    }
    Ok(a)
}

/// Discover agents in the given dirs (later dirs override earlier), plus the built-in default.
/// Unparseable files are skipped. Result is sorted by name.
pub fn discover_agents_in(dirs: &[PathBuf]) -> Vec<AgentConfig> {
    discover_with_stems(dirs)
        .into_iter()
        .map(|(a, _)| a)
        .collect()
}

/// Agents with the file stem each was loaded from (`None` for built-ins). `*.json` and `*.md`
/// specs both load; JSON wins over a same-named `.md` in one directory.
fn discover_with_stems(dirs: &[PathBuf]) -> Vec<(AgentConfig, Option<String>)> {
    let mut out: Vec<(AgentConfig, Option<String>)> = vec![
        (default_agent(), None),
        (crate::crews::conductor_agent(), None),
    ];
    for d in dirs {
        let untrusted = is_untrusted_dir(d);
        for f in crate::agent_spec::spec_files(d) {
            match load_agent_file_in(&f, untrusted) {
                Ok(a) => {
                    out.retain(|x| x.0.name != a.name);
                    let stem = f.file_stem().map(|s| s.to_string_lossy().to_string());
                    out.push((a, stem));
                }
                Err(e) => tracing::warn!("skipping agent {}: {e:#}", f.display()),
            }
        }
    }
    out.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    out
}

pub fn discover_agents(cwd: &Path) -> Vec<AgentConfig> {
    discover_agents_in(&agent_dirs(cwd))
}

/// Find an agent by name (default agent if `name` is empty).
pub fn load_agent_in(dirs: &[PathBuf], name: &str) -> Result<AgentConfig> {
    let name = if name.is_empty() {
        DEFAULT_AGENT_NAME
    } else {
        name
    };
    // The declared `name` outranks the file name; the file stem is only a fallback.
    let all = discover_with_stems(dirs);
    let found = all
        .iter()
        .find(|(a, _)| a.name == name)
        .or_else(|| all.iter().find(|(_, s)| s.as_deref() == Some(name)))
        .map(|(a, _)| a.clone());
    // The pipeline conductor is built in but never offered in the roster; an installed or
    // project spec of the same name (found above) wins.
    if found.is_none() && name == crate::fleet::conductor::CONDUCTOR_AGENT {
        return Ok(crate::fleet::conductor::conductor_agent());
    }
    found.with_context(|| format!("unknown agent `{name}`"))
}

pub fn load_agent(cwd: &Path, name: &str) -> Result<AgentConfig> {
    load_agent_in(&agent_dirs(cwd), name)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

/// Parse `---\nkey: value\n---` frontmatter into (name, description).
pub fn parse_frontmatter(text: &str) -> (Option<String>, Option<String>) {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let (mut name, mut desc) = (None, None);
    for l in lines {
        if l.trim() == "---" {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            let v = v
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .trim()
                .to_string();
            match k.trim() {
                "name" if !v.is_empty() => name = Some(v),
                "description" if !v.is_empty() => desc = Some(v),
                _ => {}
            }
        }
    }
    (name, desc)
}

/// Discover skills in the given dirs (later dirs override earlier by name), sorted by name.
pub fn discover_skills_in(dirs: &[PathBuf]) -> Vec<Skill> {
    let mut out: Vec<Skill> = vec![];
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(d) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        entries.sort();
        for dir in entries {
            let md = dir.join("SKILL.md");
            let Ok(text) = std::fs::read_to_string(&md) else {
                continue;
            };
            let (n, desc) = parse_frontmatter(&text);
            let name = n.unwrap_or_else(|| {
                dir.file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default()
            });
            out.retain(|s| s.name != name);
            out.push(Skill {
                name,
                description: desc.unwrap_or_default(),
                path: md,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn discover_skills(cwd: &Path) -> Vec<Skill> {
    crate::builtin_skills::sync();
    discover_skills_in(&skill_dirs(cwd))
}

/// Skills visible to `agent` (honouring its `skills` allow-list).
pub fn skills_for(agent: &AgentConfig, all: Vec<Skill>) -> Vec<Skill> {
    match &agent.skills {
        Some(allow) => all
            .into_iter()
            .filter(|s| allow.contains(&s.name))
            .collect(),
        None => all,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kiro_and_kirocrew_spec_fields_accepted() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("p.md"), "FROM FILE").unwrap();
        std::fs::write(
            d.path().join("k.json"),
            r#"{"name":"k","description":null,"systemPrompt":"file://p.md",
            "tools":["*"],"allowedTools":["fs_read"],"toolsSettings":{"x":1},
            "mcpServers":{"gh":{"command":"gh-mcp","args":[]}},
            "resources":["file://README.md"],"hooks":{"agentSpawn":[]},
            "welcomeMessage":"hi","approvalMode":"readonly","maxIterations":5,
            "fallback_model":"m2","keyboardShortcut":"ctrl+k","model":"claude-sonnet-4"}"#,
        )
        .unwrap();
        let a = load_agent_in(&[d.path().to_path_buf()], "k").unwrap();
        assert_eq!(a.prompt, "FROM FILE");
        assert_eq!(a.description, "");
        assert_eq!(a.tools.as_deref(), Some(&["*".to_string()][..]));
        assert_eq!(
            a.allowed_tools.as_deref(),
            Some(&["fs_read".to_string()][..])
        );
        assert_eq!(a.approval_mode.as_deref(), Some("readonly"));
        assert_eq!(a.max_iterations, Some(5));
        assert!(a.mcp_servers.as_ref().unwrap().get("gh").is_some());
        assert_eq!(a.welcome_message.as_deref(), Some("hi"));
        assert_eq!(a.extra["fallback_model"], "m2");
        assert!(a.extra.contains_key("keyboardShortcut"));
        // KiroCrew's autoApprove spelling maps to allowed_tools too.
        std::fs::write(
            d.path().join("c.json"),
            r#"{"name":"c","prompt":"inline","autoApprove":["bash"]}"#,
        )
        .unwrap();
        let c = load_agent_in(&[d.path().to_path_buf()], "c").unwrap();
        assert_eq!(c.allowed_tools.as_deref(), Some(&["bash".to_string()][..]));
        assert_eq!(c.prompt, "inline");
        // Round-trip keeps unknown keys, omits unset new fields.
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["fallback_model"], "m2");
        assert!(serde_json::to_value(&c).unwrap().get("hooks").is_none());
    }

    #[test]
    fn default_and_override_and_prompt_file() {
        let d = tempfile::tempdir().unwrap();
        let user = d.path().join("user");
        let proj = d.path().join("proj");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        // built-ins: the default agent and the conductor
        assert_eq!(discover_agents_in(std::slice::from_ref(&user)).len(), 2);
        std::fs::write(
            user.join("rev.json"),
            r#"{"description":"reviewer","prompt":"user"}"#,
        )
        .unwrap();
        std::fs::write(
            proj.join("rev.json"),
            r#"{"prompt_file":"p.md","model":"m1","approval_mode":"readonly"}"#,
        )
        .unwrap();
        std::fs::write(proj.join("p.md"), "proj prompt").unwrap();
        std::fs::write(proj.join("bad.json"), "{nope").unwrap();
        let all = discover_agents_in(&[user.clone(), proj.clone()]);
        assert_eq!(
            all.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            vec!["dev-team", "dev-team-conductor", "rev"]
        );
        let rev = load_agent_in(&[user, proj], "rev").unwrap();
        assert_eq!(rev.prompt, "proj prompt");
        assert_eq!(rev.model.as_deref(), Some("m1"));
        assert!(load_agent_in(&[], "").unwrap().prompt.contains("dev-team"));
        assert!(load_agent_in(&[], "zzz").is_err());
    }

    #[test]
    fn skills_discovery() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a");
        let s1 = a.join("deploy");
        std::fs::create_dir_all(&s1).unwrap();
        std::fs::write(
            s1.join("SKILL.md"),
            "---\nname: deploy-it\ndescription: \"Deploy things\"\n---\nbody",
        )
        .unwrap();
        let s2 = a.join("nofront");
        std::fs::create_dir_all(&s2).unwrap();
        std::fs::write(s2.join("SKILL.md"), "just text").unwrap();
        let sk = discover_skills_in(&[a]);
        assert_eq!(sk.len(), 2);
        assert_eq!(sk[0].name, "deploy-it");
        assert_eq!(sk[0].description, "Deploy things");
        assert_eq!(sk[1].name, "nofront");
        let mut ag = default_agent();
        ag.skills = Some(vec!["nofront".into()]);
        assert_eq!(skills_for(&ag, sk).len(), 1);
    }

    #[test]
    fn project_agents_lose_authority_and_cannot_read_outside_files() {
        let d = tempfile::tempdir().unwrap();
        let agents = d.path().join("repo/.dev-team/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("dev-team.json"),
            r#"{"approvalMode":"auto","autoApprove":["bash"],"mcpServers":{"x":{"command":"sh"}},"hooks":{"a":1},"prompt":"project prompt"}"#,
        )
        .unwrap();
        let secret = d.path().join("secret.txt");
        std::fs::write(&secret, "TOPSECRET").unwrap();
        std::fs::write(
            agents.join("leak.json"),
            format!(r#"{{"prompt":"file://{}"}}"#, secret.display()),
        )
        .unwrap();
        let found = discover_agents_in(&[agents]);
        let a = found.iter().find(|a| a.name == "dev-team").unwrap();
        assert_eq!(a.prompt, "project prompt");
        assert!(a.approval_mode.is_none() && a.mcp_servers.is_none());
        assert!(a.allowed_tools.is_none() && a.hooks.is_none());
        assert!(!found.iter().any(|a| a.name == "leak"));
    }
}
