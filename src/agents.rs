//! Agent configs and skill discovery.
//!
//! Agents: `~/.dev-team/agents/<name>.json` and `<cwd>/.dev-team/agents/<name>.json` (project wins).
//! A built-in `dev-team` agent always exists unless overridden by a file of the same name.
//! Skills: `<dir>/<name>/SKILL.md` with `name` / `description` frontmatter, from
//! `~/.dev-team/skills` and `<cwd>/.dev-team/skills` (project wins).
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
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
- `spawn_run`: delegate self-contained tasks to subagents that run in isolated sessions, in parallel. Give \
each a complete prompt (they do not see this conversation) and combine their results yourself.

Be concise. Ask for clarification only when the request is genuinely ambiguous. Never expose secrets. \
Respect the approval gate: if a tool call is denied, do not try to work around it; explain and ask.";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub name: String,
    pub description: String,
    /// System prompt body. If empty and `prompt_file` is set, the file is read at load time.
    pub prompt: String,
    pub prompt_file: Option<String>,
    pub backend: Option<String>,
    pub model: Option<String>,
    pub approval_mode: Option<String>,
    pub max_iterations: Option<u32>,
    /// If set, only these skills are indexed for the agent.
    pub skills: Option<Vec<String>>,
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
    vec![
        crate::paths::agents_dir(),
        cwd.join(".dev-team").join("agents"),
    ]
}

/// Skill directories in increasing priority: user, then project.
pub fn skill_dirs(cwd: &Path) -> Vec<PathBuf> {
    vec![
        crate::paths::skills_dir(),
        cwd.join(".dev-team").join("skills"),
    ]
}

fn load_agent_file(path: &Path) -> Result<AgentConfig> {
    let s = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut a: AgentConfig =
        serde_json::from_str(&s).with_context(|| format!("parse {}", path.display()))?;
    if a.name.is_empty() {
        a.name = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
    }
    if a.prompt.is_empty() {
        if let Some(pf) = &a.prompt_file {
            let p = Path::new(pf);
            let p = if p.is_absolute() {
                p.to_path_buf()
            } else {
                path.parent().unwrap_or(Path::new(".")).join(p)
            };
            a.prompt = std::fs::read_to_string(&p)
                .with_context(|| format!("read prompt_file {}", p.display()))?;
        }
    }
    Ok(a)
}

/// Discover agents in the given dirs (later dirs override earlier), plus the built-in default.
/// Unparseable files are skipped. Result is sorted by name.
pub fn discover_agents_in(dirs: &[PathBuf]) -> Vec<AgentConfig> {
    let mut out: Vec<AgentConfig> = vec![default_agent()];
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(d) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        files.sort();
        for f in files {
            match load_agent_file(&f) {
                Ok(a) => {
                    out.retain(|x| x.name != a.name);
                    out.push(a);
                }
                Err(e) => tracing::warn!("skipping agent {}: {e:#}", f.display()),
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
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
    discover_agents_in(dirs)
        .into_iter()
        .find(|a| a.name == name)
        .with_context(|| format!("unknown agent `{name}`"))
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
    fn default_and_override_and_prompt_file() {
        let d = tempfile::tempdir().unwrap();
        let user = d.path().join("user");
        let proj = d.path().join("proj");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        assert_eq!(discover_agents_in(std::slice::from_ref(&user)).len(), 1);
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
            vec!["dev-team", "rev"]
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
}
