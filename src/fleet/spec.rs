//! The pipeline spec file the conductor is seeded with, and the startup check over its closed
//! fields (`spec_check.py`): a typo in an enum is silent (no branch matches), so closed fields
//! fail closed instead of defaulting; an absent field is fine, an explicit `null` is refused.
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// `(dotted path, accepted values)`: the one seam a future closed field registers in.
pub const ENUMS: &[(&str, &[&str])] = &[("verifier.repro_gate", &["best_effort", "pod_required"])];

/// Fields that must be a positive integer when present.
const POSITIVE_INTS: &[&str] = &[
    "governance.max_in_flight",
    "governance.max_per_cycle",
    "governance.idle_alert_secs",
    "governance.session_ceiling",
    "worker_contract.max_commits",
];
/// Fields that must be a positive number (integer or decimal) when present.
const POSITIVE_NUMS: &[&str] = &["governance.credit_budget_per_item"];
const NON_NEGATIVE_INTS: &[&str] = &["governance.topup_ceiling"];
const BOOLS: &[&str] = &[
    "policy.keep_unused_seams",
    "policy.refuse_design_asks",
    "policy.refuse_benign_duplication",
];

fn dig<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for seg in path.split('.') {
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}

/// Every problem in `spec` (empty = fine).
pub fn check(spec: &Value) -> Vec<String> {
    let mut errs = vec![];
    if !spec.is_object() {
        return vec!["spec must be a JSON object".into()];
    }
    for (path, allowed) in ENUMS {
        match dig(spec, path) {
            None => {}
            Some(Value::String(s)) if allowed.contains(&s.as_str()) => {}
            Some(other) => errs.push(format!(
                "{path}: {other} is not one of {}",
                allowed
                    .iter()
                    .map(|a| format!("`{a}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
    for p in POSITIVE_INTS {
        match dig(spec, p) {
            None => {}
            Some(v) if v.as_u64().is_some_and(|n| n > 0) => {}
            Some(v) => errs.push(format!("{p}: {v} is not a positive integer")),
        }
    }
    for p in POSITIVE_NUMS {
        match dig(spec, p) {
            None => {}
            Some(v) if v.as_f64().is_some_and(|n| n.is_finite() && n > 0.0) => {}
            Some(v) => errs.push(format!("{p}: {v} is not a positive number")),
        }
    }
    for p in NON_NEGATIVE_INTS {
        match dig(spec, p) {
            None => {}
            Some(v) if v.as_u64().is_some() => {}
            Some(v) => errs.push(format!("{p}: {v} is not a non-negative integer")),
        }
    }
    for p in BOOLS {
        match dig(spec, p) {
            None => {}
            Some(Value::Bool(_)) => {}
            Some(v) => errs.push(format!("{p}: {v} is not a boolean")),
        }
    }
    if let Some(v) = dig(spec, "repo") {
        let ok = v.as_str().is_some_and(|r| {
            let mut it = r.split('/');
            let (a, b, c) = (it.next(), it.next(), it.next());
            let part = |s: &str| {
                !s.is_empty()
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
            };
            c.is_none() && a.is_some_and(part) && b.is_some_and(part)
        });
        if !ok {
            errs.push(format!("repo: {v} is not `owner/name`"));
        }
    }
    errs
}

/// Governance numbers with the documented defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct Governance {
    pub max_in_flight: u64,
    pub max_per_cycle: u64,
    pub idle_alert_secs: u64,
    pub session_ceiling: u64,
    pub credit_budget_per_item: f64,
    pub topup_ceiling: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub keep_unused_seams: bool,
    pub refuse_design_asks: bool,
    pub refuse_benign_duplication: bool,
}

/// The consumed fields of a spec, with defaults applied. Built only from a spec that passed [`check`].
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineSpec {
    pub id: String,
    pub repo: String,
    pub default_branch: String,
    pub select_labels: Vec<String>,
    pub skip_signals: Vec<String>,
    pub branch_pattern: String,
    pub worktree_pattern: String,
    pub max_commits: u64,
    pub repro_gate: String,
    pub governance: Governance,
    pub policy: Policy,
    pub folder_name: String,
    pub digest_language: String,
}

impl PipelineSpec {
    pub fn from_value(v: &Value) -> Result<Self> {
        let errs = check(v);
        if !errs.is_empty() {
            bail!("refused spec:\n- {}", errs.join("\n- "));
        }
        let s = |p: &str, d: &str| dig(v, p).and_then(Value::as_str).unwrap_or(d).to_string();
        let n = |p: &str, d: u64| dig(v, p).and_then(Value::as_u64).unwrap_or(d);
        let b = |p: &str| dig(v, p).and_then(Value::as_bool).unwrap_or(true);
        let list = |p: &str, d: &[&str]| -> Vec<String> {
            dig(v, p)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_else(|| d.iter().map(|x| x.to_string()).collect())
        };
        let id = s("id", "pipeline");
        Ok(Self {
            folder_name: s("interface.folder_name", &format!("pipeline-{id}")).replace("{id}", &id),
            id,
            repo: s("repo", ""),
            default_branch: s("default_branch", "main"),
            select_labels: list("work_source.select_labels", &["auto-fixable"]),
            skip_signals: list("work_source.skip_signals", &["claimed", "in-progress"]),
            branch_pattern: s("worker_contract.branch_pattern", "fix/{slug}-{n}"),
            worktree_pattern: s("worker_contract.worktree_pattern", "../{repo_name}-fix-{n}"),
            max_commits: n("worker_contract.max_commits", 2),
            repro_gate: s("verifier.repro_gate", "best_effort"),
            governance: Governance {
                max_in_flight: n("governance.max_in_flight", 32),
                max_per_cycle: n("governance.max_per_cycle", 3),
                idle_alert_secs: n("governance.idle_alert_secs", 900),
                session_ceiling: n("governance.session_ceiling", 30),
                credit_budget_per_item: dig(v, "governance.credit_budget_per_item")
                    .and_then(Value::as_f64)
                    .unwrap_or(100.0),
                topup_ceiling: n("governance.topup_ceiling", 2),
            },
            policy: Policy {
                keep_unused_seams: b("policy.keep_unused_seams"),
                refuse_design_asks: b("policy.refuse_design_asks"),
                refuse_benign_duplication: b("policy.refuse_benign_duplication"),
            },
            digest_language: s("interface.digest_language", "auto"),
        })
    }
}

/// Read a spec file through the sensitive-path gate: a symlink, or anything the gate protects
/// (credential stores, the dev-team home), is refused rather than parsed.
pub fn read_spec(path: &Path) -> Result<(Value, PathBuf)> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("refused spec: cannot stat {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("refused spec: {} is a symlink", path.display());
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if crate::tools::gate::Gate::new(crate::tools::gate::Mode::Readonly, &cwd).is_sensitive(path) {
        bail!(
            "refused spec: Blocked: access to sensitive path: {}",
            path.display()
        );
    }
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let v: Value =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    let dir = path
        .canonicalize()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    Ok((v, dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_apply_to_an_empty_spec() {
        let s = PipelineSpec::from_value(&json!({"id":"issue-fix","repo":"acme/app"})).unwrap();
        assert_eq!(s.default_branch, "main");
        assert_eq!(s.repro_gate, "best_effort");
        assert_eq!(s.governance.max_in_flight, 32);
        assert_eq!(s.governance.credit_budget_per_item, 100.0);
        assert!(s.policy.keep_unused_seams && s.policy.refuse_design_asks);
        assert_eq!(s.folder_name, "pipeline-issue-fix");
        assert_eq!(s.skip_signals, ["claimed", "in-progress"]);
    }

    #[test]
    fn closed_enum_fails_closed_on_a_typo_and_on_null() {
        let e = check(&json!({"verifier":{"repro_gate":"pod-required"}}));
        assert_eq!(e.len(), 1);
        assert!(e[0].contains("verifier.repro_gate") && e[0].contains("`pod_required`"));
        assert!(!check(&json!({"verifier":{"repro_gate":null}})).is_empty());
        assert!(
            check(&json!({"verifier":{}})).is_empty(),
            "absent is not an error"
        );
        assert!(check(&json!({"verifier":{"repro_gate":"pod_required"}})).is_empty());
        let s =
            PipelineSpec::from_value(&json!({"verifier":{"repro_gate":"pod_required"}})).unwrap();
        assert_eq!(s.repro_gate, "pod_required");
    }

    #[test]
    fn other_fields_are_typed() {
        let e = check(&json!({
            "repo":"not-a-repo",
            "governance":{"max_in_flight":0,"topup_ceiling":-1,"idle_alert_secs":"x"},
            "policy":{"keep_unused_seams":"yes"}
        }));
        assert_eq!(e.len(), 5, "{e:?}");
        assert!(PipelineSpec::from_value(&json!([])).is_err());
        assert!(check(&json!({"governance":{"topup_ceiling":0}})).is_empty());
    }

    #[test]
    fn credit_budget_accepts_decimals_but_not_zero_or_text() {
        assert!(check(&json!({"governance":{"credit_budget_per_item":12.5}})).is_empty());
        assert!(check(&json!({"governance":{"credit_budget_per_item":100}})).is_empty());
        assert_eq!(
            check(&json!({"governance":{"credit_budget_per_item":0}})).len(),
            1
        );
        assert_eq!(
            check(&json!({"governance":{"credit_budget_per_item":"lots"}})).len(),
            1
        );
    }

    #[test]
    fn read_refuses_symlinks_and_sensitive_paths() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("spec.json");
        std::fs::write(&f, r#"{"id":"x"}"#).unwrap();
        let (v, dir) = read_spec(&f).unwrap();
        assert_eq!(v["id"], "x");
        assert_eq!(dir, d.path().canonicalize().unwrap());
        #[cfg(unix)]
        {
            let l = d.path().join("link.json");
            std::os::unix::fs::symlink(&f, &l).unwrap();
            assert!(read_spec(&l).unwrap_err().to_string().contains("symlink"));
        }
        let env = d.path().join(".env");
        std::fs::write(&env, "{}").unwrap();
        assert!(read_spec(&env)
            .unwrap_err()
            .to_string()
            .contains("sensitive"));
        std::fs::write(d.path().join("bad.json"), "{nope").unwrap();
        assert!(read_spec(&d.path().join("bad.json")).is_err());
    }
}
