//! Per-spawn options for `spawn_run` / `run_spawn` (port of KiroCrew `subagent.md`):
//! `include_memory` / `include_lessons` / `include_project`, `max_turns`, `model`,
//! `reasoning_effort`, `light`, `keep`, `cwd` (under `agent.subagent_cwd_allowed_roots`) and
//! `isolate: "worktree"` (a detached git worktree beside the repo, kept when it has commits or
//! changes and removed when clean). The tool parses [`SpawnOpts`], turns it into a [`Plan`]
//! against the config, and the child session consults the registered [`SessionOverrides`].
use crate::config::Config;
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

pub const MAX_TURNS_CEILING: u32 = 1000;
pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpawnOpts {
    pub include_memory: Option<bool>,
    pub include_lessons: Option<bool>,
    pub include_project: Option<bool>,
    /// 0 / absent = unset (the config default applies).
    pub max_turns: Option<u32>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub light: bool,
    pub keep: Option<bool>,
    pub cwd: Option<String>,
    pub isolate: Option<String>,
}

fn opt_str(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

impl SpawnOpts {
    /// Read the options from a tool input object. A per-task object is layered over `defaults`
    /// (the top-level call's options).
    pub fn from_input(v: &Value, defaults: &SpawnOpts) -> Result<Self> {
        let mut o = defaults.clone();
        let b = |k: &str| v.get(k).and_then(Value::as_bool);
        if let Some(x) = b("include_memory") {
            o.include_memory = Some(x);
        }
        if let Some(x) = b("include_lessons") {
            o.include_lessons = Some(x);
        }
        if let Some(x) = b("include_project") {
            o.include_project = Some(x);
        }
        if let Some(x) = b("keep") {
            o.keep = Some(x);
        }
        if let Some(x) = b("light") {
            o.light = x;
        }
        if let Some(n) = v.get("max_turns") {
            let n = n
                .as_i64()
                .ok_or_else(|| anyhow!("max_turns must be an integer"))?;
            if !(0..=MAX_TURNS_CEILING as i64).contains(&n) {
                bail!("max_turns must be 0 (unset) to {MAX_TURNS_CEILING}");
            }
            o.max_turns = (n > 0).then_some(n as u32);
        }
        if let Some(m) = opt_str(v, "model") {
            o.model = Some(m);
        }
        if let Some(e) = opt_str(v, "reasoning_effort") {
            let e = e.to_ascii_lowercase();
            if !EFFORTS.contains(&e.as_str()) {
                bail!("reasoning_effort must be one of {}", EFFORTS.join(", "));
            }
            o.reasoning_effort = Some(e);
        }
        if let Some(c) = opt_str(v, "cwd") {
            o.cwd = Some(c);
        }
        if let Some(i) = opt_str(v, "isolate") {
            match i.as_str() {
                "worktree" | "none" => o.isolate = Some(i),
                other => bail!("isolate must be `worktree` or `none`, not `{other}`"),
            }
        }
        Ok(o)
    }

    pub fn is_default(&self) -> bool {
        *self == SpawnOpts::default()
    }
}

/// What a child session consults while it runs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionOverrides {
    pub max_turns: Option<u32>,
    pub omit_memory: bool,
    pub omit_lessons: bool,
    pub omit_project: bool,
    /// `shadow`: the child reads memory but its own remember/learn calls are not available.
    pub shadow_memory: bool,
}

fn table() -> &'static Mutex<HashMap<String, SessionOverrides>> {
    static T: OnceLock<Mutex<HashMap<String, SessionOverrides>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

pub fn set_overrides(session_id: &str, o: SessionOverrides) {
    table().lock().unwrap().insert(session_id.to_string(), o);
}

pub fn overrides_for(session_id: &str) -> Option<SessionOverrides> {
    table().lock().unwrap().get(session_id).cloned()
}

