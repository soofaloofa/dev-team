//! Declarative workflows: a JSON graph of steps that orchestrates agents through ordered phases.
//!
//! The Python KiroCrew runs LLM-authored Python under a sandbox; here a workflow is *data* (a
//! [`Definition`]) executed by an interpreter ([`runner`]), so there is nothing to sandbox: the
//! expression language ([`expr`]) is JSON in / JSON out, every path is statically linted
//! ([`validate`]), and the run is bounded by hard ceilings (wall clock, agent calls, token budget,
//! loop iterations). The run streams a typed event journal ([`runner::Event`]) to disk and
//! checkpoints each agent result, so a run can be resumed (completed calls replay for free).
//!
//! Step kinds: `agent` (optionally `schema`-validated with bounded re-asks), `set`, `foreach`
//! (a per-item pipeline, optionally parallel), `parallel`, `loop` (`while` / `until` /
//! `break`), `return`, `log`, `phase`, plus the native ports `state_get`, `state_set`,
//! `cron_ensure`, `notify` and `approve`. See `workflows/builtin/*.json` for the three examples.
pub mod cmd;
pub mod expr;
pub mod ports;
pub mod runner;
pub mod schema;
pub mod store;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_DEFINITION_BYTES: usize = 262_144;
pub const MAX_STEPS: usize = 500;
pub const MAX_DEPTH: usize = 8;
pub const MIN_RUN_TIMEOUT_SECS: u64 = 60;
pub const MAX_RUN_TIMEOUT_SECS: u64 = 21_600;
pub const DEFAULT_RUN_TIMEOUT_SECS: u64 = 3_600;
pub const DEFAULT_MAX_AGENTS: u32 = 1_000;
pub const DEFAULT_LOOP_ITERATIONS: u32 = 20;

/// The kinds of step the runner executes.
pub const KINDS: &[&str] = &[
    "agent",
    "set",
    "foreach",
    "parallel",
    "loop",
    "break",
    "return",
    "log",
    "phase",
    "state_get",
    "state_set",
    "cron_ensure",
    "notify",
    "approve",
];

fn d_true() -> bool {
    true
}
fn d_max_agents() -> u32 {
    DEFAULT_MAX_AGENTS
}
static CONFIGURED_RUN_TIMEOUT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(DEFAULT_RUN_TIMEOUT_SECS);

