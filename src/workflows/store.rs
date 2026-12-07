//! Persistence for workflows: the definition library (builtin examples, user and project
//! directories) and run records (`run.json`, the `events.jsonl` journal and the `calls.jsonl`
//! checkpoint of agent results used to resume).
use super::Definition;
use crate::store::{append_line, atomic_write};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The three translated KiroCrew examples, shipped in the binary.
pub const BUILTIN: &[(&str, &str)] = &[
    (
        "review-changes",
        include_str!("../../workflows/builtin/review-changes.json"),
    ),
    (
        "exhaustive-bug-hunt",
        include_str!("../../workflows/builtin/exhaustive-bug-hunt.json"),
    ),
    (
        "ticket-triage",
        include_str!("../../workflows/builtin/ticket-triage.json"),
    ),
    (
        "ci-red-triage",
        include_str!("../../workflows/builtin/ci-red-triage.json"),
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Finished,
    Failed,
    Cancelled,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// `run.json`: everything needed to show or resume a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub name: String,
    pub status: RunStatus,
    pub args: Map<String, Value>,
    pub def_hash: String,
    pub definition: Definition,
    pub cwd: PathBuf,
    pub started: String,
    #[serde(default)]
    pub finished: Option<String>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(rename = "where", default)]
    pub where_: Option<String>,
    /// How many times the run has been resumed (keeps live session ids distinct).
    #[serde(default)]
    pub resumes: u32,
    #[serde(default)]
    pub budget_total: Option<u64>,
    /// The run this one was re-run from (`workflow rerun`); the original record is kept as is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_from: Option<String>,
    /// First call index that ran live in a re-run (earlier calls replayed from `derived_from`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerun_from: Option<u32>,
}

/// One checkpointed agent call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CallRec {
    pub key: String,
    pub fp: String,
    pub ok: bool,
    pub result: Value,
    #[serde(default)]
    pub error: Option<String>,
    /// Estimated tokens this call spent (0 in checkpoints written before it was recorded).
    #[serde(default)]
    pub cost: u64,
    /// Position of the call in the run (0-based call index); absent in older checkpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idx: Option<u32>,
}

