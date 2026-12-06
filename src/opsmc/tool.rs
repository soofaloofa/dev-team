//! The `ops_mission_control_api` agent tool: exactly the endpoint surface the investigation SOPs
//! use, and nothing else. The human-decision and configuration routes (settings, providers, rules,
//! proposals, ingest) are refused: an agent that needs one is off-SOP. A query string is accepted on
//! GET only, a body on POST only, and a body is capped at 32 KiB.
use super::cycle::{self, ActionOutcome, CycleOpts};
use super::ledger::{self, Entry};
use super::store::{self, Update};
use super::*;
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use async_trait::async_trait;

pub const MAX_BODY_BYTES: usize = 32 * 1024;
pub const GET_PATHS: &[&str] = &[
    "/state",
    "/signals",
    "/incidents",
    "/handover",
    "/rotation",
    "/ledger",
    "/ledger/contradictions",
];
pub const POST_PATHS: &[&str] = &[
    "/dispatch",
    "/incident/transition",
    "/incident/claim",
    "/incident/action",
    "/rotation/arm",
    "/ledger",
    "/ledger/hygiene",
];

pub struct OpsApiTool {
    ctx: Ctx,
}

impl OpsApiTool {
    pub fn new() -> Self {
        OpsApiTool {
            ctx: Ctx::default_location(),
        }
    }
    pub fn with_ctx(ctx: Ctx) -> Self {
        OpsApiTool { ctx }
    }
}

/// Opt-in: offered only once an operator has configured the app (a settings file exists).
pub fn enabled() -> bool {
    Ctx::default_location().settings().exists()
}

fn query_param(q: &str, key: &str) -> Option<String> {
    q.split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(String::from)
}