pub fn clear_overrides(session_id: &str) {
    table().lock().unwrap().remove(session_id);
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorktreeInfo {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub base: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub overrides: SessionOverrides,
    pub keep: Option<bool>,
    pub worktree: Option<WorktreeInfo>,
}

fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .map_err(|e| anyhow!("git: {e}"))?;
    if !o.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Resolve and validate a child cwd: it must exist and lie under `allowed` (canonicalised), or
/// under `base` when no roots are configured.
pub fn resolve_cwd(requested: &str, base: &Path, allowed: &[String]) -> Result<PathBuf> {
    let p = Path::new(requested);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    let real = joined
        .canonicalize()
        .map_err(|e| anyhow!("cwd {}: {e}", joined.display()))?;
    if !real.is_dir() {
        bail!("cwd {} is not a directory", real.display());
    }
    let roots: Vec<PathBuf> = if allowed.is_empty() {
        vec![base.canonicalize().unwrap_or_else(|_| base.to_path_buf())]
    } else {
        allowed
            .iter()
            .filter_map(|r| {
                let r = r.strip_prefix("~/").map_or_else(
                    || PathBuf::from(r),
                    |rest| {
                        dirs::home_dir()
                            .map(|h| h.join(rest))
                            .unwrap_or_else(|| PathBuf::from(r))
                    },
                );
                r.canonicalize().ok()
            })
            .collect()
    };
    if !roots.iter().any(|r| real.starts_with(r)) {
        bail!(
            "cwd {} is outside agent.subagent_cwd_allowed_roots{}",
            real.display(),
            if allowed.is_empty() {
                " (unset: only the parent's directory tree is allowed)"
            } else {
                ""
            }
        );
    }
    Ok(real)
}

/// Create a detached worktree for `cwd`'s repository beside it: `<repo>-wt-<tag>`.
pub fn create_worktree(cwd: &Path, tag: &str) -> Result<(PathBuf, WorktreeInfo)> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"]).map_err(|_| {
        anyhow!(
            "isolate=worktree needs a git repository (cwd {})",
            cwd.display()
        )
    })?);
    let top = top.canonicalize().unwrap_or(top);
    let base = git(&top, &["rev-parse", "HEAD"])?;
    let name = top
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".into());
    let path = top.with_file_name(format!("{name}-wt-{tag}"));
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    git(
        &top,
        &[
            "worktree",
            "add",
            "--detach",
            &path.to_string_lossy(),
            "HEAD",
        ],
    )?;
    let rel = cwd
        .canonicalize()
        .ok()
        .and_then(|c| c.strip_prefix(&top).ok().map(Path::to_path_buf));
    let child = match rel {
        Some(r) if !r.as_os_str().is_empty() && path.join(&r).is_dir() => path.join(r),
        _ => path.clone(),
    };
    Ok((
        child,
        WorktreeInfo {
            repo: top,
            path,
            base,
        },
    ))
}

impl WorktreeInfo {
    /// Remove the worktree when it is clean and has no new commits; otherwise keep it. Returns a
    /// note naming the worktree and its commits for the completion event.
    pub fn finish(&self) -> String {
        let dirty = git(&self.path, &["status", "--porcelain"])
            .map(|s| !s.is_empty())
            .unwrap_or(true);
        let commits = git(
            &self.path,
            &["rev-list", "--count", &format!("{}..HEAD", self.base)],
        )
        .ok()
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(0);
        if !dirty && commits == 0 {
            return match git(
                &self.repo,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    &self.path.to_string_lossy(),
                ],
            ) {
                Ok(_) => format!(
                    "[worktree {} had no changes and was removed]",
                    self.path.display()
                ),
                Err(e) => format!(
                    "[worktree {} had no changes but could not be removed: {e}]",
                    self.path.display()
                ),
            };
        }
        let head = git(&self.path, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
        let log = if commits > 0 {
            git(
                &self.path,
                &["log", "--oneline", &format!("{}..HEAD", self.base)],
            )
            .unwrap_or_default()
        } else {
            String::new()
        };
        let mut s = format!(
            "[worktree kept at {} (detached HEAD {head}): {commits} commit(s){}]",
            self.path.display(),
            if dirty { ", uncommitted changes" } else { "" }
        );
        if !log.is_empty() {
            s.push_str(&format!("\ncommits:\n{log}"));
        }
        s
    }
}