/// Apply `agent.workflow_run_timeout_secs` (clamped to the allowed range).
pub fn set_default_run_timeout(secs: u64) {
    CONFIGURED_RUN_TIMEOUT.store(
        secs.clamp(MIN_RUN_TIMEOUT_SECS, MAX_RUN_TIMEOUT_SECS),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The default run ceiling: the configured value, else 3600.
pub fn default_run_timeout() -> u64 {
    CONFIGURED_RUN_TIMEOUT.load(std::sync::atomic::Ordering::Relaxed)
}

fn d_timeout() -> u64 {
    default_run_timeout()
}
fn d_concurrency() -> usize {
    4
}
fn d_loops() -> u32 {
    1_000
}
fn d_step_timeout() -> u64 {
    1_800
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Agent calls per run (a hard ceiling).
    #[serde(default = "d_max_agents")]
    pub max_agents: u32,
    /// Wall clock per run; clamped to 60s..6h.
    #[serde(default = "d_timeout")]
    pub timeout_secs: u64,
    /// Agent calls in flight at once, run-wide.
    #[serde(default = "d_concurrency")]
    pub concurrency: usize,
    /// Loop iterations across the whole run.
    #[serde(default = "d_loops")]
    pub max_loop_iterations: u32,
    /// Default per-agent-call timeout.
    #[serde(default = "d_step_timeout")]
    pub step_timeout_secs: u64,
    /// Token budget (estimated: characters / 4); `None` = unbounded.
    #[serde(default)]
    pub budget_total: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        serde_json::from_value(Value::Object(Map::new())).unwrap()
    }
}

/// Clamp a caller timeout into the allowed range; bad or zero input falls back to the default.
pub fn clamp_run_timeout(v: Option<u64>) -> u64 {
    match v {
        Some(n) if n > 0 => n.clamp(MIN_RUN_TIMEOUT_SECS, MAX_RUN_TIMEOUT_SECS),
        _ => default_run_timeout(),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ArgSpec {
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Option<Value>,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Branch {
    #[serde(default)]
    pub id: Option<String>,
    pub steps: Vec<Step>,
}

/// One node of the workflow graph. A flat struct (rather than an enum) so the JSON stays terse;
/// [`validate`] checks the fields each `kind` needs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Step {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub kind: String,
    /// Skip the step unless this expression is truthy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Value>,
    /// Phase the step's events group under (agent steps), or the title of a `phase` step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    // --- agent ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<Value>,
    /// Name of an entry in `schemas`, or an inline JSON Schema object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
    /// Run in a named shared session (a stateful chain) instead of a fresh one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Re-asks after a schema-invalid reply (default 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retries: Option<u32>,
    /// `null` (default: a failed call resolves to null) or `fail` (a failed call fails the run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_error: Option<String>,
    // --- set ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vars: Option<BTreeMap<String, Value>>,
    // --- foreach ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over: Option<Value>,
    #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
    pub as_: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<Step>>,
    /// foreach: run items concurrently (default true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, rename = "yield", skip_serializing_if = "Option::is_none")]
    pub yield_: Option<Value>,
    // --- parallel ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branches: Option<Vec<Branch>>,
    // --- loop ---
    #[serde(default, rename = "while", skip_serializing_if = "Option::is_none")]
    pub while_: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_iterations: Option<u32>,
    // --- log / notify / approve / state / cron / return ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// state_get: fallback when the key is unset.
    #[serde(default, rename = "default", skip_serializing_if = "Option::is_none")]
    pub default_: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Step {
    pub fn id_or(&self, pos: usize) -> String {
        self.id.clone().unwrap_or_else(|| format!("#{pos}"))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Phase titles, as strings or `{"title": ...}` objects.
    #[serde(default)]
    pub phases: Vec<Value>,
    #[serde(default)]
    pub args: BTreeMap<String, ArgSpec>,
    /// Constant data the steps read as `consts.<name>`.
    #[serde(default)]
    pub consts: Map<String, Value>,
    #[serde(default)]
    pub schemas: BTreeMap<String, Value>,
    #[serde(default)]
    pub limits: Limits,
    pub steps: Vec<Step>,
    /// The run's result when no `return` step fires (default: the last step's value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

impl Definition {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() > MAX_DEFINITION_BYTES {
            return Err(format!("definition exceeds {MAX_DEFINITION_BYTES} bytes"));
        }
        let d: Definition = serde_json::from_str(text).map_err(|e| format!("parse: {e}"))?;
        let errs = validate(&d);
        if errs.is_empty() {
            Ok(d)
        } else {
            Err(format!("invalid workflow:\n- {}", errs.join("\n- ")))
        }
    }

    pub fn phase_titles(&self) -> Vec<String> {
        self.phases
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.clone()),
                Value::Object(o) => o.get("title").and_then(Value::as_str).map(String::from),
                _ => None,
            })
            .collect()
    }

    /// The schema a step names (by `schemas` key) or carries inline.
    pub fn schema_for(&self, s: &Value) -> Option<Value> {
        match s {
            Value::String(n) => self.schemas.get(n).cloned(),
            Value::Object(_) => Some(s.clone()),
            _ => None,
        }
    }

    /// Stable fingerprint of the definition (hex sha256 prefix).
    pub fn hash(&self) -> String {
        use sha2::{Digest, Sha256};
        let canon = serde_json::to_string(self).unwrap_or_default();
        hex::encode(Sha256::digest(canon.as_bytes()))[..16].to_string()
    }
}

/// Fill defaults, enforce `required`, and reject undeclared arguments.
pub fn resolve_args(
    def: &Definition,
    supplied: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for k in supplied.keys() {
        if !def.args.contains_key(k) {
            return Err(format!(
                "unknown argument `{k}` (declared: {})",
                if def.args.is_empty() {
                    "none".to_string()
                } else {
                    def.args.keys().cloned().collect::<Vec<_>>().join(", ")
                }
            ));
        }
    }
    for (k, spec) in &def.args {
        match supplied.get(k).or(spec.default.as_ref()) {
            Some(v) => {
                out.insert(k.clone(), v.clone());
            }
            None if spec.required => return Err(format!("missing required argument `{k}`")),
            None => {
                out.insert(k.clone(), Value::Null);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Static validation

const ROOTS: &[&str] = &["args", "vars", "steps", "consts", "budget", "now", "run"];

struct Ctx<'a> {
    def: &'a Definition,
    ids: BTreeSet<String>,
    errs: Vec<String>,
    count: usize,
}

/// Check a definition without running it. Returns every problem found.
pub fn validate(def: &Definition) -> Vec<String> {
    let mut c = Ctx {
        def,
        ids: BTreeSet::new(),
        errs: vec![],
        count: 0,
    };
    if def.name.is_empty()
        || !def
            .name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        c.errs
            .push("`name` must be non-empty and use only letters, digits, `-` and `_`".into());
    }
    if def.steps.is_empty() {
        c.errs.push("`steps` is empty".into());
    }
    if def.limits.concurrency == 0 {
        c.errs.push("limits.concurrency must be at least 1".into());
    }
    if def.limits.max_agents == 0 {
        c.errs.push("limits.max_agents must be at least 1".into());
    }
    for (n, s) in &def.schemas {
        if !s.is_object() {
            c.errs.push(format!("schema `{n}` must be a JSON object"));
        }
    }
    collect_ids(&def.steps, &mut c);
    let mut bound: Vec<String> = vec![];
    check_steps(&def.steps, &mut c, &mut bound, 1, false);
    if let Some(r) = &def.result {
        check_expr(r, &mut c, &mut bound, "result");
    }
    if c.count > MAX_STEPS {
        c.errs.push(format!("more than {MAX_STEPS} steps"));
    }
    if serde_json::to_string(def).map(|s| s.len()).unwrap_or(0) > MAX_DEFINITION_BYTES {
        c.errs
            .push(format!("definition exceeds {MAX_DEFINITION_BYTES} bytes"));
    }
    c.errs
}

fn collect_ids(steps: &[Step], c: &mut Ctx) {
    for s in steps {
        c.count += 1;
        if let Some(id) = &s.id {
            if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
                c.errs.push(format!(
                    "step id `{id}` must use only letters, digits and `_`"
                ));
            } else if !c.ids.insert(id.clone()) {
                c.errs.push(format!("duplicate step id `{id}`"));
            }
        }
        if let Some(b) = &s.steps {
            collect_ids(b, c);
        }
        for br in s.branches.iter().flatten() {
            if let Some(id) = &br.id {
                // Branch ids only name the branch; they share the id namespace to stay unambiguous.
                if !c.ids.insert(id.clone()) {
                    c.errs.push(format!("duplicate step id `{id}`"));
                }
            }
            collect_ids(&br.steps, c);
        }
    }
}

fn check_expr(e: &Value, c: &mut Ctx, bound: &mut Vec<String>, at: &str) {
    let (mut refs, mut problems) = (vec![], vec![]);
    expr::lint(e, bound, &mut refs, &mut problems);
    for p in problems {
        c.errs.push(format!("{at}: {p}"));
    }
    for r in refs {
        if !ROOTS.contains(&r.root.as_str()) {
            c.errs.push(format!("{at}: unknown name `{}`", r.root));
            continue;
        }
        match (r.root.as_str(), r.first) {
            ("steps", Some(id)) if !c.ids.contains(&id) => c
                .errs
                .push(format!("{at}: `steps.{id}` refers to no step with that id")),
            ("args", Some(a)) if !c.def.args.contains_key(&a) => c
                .errs
                .push(format!("{at}: `args.{a}` is not a declared argument")),
            ("consts", Some(k)) if !c.def.consts.contains_key(&k) => {
                c.errs.push(format!("{at}: `consts.{k}` is not defined"))
            }
            _ => {}
        }
    }
}

fn need(c: &mut Ctx, at: &str, kind: &str, field: &str, present: bool) {
    if !present {
        c.errs.push(format!("{at}: `{kind}` step needs `{field}`"));
    }
}

fn check_steps(steps: &[Step], c: &mut Ctx, bound: &mut Vec<String>, depth: usize, in_loop: bool) {
    if depth > MAX_DEPTH {
        c.errs.push(format!("steps nested deeper than {MAX_DEPTH}"));
        return;
    }
    for (i, s) in steps.iter().enumerate() {
        let at = format!("step {}", s.id_or(i));
        let k = s.kind.as_str();
        if !KINDS.contains(&k) {
            c.errs.push(format!(
                "{at}: unknown kind `{k}` (expected one of {})",
                KINDS.join(", ")
            ));
            continue;
        }
        if let Some(w) = &s.when {
            check_expr(w, c, bound, &format!("{at} when"));
        }
        let exprs: Vec<(&str, Option<&Value>)> = vec![
            ("prompt", s.prompt.as_ref()),
            ("label", s.label.as_ref()),
            ("over", s.over.as_ref()),
            ("yield", s.yield_.as_ref()),
            ("while", s.while_.as_ref()),
            ("message", s.message.as_ref()),
            ("title", s.title.as_ref()),
            ("body", s.body.as_ref()),
            ("key", s.key.as_ref()),
            ("value", s.value.as_ref()),
            ("default", s.default_.as_ref()),
            ("schedule", s.schedule.as_ref()),
        ];
        // `until` and `yield` may read the body's own bindings; check them with those bound.
        let mut inner_bound = bound.clone();
        if k == "foreach" {
            inner_bound.push(s.as_.clone().unwrap_or_else(|| "item".into()));
            inner_bound.push("index".into());
        }
        if k == "loop" {
            inner_bound.push("iteration".into());
        }
        for (f, e) in exprs {
            if let Some(e) = e {
                let b = if matches!(f, "yield") || (k == "loop" && f == "while") {
                    &mut inner_bound
                } else {
                    &mut *bound
                };
                check_expr(e, c, b, &format!("{at} {f}"));
            }
        }
        if let Some(u) = &s.until {
            check_expr(u, c, &mut inner_bound, &format!("{at} until"));
        }
        if let Some(v) = &s.vars {
            for (n, e) in v {
                check_expr(e, c, bound, &format!("{at} vars.{n}"));
            }
        }
        match k {
            "agent" => {
                need(c, &at, k, "prompt", s.prompt.is_some());
                if let Some(sc) = &s.schema {
                    match sc {
                        Value::String(n) if !c.def.schemas.contains_key(n) => c
                            .errs
                            .push(format!("{at}: schema `{n}` is not defined in `schemas`")),
                        Value::String(_) | Value::Object(_) => {}
                        _ => c
                            .errs
                            .push(format!("{at}: `schema` must be a name or an object")),
                    }
                }
                if let Some(e) = &s.on_error {
                    if e != "null" && e != "fail" {
                        c.errs
                            .push(format!("{at}: on_error must be `null` or `fail`"));
                    }
                }
                if let Some(p) = &s.phase {
                    let titles = c.def.phase_titles();
                    if !titles.is_empty() && !titles.contains(p) {
                        c.errs
                            .push(format!("{at}: phase `{p}` is not declared in `phases`"));
                    }
                }
            }
            "set" => need(
                c,
                &at,
                k,
                "vars",
                s.vars.as_ref().is_some_and(|v| !v.is_empty()),
            ),
            "foreach" => {
                need(c, &at, k, "over", s.over.is_some());
                let body = s.steps.as_deref().unwrap_or(&[]);
                need(c, &at, k, "steps", !body.is_empty());
                check_steps(body, c, &mut inner_bound, depth + 1, false);
            }
            "parallel" => {
                let br = s.branches.as_deref().unwrap_or(&[]);
                need(c, &at, k, "branches", !br.is_empty());
                for b in br {
                    check_steps(&b.steps, c, bound, depth + 1, false);
                }
            }
            "loop" => {
                let body = s.steps.as_deref().unwrap_or(&[]);
                need(c, &at, k, "steps", !body.is_empty());
                if s.max_iterations == Some(0) {
                    c.errs
                        .push(format!("{at}: max_iterations must be at least 1"));
                }
                check_steps(body, c, &mut inner_bound, depth + 1, true);
            }
            "break" if !in_loop => c.errs.push(format!("{at}: `break` outside a loop")),
            "log" => need(c, &at, k, "message", s.message.is_some()),
            "phase" => need(c, &at, k, "title", s.title.is_some()),
            "state_get" => need(c, &at, k, "key", s.key.is_some()),
            "state_set" => {
                need(c, &at, k, "key", s.key.is_some());
                need(c, &at, k, "value", s.value.is_some());
            }
            "cron_ensure" => need(c, &at, k, "schedule", s.schedule.is_some()),
            "notify" => need(c, &at, k, "title", s.title.is_some()),
            "approve" => need(c, &at, k, "prompt", s.prompt.is_some()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn def(v: Value) -> Definition {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn minimal_definition_validates() {
        let d = def(json!({"name":"x","steps":[{"id":"a","kind":"agent","prompt":"hi"}]}));
        assert!(validate(&d).is_empty());
        assert_eq!(d.limits.max_agents, 1000);
        assert_eq!(d.limits.concurrency, 4);
    }

    #[test]
    fn unknown_fields_are_rejected_at_parse() {
        assert!(Definition::parse(r#"{"name":"x","steps":[],"bogus":1}"#).is_err());
        assert!(Definition::parse(
            r#"{"name":"x","steps":[{"kind":"agent","prompt":"p","promt":"typo"}]}"#
        )
        .is_err());
    }

    #[test]
    fn finds_structural_problems() {
        let d = def(json!({"name":"bad name","steps":[
            {"id":"a","kind":"agent"},
            {"id":"a","kind":"nope"},
            {"kind":"break"},
            {"kind":"foreach","over":"{{args.zz}}","steps":[]},
            {"kind":"agent","prompt":"{{steps.ghost.x}} {{item.x}} {{bogus.y}}","schema":"missing"}
        ]}));
        let e = validate(&d).join("\n");
        for needle in [
            "`name` must",
            "duplicate step id `a`",
            "unknown kind `nope`",
            "`break` outside a loop",
            "`args.zz` is not a declared argument",
            "needs `steps`",
            "needs `prompt`",
            "`steps.ghost` refers to no step",
            "unknown name `item`",
            "unknown name `bogus`",
            "schema `missing` is not defined",
        ] {
            assert!(e.contains(needle), "missing `{needle}` in:\n{e}");
        }
    }

    #[test]
    fn bindings_are_scoped_to_their_binder() {
        let d = def(json!({"name":"x","consts":{"xs":[1]},"steps":[
            {"id":"each","kind":"foreach","over":"{{consts.xs}}","as":"n","steps":[
                {"id":"inner","kind":"agent","prompt":"{{n}} {{index}}"}], "yield":"{{steps.inner}}"},
            {"kind":"agent","prompt":"{{n}}"}
        ]}));
        let e = validate(&d);
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].contains("unknown name `n`"));
    }

    #[test]
    fn declared_phase_is_enforced_for_agents() {
        let d = def(json!({"name":"x","phases":["A",{"title":"B"}],"steps":[
            {"kind":"agent","prompt":"p","phase":"B"},
            {"kind":"agent","prompt":"p","phase":"C"}]}));
        let e = validate(&d);
        assert_eq!(e.len(), 1);
        assert!(e[0].contains("phase `C`"));
        assert_eq!(d.phase_titles(), ["A", "B"]);
    }

    #[test]
    fn args_resolution() {
        let d = def(
            json!({"name":"x","args":{"cr":{"required":true},"n":{"default":2}},
            "steps":[{"kind":"log","message":"{{args.cr}}"}]}),
        );
        let mut s = Map::new();
        assert!(resolve_args(&d, &s)
            .unwrap_err()
            .contains("missing required argument `cr`"));
        s.insert("cr".into(), json!("CR-1"));
        let r = resolve_args(&d, &s).unwrap();
        assert_eq!(r["n"], 2);
        s.insert("zz".into(), json!(1));
        assert!(resolve_args(&d, &s)
            .unwrap_err()
            .contains("unknown argument `zz`"));
    }

    #[test]
    fn timeout_clamp() {
        assert_eq!(clamp_run_timeout(None), 3600);
        assert_eq!(clamp_run_timeout(Some(0)), 3600);
        assert_eq!(clamp_run_timeout(Some(5)), 60);
        assert_eq!(clamp_run_timeout(Some(999_999)), 21_600);
        assert_eq!(clamp_run_timeout(Some(120)), 120);
    }

    #[test]
    fn hash_is_stable_and_content_sensitive() {
        let a = def(json!({"name":"x","steps":[{"kind":"log","message":"a"}]}));
        let b = def(json!({"name":"x","steps":[{"kind":"log","message":"b"}]}));
        assert_eq!(a.hash(), a.clone().hash());
        assert_ne!(a.hash(), b.hash());
    }
}