/// The whole API as a pure function so tests can drive it without a model.
pub fn api_call(
    ctx: &Ctx,
    method: &str,
    path: &str,
    query: &str,
    body_json: &str,
) -> std::result::Result<Value, String> {
    let method = method.to_uppercase();
    let path = path.trim();
    let allowed = match method.as_str() {
        "GET" => GET_PATHS.contains(&path),
        "POST" => POST_PATHS.contains(&path),
        _ => return Err(format!("method {method} is not supported")),
    };
    if !allowed {
        return Err(format!("{method} {path} is not on the agent surface (human-decision and configuration routes are refused)"));
    }
    if method == "GET" && !body_json.trim().is_empty() {
        return Err("a body is only accepted on POST".into());
    }
    if method == "POST" && !query.trim().is_empty() {
        return Err("a query string is only accepted on GET".into());
    }
    if body_json.len() > MAX_BODY_BYTES {
        return Err(format!("body exceeds {MAX_BODY_BYTES} bytes"));
    }
    let body: Value = if body_json.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(body_json).map_err(|e| format!("body_json is not JSON: {e}"))?
    };
    if !body.is_object() {
        return Err("body_json must be a JSON object".into());
    }
    let e = |x: anyhow::Error| x.to_string();
    match (method.as_str(), path) {
        ("GET", "/state") => Ok(cmd::state_json(ctx)),
        ("GET", "/signals") => {
            let st = Settings::load(ctx);
            let p = cycle::poll_all(ctx, &st);
            let mut buckets: std::collections::BTreeMap<&str, Vec<&Signal>> = Default::default();
            for sig in &p.signals {
                buckets.entry(sig.state.as_str()).or_default().push(sig);
            }
            Ok(json!({"signals": buckets, "errors": p.errors}))
        }
        ("GET", "/incidents") => {
            let ix = store::read_index(ctx);
            if let Some(id) = query_param(query, "id") {
                let i = ix
                    .get(&id)
                    .ok_or_else(|| format!("unknown incident {id}"))?;
                return Ok(json!({"incidents": [i], "log": store::read_log(ctx, &id)}));
            }
            let status = query_param(query, "status");
            let mut rows: Vec<&store::Incident> = ix
                .values()
                .filter(|i| {
                    status
                        .as_deref()
                        .map(|s| s == i.status)
                        .unwrap_or(i.is_open())
                })
                .collect();
            rows.sort_by(|a, b| b.claimed_at.cmp(&a.claimed_at));
            let total = rows.len();
            rows.truncate(200);
            Ok(json!({"incidents": rows, "total": total, "truncated": total > 200}))
        }
        ("GET", "/handover") => Ok(cycle::handover(ctx)),
        ("GET", "/rotation") => {
            let st = Settings::load(ctx);
            let (a, b, d) = st.sweep_windows();
            let shift = match on_shift(&ctx.rotation(), Utc::now()) {
                OnShift::NoSchedule => json!({"state": "no_schedule"}),
                OnShift::Yes(w) => json!({"state": "on_shift", "who": w}),
                OnShift::No => json!({"state": "off_shift"}),
                OnShift::Fault(e) => json!({"state": "fault", "error": e}),
            };
            Ok(
                json!({"shift": shift, "sweep": {"stale_after_secs": a, "needs_human_stale_after_secs": b, "needs_human_derived": d}}),
            )
        }
        ("GET", "/ledger") => {
            Ok(json!({"entries": ledger::read_entries(ctx), "stats": ledger::stats(ctx)}))
        }
        ("GET", "/ledger/contradictions") => {
            Ok(json!({"contradictions": ledger::find_contradictions(&ledger::read_entries(ctx))}))
        }
        ("POST", "/dispatch") => {
            let max = body
                .get("max_claims")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let r = cycle::run_cycle(
                ctx,
                CycleOpts {
                    max_claims: max,
                    now: Utc::now(),
                },
            )
            .map_err(e)?;
            let mut v = r.to_json();
            v["briefs"] = Value::Array(r.claimed.iter().map(|c| json!({"incident_id": c.incident.incident_id, "brief": cycle::investigation_brief(c)})).collect());
            Ok(v)
        }
        ("POST", "/incident/transition") => {
            let id = s(&body, "id").ok_or("`id` is required")?;
            let status = s(&body, "status").ok_or("`status` is required")?;
            let u = Update {
                diagnosis: s(&body, "diagnosis"),
                resolution: s(&body, "resolution"),
                blocked_reason: s(&body, "blocked_reason"),
                ..Default::default()
            };
            let i = store::transition(ctx, &id, Some(&status), u).map_err(e)?;
            Ok(json!({"incident": i}))
        }
        ("POST", "/incident/claim") => {
            // A manual claim authorizes against the PROVIDER's signal, never the caller's text.
            let sid = s(&body, "signal_id").ok_or("`signal_id` is required")?;
            let st = Settings::load(ctx);
            let p = cycle::poll_all(ctx, &st);
            let sig = p
                .signals
                .iter()
                .find(|x| x.id == sid)
                .ok_or_else(|| format!("no signal {sid:?} from any configured source"))?;
            if sig.state != STATE_FIRING {
                return Err(format!("signal {sid} is {}, not firing", sig.state));
            }
            let mode = effective_mode(
                &st.operating_mode,
                st.matching_rule(sig).map(|r| r.mode.as_str()),
            );
            match store::claim(ctx, sig, mode, "operator").map_err(e)? {
                Some(i) => Ok(json!({"incident": i})),
                None => Err(format!("signal {sid} is already owned by an open incident")),
            }
        }
        ("POST", "/incident/action") => {
            let id = s(&body, "id").ok_or("`id` is required")?;
            let action = s(&body, "action").ok_or("`action` is required")?;
            let note = s(&body, "note").unwrap_or_default();
            match cycle::authorize_action(ctx, &id, &action, &note, body.get("duration_secs"))
                .map_err(e)?
            {
                ActionOutcome::Executed(v) => Ok(v),
                ActionOutcome::Refused(why) => Err(format!("refused: {why}")),
            }
        }
        ("POST", "/rotation/arm") => Err(
            "arming is not part of the headless port: the rotation is a file the operator edits"
                .into(),
        ),
        ("POST", "/ledger") => {
            let pattern = s(&body, "pattern").unwrap_or_default();
            let fix = s(&body, "fix").unwrap_or_default();
            if pattern.trim().is_empty() || fix.trim().is_empty() {
                return Err("`pattern` and `fix` are required".into());
            }
            let fps: Vec<String> = body
                .get("fingerprints")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            // miss_count / last_miss / use_count are never read from a body.
            let ent = Entry::create(
                &pattern,
                &fix,
                fps,
                s(&body, "confidence").as_deref().unwrap_or("medium"),
                s(&body, "trust").as_deref().unwrap_or("observed"),
            );
            let out = ledger::upsert(ctx, ent).map_err(e)?;
            Ok(json!({"entry": out}))
        }
        ("POST", "/ledger/hygiene") => {
            let r = ledger::hygiene(ctx, Utc::now()).map_err(e)?;
            let pruned = store::prune_closed(ctx, store::MAX_CLOSED_INCIDENTS).map_err(e)?;
            Ok(json!({"ledger": r, "incidents_pruned": pruned}))
        }
        _ => Err("unreachable route".into()),
    }
}