/// Turn parsed options into a concrete plan against the config. `tag` names the worktree
/// (the run id).
pub fn plan(o: &SpawnOpts, cfg: &Config, base_cwd: &Path, tag: &str) -> Result<Plan> {
    let a = &cfg.agent;
    let cap = if a.subagent_max_turns == 0 {
        MAX_TURNS_CEILING
    } else {
        a.subagent_max_turns.min(MAX_TURNS_CEILING)
    };
    let max_turns = Some(o.max_turns.map(|n| n.min(MAX_TURNS_CEILING)).unwrap_or(cap));
    let memory_mode = match a.subagent_memory.trim().to_ascii_lowercase().as_str() {
        "" | "full" => "full",
        "shadow" => "shadow",
        "withhold" => "withhold",
        other => bail!("agent.subagent_memory must be full|shadow|withhold, not `{other}`"),
    };
    let light = o.light && a.subagent_light_tier;
    let lean = light && a.subagent_light_lean_context;
    let withhold = memory_mode == "withhold" || o.include_memory == Some(false) || lean;
    let role = |m: &std::collections::BTreeMap<String, String>, k: &str| {
        m.get(k).cloned().filter(|s| !s.trim().is_empty())
    };
    let model = o
        .model
        .clone()
        .or_else(|| {
            if light {
                role(&a.role_models, "subagent_light")
            } else {
                None
            }
        })
        .or_else(|| role(&a.role_models, "subagent"));
    let effort = o
        .reasoning_effort
        .clone()
        .or_else(|| {
            if light {
                role(&a.role_efforts, "subagent_light")
            } else {
                None
            }
        })
        .or_else(|| role(&a.role_efforts, "subagent"));
    let overrides = SessionOverrides {
        max_turns,
        omit_memory: withhold,
        omit_lessons: o.include_lessons == Some(false) || lean,
        omit_project: o.include_project == Some(false) || lean,
        shadow_memory: memory_mode == "shadow" && !withhold,
    };
    let mut cwd = match &o.cwd {
        Some(c) => resolve_cwd(c, base_cwd, &a.subagent_cwd_allowed_roots)?,
        None => base_cwd.to_path_buf(),
    };
    let mut worktree = None;
    if o.isolate.as_deref() == Some("worktree") {
        let (child, info) = create_worktree(&cwd, tag)?;
        cwd = child;
        worktree = Some(info);
    }
    Ok(Plan {
        cwd,
        model,
        effort,
        overrides,
        keep: o.keep,
        worktree,
    })
}

impl Plan {
    /// Pin the model/effort on the child session and register its overrides.
    pub fn apply(&self, engine: &crate::engine::Engine, session_id: &str) {
        let (m, e) = (self.model.clone(), self.effort.clone());
        let _ = engine.sessions().update_meta(session_id, |meta| {
            if m.is_some() {
                meta.model_pin = m;
            }
            if e.is_some() {
                meta.effort = e;
            }
        });
        set_overrides(session_id, self.overrides.clone());
    }

    /// After the run: drop the overrides and settle the worktree. Returns the text to append to
    /// the result (empty when there is nothing to say).
    pub fn finish(&self, session_id: &str) -> String {
        clear_overrides(session_id);
        match &self.worktree {
            Some(w) => w.finish(),
            None => String::new(),
        }
    }
}

/// Adds the spawn option properties to a tool spec (top level and inside `tasks[].items`).
pub trait WithProps {
    fn with_extra_props(self, props: Value) -> Self;
}

impl WithProps for crate::types::ToolSpec {
    fn with_extra_props(mut self, props: Value) -> Self {
        if let Some(Value::Object(m)) = self.input_schema.pointer_mut("/properties") {
            for (k, v) in props.as_object().into_iter().flatten() {
                m.insert(k.clone(), v.clone());
            }
        }
        if let Some(Value::Object(m)) = self
            .input_schema
            .pointer_mut("/properties/tasks/items/properties")
        {
            for (k, v) in props.as_object().into_iter().flatten() {
                m.insert(k.clone(), v.clone());
            }
        }
        self
    }
}