impl CallRec {
    /// Tokens charged against the run budget for this call.
    pub fn spent(&self) -> u64 {
        if self.cost > 0 {
            self.cost
        } else {
            (crate::workflows::expr::to_text(&self.result).len() as u64 / 4).max(1)
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn default_location() -> Self {
        Self::new(crate::paths::home().join("workflows"))
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn defs_dir(&self) -> PathBuf {
        self.root.join("defs")
    }
    pub fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    fn check_id(id: &str) -> Result<()> {
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid id `{id}`");
        }
        Ok(())
    }
    pub fn run_dir(&self, id: &str) -> Result<PathBuf> {
        Self::check_id(id)?;
        Ok(self.runs_dir().join(id))
    }
    pub fn events_path(&self, id: &str) -> Result<PathBuf> {
        Ok(self.run_dir(id)?.join("events.jsonl"))
    }
    fn calls_path(&self, id: &str) -> Result<PathBuf> {
        Ok(self.run_dir(id)?.join("calls.jsonl"))
    }

    // ----- definitions -----

    /// Project dir, then user dir, then builtin; `name_or_path` may also be a `.json` file path.
    pub fn find(&self, name_or_path: &str, cwd: &Path) -> Result<Definition> {
        let p = Path::new(name_or_path);
        if name_or_path.ends_with(".json") || p.components().count() > 1 {
            let text = std::fs::read_to_string(if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            })
            .with_context(|| format!("read {name_or_path}"))?;
            return Definition::parse(&text).map_err(|e| anyhow!("{name_or_path}: {e}"));
        }
        Self::check_id(name_or_path)?;
        for dir in [cwd.join(".dev-team").join("workflows"), self.defs_dir()] {
            let f = dir.join(format!("{name_or_path}.json"));
            if f.is_file() {
                let text = std::fs::read_to_string(&f)?;
                return Definition::parse(&text).map_err(|e| anyhow!("{}: {e}", f.display()));
            }
        }
        if let Some((_, body)) = BUILTIN.iter().find(|(n, _)| *n == name_or_path) {
            return Definition::parse(body).map_err(|e| anyhow!("builtin {name_or_path}: {e}"));
        }
        bail!("no workflow named `{name_or_path}` (see `dev-team workflow list`)")
    }

    /// `(name, source, description)` for every definition visible from `cwd`; later sources shadow.
    pub fn list(&self, cwd: &Path) -> Vec<(String, &'static str, String)> {
        let mut m: BTreeMap<String, (&'static str, String)> = BTreeMap::new();
        for (n, body) in BUILTIN {
            let d = Definition::parse(body)
                .map(|d| d.description)
                .unwrap_or_default();
            m.insert((*n).to_string(), ("builtin", d));
        }
        for (src, dir) in [
            ("user", self.defs_dir()),
            ("project", cwd.join(".dev-team").join("workflows")),
        ] {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "json") {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        let desc = std::fs::read_to_string(&p)
                            .ok()
                            .and_then(|t| Definition::parse(&t).ok())
                            .map(|d| d.description)
                            .unwrap_or_else(|| "(invalid definition)".into());
                        m.insert(stem.to_string(), (src, desc));
                    }
                }
            }
        }
        m.into_iter().map(|(n, (s, d))| (n, s, d)).collect()
    }

    pub fn save_definition(&self, def: &Definition) -> Result<PathBuf> {
        let errs = super::validate(def);
        if !errs.is_empty() {
            bail!("invalid workflow:\n- {}", errs.join("\n- "));
        }
        let f = self.defs_dir().join(format!("{}.json", def.name));
        atomic_write(&f, serde_json::to_string_pretty(def)?.as_bytes())?;
        Ok(f)
    }

    // ----- runs -----

    pub fn new_run_id() -> String {
        format!(
            "{}-{}",
            chrono::Utc::now().format("%Y%m%d%H%M%S"),
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        )
    }

    pub fn save_run(&self, r: &RunRecord) -> Result<()> {
        let f = self.run_dir(&r.run_id)?.join("run.json");
        atomic_write(&f, serde_json::to_string_pretty(r)?.as_bytes())
    }

    pub fn load_run(&self, id: &str) -> Result<RunRecord> {
        let f = self.run_dir(id)?.join("run.json");
        let s = std::fs::read_to_string(&f).with_context(|| format!("no such run `{id}`"))?;
        serde_json::from_str(&s).with_context(|| format!("parse {}", f.display()))
    }

    /// Resolve a unique id prefix.
    pub fn resolve_run(&self, prefix: &str) -> Result<String> {
        Self::check_id(prefix)?;
        let mut hits = vec![];
        if let Ok(rd) = std::fs::read_dir(self.runs_dir()) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n == prefix {
                    return Ok(n);
                }
                if n.starts_with(prefix) {
                    hits.push(n);
                }
            }
        }
        match hits.len() {
            0 => bail!("no such run `{prefix}`"),
            1 => Ok(hits.remove(0)),
            _ => bail!("run id `{prefix}` is ambiguous ({})", hits.join(", ")),
        }
    }

    /// Most recent first.
    pub fn list_runs(&self) -> Vec<RunRecord> {
        let mut v: Vec<RunRecord> = std::fs::read_dir(self.runs_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| self.load_run(&e.file_name().to_string_lossy()).ok())
            .collect();
        v.sort_by(|a, b| b.started.cmp(&a.started));
        v
    }

    pub fn append_call(&self, id: &str, rec: &CallRec) -> Result<()> {
        append_line(&self.calls_path(id)?, &serde_json::to_string(rec)?)
    }

    /// Checkpointed calls by key; a later record for a key replaces an earlier one.
    pub fn load_calls(&self, id: &str) -> BTreeMap<String, CallRec> {
        let mut m = BTreeMap::new();
        if let Ok(p) = self.calls_path(id) {
            for line in std::fs::read_to_string(p).unwrap_or_default().lines() {
                if let Ok(r) = serde_json::from_str::<CallRec>(line) {
                    m.insert(r.key.clone(), r);
                }
            }
        }
        m
    }

    pub fn append_event_line(&self, id: &str, line: &str) -> Result<()> {
        append_line(&self.events_path(id)?, line)
    }

    pub fn load_events(&self, id: &str) -> Vec<super::runner::Event> {
        let Ok(p) = self.events_path(id) else {
            return vec![];
        };
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_parse_and_validate() {
        for (n, body) in BUILTIN {
            let d = Definition::parse(body).unwrap_or_else(|e| panic!("{n}: {e}"));
            assert_eq!(&d.name, n);
            assert!(!d.description.is_empty());
        }
    }

    #[test]
    fn find_prefers_project_over_user_over_builtin() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path().join("wf"));
        let proj = d.path().join("proj");
        let mk = |desc: &str| {
            format!(
                r#"{{"name":"review-changes","description":"{desc}","steps":[{{"kind":"log","message":"x"}}]}}"#
            )
        };
        assert_ne!(s.find("review-changes", &proj).unwrap().description, "user");
        std::fs::create_dir_all(s.defs_dir()).unwrap();
        std::fs::write(s.defs_dir().join("review-changes.json"), mk("user")).unwrap();
        assert_eq!(s.find("review-changes", &proj).unwrap().description, "user");
        std::fs::create_dir_all(proj.join(".dev-team/workflows")).unwrap();
        std::fs::write(
            proj.join(".dev-team/workflows/review-changes.json"),
            mk("project"),
        )
        .unwrap();
        assert_eq!(
            s.find("review-changes", &proj).unwrap().description,
            "project"
        );
        let l = s.list(&proj);
        assert_eq!(
            l.iter().find(|r| r.0 == "review-changes").unwrap().1,
            "project"
        );
        assert!(l.iter().any(|r| r.0 == "ticket-triage" && r.1 == "builtin"));
        assert!(s.find("nope", &proj).is_err());
        assert!(s.find("../escape", &proj).is_err());
    }

    #[test]
    fn find_by_path_and_save_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path().join("wf"));
        let body = r#"{"name":"mine","steps":[{"kind":"log","message":"x"}]}"#;
        std::fs::write(d.path().join("mine.json"), body).unwrap();
        let def = s.find("mine.json", d.path()).unwrap();
        let f = s.save_definition(&def).unwrap();
        assert!(f.ends_with("defs/mine.json"));
        assert_eq!(s.find("mine", d.path()).unwrap().name, "mine");
        let bad = Definition {
            name: "bad".into(),
            ..Default::default()
        };
        assert!(s.save_definition(&bad).is_err());
    }

    #[test]
    fn run_records_calls_and_prefix_resolution() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path());
        let def =
            Definition::parse(r#"{"name":"w","steps":[{"kind":"log","message":"x"}]}"#).unwrap();
        let rec = RunRecord {
            run_id: "20260101000000-abcdef".into(),
            name: "w".into(),
            status: RunStatus::Running,
            args: Map::new(),
            def_hash: def.hash(),
            definition: def,
            cwd: d.path().into(),
            started: "2026-01-01T00:00:00Z".into(),
            finished: None,
            result: None,
            error: None,
            where_: None,
            resumes: 0,
            budget_total: None,
            derived_from: None,
            rerun_from: None,
        };
        s.save_run(&rec).unwrap();
        assert_eq!(s.resolve_run("2026").unwrap(), rec.run_id);
        assert!(s.resolve_run("nope").is_err());
        assert_eq!(s.load_run(&rec.run_id).unwrap().status, RunStatus::Running);
        let c = |r: &str| CallRec {
            key: "a".into(),
            fp: "f".into(),
            ok: true,
            result: Value::String(r.into()),
            error: None,
            cost: 0,
            idx: None,
        };
        s.append_call(&rec.run_id, &c("one")).unwrap();
        s.append_call(&rec.run_id, &c("two")).unwrap();
        assert_eq!(s.load_calls(&rec.run_id)["a"].result, "two");
        assert_eq!(s.list_runs().len(), 1);
    }
}