#[async_trait]
impl ExtraTool for OpsApiTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ops_mission_control_api".into(),
            description: "Ops Mission Control API (the incident board and knowledge ledger). Paths are relative. GET: /state /signals /incidents (query id=INV-N) /handover /rotation /ledger /ledger/contradictions. POST: /dispatch /incident/transition /incident/claim /incident/action /ledger /ledger/hygiene. Anything else is refused. Never call this API over raw HTTP.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "method": {"type": "string", "enum": ["GET", "POST"]},
                    "path": {"type": "string"},
                    "query": {"type": "string", "description": "GET only, e.g. id=INV-42"},
                    "body_json": {"type": "string", "description": "POST only: a JSON object, at most 32 KiB"}
                },
                "required": ["method", "path"]
            }),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let g = |k: &str| {
            input
                .get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let ctx = self.ctx.clone();
        let (m, p, q, b) = (g("method"), g("path"), g("query"), g("body_json"));
        let r = tokio::task::spawn_blocking(move || api_call(&ctx, &m, &p, &q, &b)).await;
        match r {
            Ok(Ok(v)) => ToolOutput::ok(crate::redact::redact(
                &serde_json::to_string_pretty(&v).unwrap_or_default(),
            )),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(format!("ops api task failed: {e}")),
        }
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    fn ctx() -> (tempfile::TempDir, Ctx) {
        let d = tempfile::tempdir().unwrap();
        let c = Ctx::new(d.path());
        (d, c)
    }

    #[test]
    fn only_the_sop_surface_is_reachable() {
        let (_d, c) = ctx();
        for (m, p) in [
            ("GET", "/settings"),
            ("POST", "/settings"),
            ("POST", "/incident/propose"),
            ("GET", "/proposals"),
            ("GET", "/providers"),
            ("POST", "/webhook"),
            ("GET", "/incident"),
            ("GET", "/../etc/passwd"),
            ("DELETE", "/state"),
        ] {
            let e = api_call(&c, m, p, "", "").unwrap_err();
            assert!(
                e.contains("not on the agent surface") || e.contains("not supported"),
                "{m} {p}: {e}"
            );
        }
        assert!(api_call(&c, "GET", "/state", "", "{}")
            .unwrap_err()
            .contains("only accepted on POST"));
        assert!(api_call(&c, "POST", "/ledger/hygiene", "x=1", "")
            .unwrap_err()
            .contains("only accepted on GET"));
        let big = format!("{{\"a\":\"{}\"}}", "x".repeat(MAX_BODY_BYTES));
        assert!(api_call(&c, "POST", "/ledger", "", &big)
            .unwrap_err()
            .contains("exceeds"));
        assert!(api_call(&c, "POST", "/ledger", "", "[1]")
            .unwrap_err()
            .contains("object"));
    }

    #[test]
    fn dispatch_incident_transition_and_ledger_flow() {
        let (_d, c) = ctx();
        cycle::ingest(
            &c,
            r#"{"source":"cw","id":"a","title":"Disk 91% full on host","state":"ALARM"}"#,
            "",
        )
        .unwrap();
        let v = api_call(&c, "POST", "/dispatch", "", r#"{"max_claims": 1}"#).unwrap();
        assert_eq!(v["claimed"][0]["incident_id"], "INV-1");
        assert!(v["briefs"][0]["brief"]
            .as_str()
            .unwrap()
            .contains("Incident INV-1"));
        let g = api_call(&c, "GET", "/incidents", "id=INV-1", "").unwrap();
        assert_eq!(g["incidents"][0]["status"], "dispatched");
        let fp = g["incidents"][0]["signal"]["fingerprint"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(api_call(
            &c,
            "POST",
            "/incident/transition",
            "",
            r#"{"id":"INV-1","status":"escalated"}"#
        )
        .unwrap_err()
        .contains("illegal transition"));
        api_call(
            &c,
            "POST",
            "/incident/transition",
            "",
            r#"{"id":"INV-1","status":"investigating","diagnosis":"logs"}"#,
        )
        .unwrap();
        api_call(
            &c,
            "POST",
            "/incident/transition",
            "",
            r#"{"id":"INV-1","status":"resolved","resolution":"rotated logs"}"#,
        )
        .unwrap();
        let body = json!({"pattern": "disk fills", "fix": "rotate logs", "fingerprints": [fp], "confidence": "high", "trust": "verified", "miss_count": 0, "use_count": 99}).to_string();
        let l = api_call(&c, "POST", "/ledger", "", &body).unwrap();
        assert_eq!(
            l["entry"]["use_count"], 0,
            "counters are never read from a body"
        );
        let all = api_call(&c, "GET", "/ledger", "", "").unwrap();
        assert_eq!(all["stats"]["total"], 1);
        assert!(api_call(&c, "POST", "/ledger", "", r#"{"pattern":"x"}"#).is_err());
        assert!(api_call(&c, "GET", "/incidents", "id=INV-404", "").is_err());
        let h = api_call(&c, "GET", "/handover", "", "").unwrap();
        assert!(h["text"].as_str().unwrap().contains("Shift handover"));
    }

    #[test]
    fn a_re_post_cannot_launder_away_a_recorded_miss() {
        let (_d, c) = ctx();
        let body = r#"{"pattern":"p","fix":"f","confidence":"high","trust":"verified"}"#;
        let l = api_call(&c, "POST", "/ledger", "", body).unwrap();
        let id = l["entry"]["entry_id"].as_str().unwrap().to_string();
        ledger::record_miss(&c, &id).unwrap();
        let again = api_call(&c, "POST", "/ledger", "", body).unwrap();
        assert_eq!(again["entry"]["miss_count"], 1);
    }

    #[test]
    fn manual_claim_authorizes_against_the_providers_signal() {
        let (_d, c) = ctx();
        // Nothing from any provider: a caller cannot conjure a signal by naming it.
        assert!(api_call(
            &c,
            "POST",
            "/incident/claim",
            "",
            r#"{"signal_id":"cw:a","title":"forged"}"#
        )
        .is_err());
        cycle::ingest(
            &c,
            r#"{"source":"cw","id":"a","title":"real","state":"firing"}"#,
            "",
        )
        .unwrap();
        cycle::ingest(
            &c,
            r#"{"source":"cw","id":"b","title":"settled","state":"ok"}"#,
            "",
        )
        .unwrap();
        assert!(
            api_call(&c, "POST", "/incident/claim", "", r#"{"signal_id":"cw:b"}"#)
                .unwrap_err()
                .contains("not firing")
        );
        let v = api_call(&c, "POST", "/incident/claim", "", r#"{"signal_id":"cw:a"}"#).unwrap();
        assert_eq!(v["incident"]["claimed_by"], "operator");
        assert_eq!(v["incident"]["signal"]["title"], "real");
        assert!(
            api_call(&c, "POST", "/incident/claim", "", r#"{"signal_id":"cw:a"}"#)
                .unwrap_err()
                .contains("already owned")
        );
    }

    #[test]
    fn actions_go_through_the_gate_and_arming_is_not_ported() {
        let (_d, c) = ctx();
        cycle::ingest(
            &c,
            r#"{"source":"cw","id":"a","title":"t","state":"firing"}"#,
            "",
        )
        .unwrap();
        api_call(&c, "POST", "/dispatch", "", "").unwrap();
        let e = api_call(
            &c,
            "POST",
            "/incident/action",
            "",
            r#"{"id":"INV-1","action":"resolve"}"#,
        )
        .unwrap_err();
        assert!(e.starts_with("refused: mode is observe"), "{e}");
        assert!(api_call(&c, "POST", "/rotation/arm", "", "").is_err());
        assert_eq!(
            api_call(&c, "GET", "/rotation", "", "").unwrap()["shift"]["state"],
            "no_schedule"
        );
        let sg = api_call(&c, "GET", "/signals", "", "").unwrap();
        assert!(sg["signals"].is_object());
    }

    #[tokio::test]
    async fn the_tool_wraps_the_api_and_redacts() {
        let (_d, c) = ctx();
        cycle::ingest(&c, r#"{"source":"cw","id":"a","title":"leaked AKIAABCDEFGHIJKLMNOP key","state":"firing"}"#, "").unwrap();
        let t = OpsApiTool::with_ctx(c);
        assert_eq!(t.spec().name, "ops_mission_control_api");
        assert!(!t.read_only());
        let r = t.call(json!({"method": "POST", "path": "/dispatch"})).await;
        assert!(!r.is_error);
        assert!(!r.content.contains("AKIAABCDEFGHIJKLMNOP"), "{}", r.content);
        let bad = t.call(json!({"method": "GET", "path": "/settings"})).await;
        assert!(bad.is_error);
    }
}