/// JSON-schema properties shared by `spawn_run` and `run_spawn`.
pub fn schema_props() -> Value {
    serde_json::json!({
        "include_memory": {"type": "boolean", "description": "Give the child the parent's long-term memory (default per agent.subagent_memory)."},
        "include_lessons": {"type": "boolean", "description": "Give the child the learned lessons (default true)."},
        "include_project": {"type": "boolean", "description": "Give the child the project instructions (AGENTS.md) (default true)."},
        "max_turns": {"type": "integer", "description": "Turn cap for the child (0 = unset, max 1000)."},
        "model": {"type": "string", "description": "Model for the child."},
        "reasoning_effort": {"type": "string", "description": "low | medium | high | xhigh | max"},
        "light": {"type": "boolean", "description": "Run on the light tier (agent.subagent_light_tier)."},
        "keep": {"type": "boolean", "description": "Keep the child's conversation after it finishes so it can be continued."},
        "cwd": {"type": "string", "description": "Working directory for the child (must be under agent.subagent_cwd_allowed_roots)."},
        "isolate": {"type": "string", "description": "`worktree`: run in a detached git worktree beside the repo; kept when it has commits or changes, removed when clean."}
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn parses_and_validates_options() {
        let o = SpawnOpts::from_input(
            &json!({"include_memory": false, "max_turns": 5, "model": " m ", "reasoning_effort": "HIGH",
                    "light": true, "keep": true, "cwd": "sub", "isolate": "worktree"}),
            &SpawnOpts::default(),
        )
        .unwrap();
        assert_eq!(o.include_memory, Some(false));
        assert_eq!(
            (
                o.max_turns,
                o.model.as_deref(),
                o.reasoning_effort.as_deref()
            ),
            (Some(5), Some("m"), Some("high"))
        );
        assert!(o.light && o.keep == Some(true) && o.isolate.as_deref() == Some("worktree"));
        let d = SpawnOpts::default();
        assert!(SpawnOpts::from_input(&json!({"max_turns": 1001}), &d).is_err());
        assert!(SpawnOpts::from_input(&json!({"max_turns": -1}), &d).is_err());
        assert_eq!(
            SpawnOpts::from_input(&json!({"max_turns": 0}), &d)
                .unwrap()
                .max_turns,
            None
        );
        assert!(SpawnOpts::from_input(&json!({"reasoning_effort": "ludicrous"}), &d).is_err());
        assert!(SpawnOpts::from_input(&json!({"isolate": "docker"}), &d).is_err());
        // per-task layering over the call's defaults
        let base = SpawnOpts::from_input(&json!({"max_turns": 9, "light": true}), &d).unwrap();
        let t = SpawnOpts::from_input(&json!({"max_turns": 3}), &base).unwrap();
        assert!(t.light && t.max_turns == Some(3));
        assert!(d.is_default());
    }

    #[test]
    fn plan_applies_config_defaults_memory_modes_and_light_tier() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = cfg();
        c.agent.subagent_max_turns = 40;
        let p = plan(&SpawnOpts::default(), &c, tmp.path(), "t").unwrap();
        assert_eq!(p.overrides.max_turns, Some(40));
        assert!(!p.overrides.omit_memory && !p.overrides.shadow_memory);
        let p = plan(
            &SpawnOpts {
                max_turns: Some(7),
                ..Default::default()
            },
            &c,
            tmp.path(),
            "t",
        )
        .unwrap();
        assert_eq!(p.overrides.max_turns, Some(7));
        c.agent.subagent_memory = "shadow".into();
        assert!(
            plan(&SpawnOpts::default(), &c, tmp.path(), "t")
                .unwrap()
                .overrides
                .shadow_memory
        );
        c.agent.subagent_memory = "withhold".into();
        let p = plan(
            &SpawnOpts {
                include_memory: Some(true),
                ..Default::default()
            },
            &c,
            tmp.path(),
            "t",
        )
        .unwrap();
        assert!(p.overrides.omit_memory, "withhold is an operator ceiling");
        c.agent.subagent_memory = "bogus".into();
        assert!(plan(&SpawnOpts::default(), &c, tmp.path(), "t").is_err());
        c.agent.subagent_memory = "full".into();
        let p = plan(
            &SpawnOpts {
                include_memory: Some(false),
                include_lessons: Some(false),
                include_project: Some(false),
                ..Default::default()
            },
            &c,
            tmp.path(),
            "t",
        )
        .unwrap();
        assert!(p.overrides.omit_memory && p.overrides.omit_lessons && p.overrides.omit_project);
        // light tier
        c.agent
            .role_models
            .insert("subagent_light".into(), "haiku".into());
        c.agent
            .role_models
            .insert("subagent".into(), "sonnet".into());
        c.agent
            .role_efforts
            .insert("subagent_light".into(), "low".into());
        let light = SpawnOpts {
            light: true,
            ..Default::default()
        };
        let p = plan(&light, &c, tmp.path(), "t").unwrap();
        assert_eq!(
            p.model.as_deref(),
            Some("sonnet"),
            "tier off: light is ignored"
        );
        c.agent.subagent_light_tier = true;
        let p = plan(&light, &c, tmp.path(), "t").unwrap();
        assert_eq!(
            (p.model.as_deref(), p.effort.as_deref()),
            (Some("haiku"), Some("low"))
        );
        assert!(!p.overrides.omit_project);
        c.agent.subagent_light_lean_context = true;
        let p = plan(&light, &c, tmp.path(), "t").unwrap();
        assert!(p.overrides.omit_memory && p.overrides.omit_lessons && p.overrides.omit_project);
        // explicit model wins
        let p = plan(
            &SpawnOpts {
                model: Some("opus".into()),
                ..light
            },
            &c,
            tmp.path(),
            "t",
        )
        .unwrap();
        assert_eq!(p.model.as_deref(), Some("opus"));
    }

    #[test]
    fn cwd_must_be_under_allowed_roots() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("proj");
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::create_dir_all(d.path().join("other")).unwrap();
        let got = resolve_cwd("sub", &base, &[]).unwrap();
        assert!(got.ends_with("sub"));
        assert!(resolve_cwd("../other", &base, &[]).is_err());
        assert!(resolve_cwd("nope", &base, &[]).is_err());
        let roots = vec![d.path().join("other").to_string_lossy().to_string()];
        assert!(resolve_cwd(&d.path().join("other").to_string_lossy(), &base, &roots).is_ok());
        assert!(
            resolve_cwd("sub", &base, &roots).is_err(),
            "configured roots replace the default"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(d.path().join("other"), base.join("escape")).unwrap();
            assert!(
                resolve_cwd("escape", &base, &[]).is_err(),
                "symlink out of the tree"
            );
        }
    }

    #[test]
    fn overrides_registry_roundtrip() {
        set_overrides(
            "sess-x",
            SessionOverrides {
                max_turns: Some(3),
                ..Default::default()
            },
        );
        assert_eq!(overrides_for("sess-x").unwrap().max_turns, Some(3));
        clear_overrides("sess-x");
        assert!(overrides_for("sess-x").is_none());
    }

    fn sh(dir: &Path, args: &[&str]) {
        let o = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("repo");
        std::fs::create_dir_all(&r).unwrap();
        sh(&r, &["init", "-q"]);
        sh(&r, &["config", "user.email", "t@example.com"]);
        sh(&r, &["config", "user.name", "T"]);
        std::fs::write(r.join("a.txt"), "a").unwrap();
        sh(&r, &["add", "."]);
        sh(&r, &["commit", "-qm", "init"]);
        d
    }

    #[test]
    fn worktree_is_removed_when_clean_and_kept_with_changes_or_commits() {
        let d = repo();
        let r = d.path().join("repo").canonicalize().unwrap();
        // clean -> removed
        let (child, w) = create_worktree(&r, "run-clean").unwrap();
        assert_eq!(child, w.path);
        assert!(w.path.ends_with("repo-wt-run-clean") && w.path.exists());
        let note = w.finish();
        assert!(note.contains("removed"), "{note}");
        assert!(!w.path.exists());
        // uncommitted change -> kept
        let (_, w) = create_worktree(&r, "run-dirty").unwrap();
        std::fs::write(w.path.join("new.txt"), "x").unwrap();
        let note = w.finish();
        assert!(
            note.contains("kept") && note.contains("uncommitted"),
            "{note}"
        );
        assert!(w.path.exists());
        // commit -> kept, commits named
        let (_, w) = create_worktree(&r, "run-commit").unwrap();
        sh(&w.path, &["config", "user.email", "t@example.com"]);
        sh(&w.path, &["config", "user.name", "T"]);
        std::fs::write(w.path.join("b.txt"), "b").unwrap();
        sh(&w.path, &["add", "."]);
        sh(&w.path, &["commit", "-qm", "child work"]);
        let note = w.finish();
        assert!(
            note.contains("1 commit(s)") && note.contains("child work"),
            "{note}"
        );
        // plan() wires isolate=worktree and a subdirectory cwd
        std::fs::create_dir_all(r.join("sub")).unwrap();
        std::fs::write(r.join("sub/f.txt"), "f").unwrap();
        sh(&r, &["add", "."]);
        sh(&r, &["commit", "-qm", "sub"]);
        let p = plan(
            &SpawnOpts {
                isolate: Some("worktree".into()),
                cwd: Some("sub".into()),
                ..Default::default()
            },
            &cfg(),
            &r,
            "run-plan",
        )
        .unwrap();
        assert!(p.cwd.ends_with("repo-wt-run-plan/sub"), "{:?}", p.cwd);
        assert!(p.worktree.is_some());
        let msg = p.finish("sid");
        assert!(msg.contains("removed"));
        // not a git repo
        let plain = tempfile::tempdir().unwrap();
        assert!(create_worktree(plain.path(), "x").is_err());
    }
}
