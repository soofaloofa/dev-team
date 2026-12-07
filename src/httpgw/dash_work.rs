//! Work routes of the app API: the task queue, multi-step task runs and declarative workflows.
//! See `dash_app.rs` for the route summary and `docs/DASHBOARD_API.md` for shapes.
use super::dash_app::{
    bad, body_obj, clip, coded, home, internal, not_found, q_usize, str_of, text_of,
};
use super::http::{Request, Response};
use super::Gateway;
use crate::taskq::{ListFilter, NewTask, SideEffect, TaskQ, TaskRecord};
use crate::taskrunner::{Control, TaskRunner, TaskSpec, TaskState};
use crate::workflows::runner::{RunOptions, Runner};
use crate::workflows::store::Store;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

fn tasks_dir(gw: &Gateway) -> PathBuf {
    home(gw).join("tasks")
}

fn open_queue(gw: &Gateway) -> Result<TaskQ, Response> {
    TaskQ::open(&tasks_dir(gw).join("taskq.db")).map_err(internal)
}

fn agent_runner(gw: &Gateway) -> Arc<dyn crate::cron::AgentRunner> {
    Arc::new(crate::cli::EngineRunner {
        engine: gw.engine.clone(),
        cwd: gw.cwd.clone(),
    })
}

fn run_manager(gw: &Gateway) -> TaskRunner {
    TaskRunner::new(agent_runner(gw), tasks_dir(gw))
}

fn ts_rfc(secs: f64) -> String {
    chrono::DateTime::from_timestamp_millis((secs * 1000.0) as i64)
        .map(|d| d.to_rfc3339())
        .unwrap_or_default()
}

fn queue_row(t: &TaskRecord) -> Value {
    let p = &t.params;
    json!({
        "id": t.id, "source": "queue", "kind": t.kind, "lane": t.lane,
        "title": clip(p["prompt"].as_str().unwrap_or(&t.kind), 120),
        "state": t.state, "agent": p["agent"], "attempts": t.attempts, "max_attempts": t.max_attempts,
        "next_run_at": t.next_run_at.map(ts_rfc),
        "created_at": ts_rfc(t.created_at), "updated_at": ts_rfc(t.updated_at),
        "has_result": t.result_ref.is_some(),
    })
}

fn status_str(st: &TaskState) -> String {
    serde_json::to_value(st.status)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

fn run_row(st: &TaskState) -> Value {
    let done = st
        .steps
        .iter()
        .filter(|s| s.status == crate::taskrunner::StepStatus::Done)
        .count();
    json!({
        "id": st.id, "source": "run",
        "title": clip(st.spec.title.as_deref().unwrap_or(&st.spec.goal), 120),
        "state": status_str(st), "agent": st.spec.agent,
        "steps_done": done, "steps_total": st.steps.len(), "error": st.error,
        "created_at": st.created.to_rfc3339(), "updated_at": st.updated.to_rfc3339(),
    })
}

fn list_tasks(gw: &Gateway, req: &Request) -> Response {
    let limit = q_usize(req, "limit", 100, 500);
    let state = req.query.get("state").filter(|s| !s.is_empty()).cloned();
    let source = req.query.get("source").filter(|s| !s.is_empty()).cloned();
    let mut rows: Vec<Value> = vec![];
    let mut counts = serde_json::Map::new();
    if source.as_deref() != Some("run") {
        let q = match open_queue(gw) {
            Ok(q) => q,
            Err(r) => return r,
        };
        let f = ListFilter::default();
        match q.list_filtered(&f, 1000) {
            Ok(v) => rows.extend(v.iter().map(queue_row)),
            Err(e) => return internal(e),
        }
        for (s, n) in q.counts().unwrap_or_default() {
            counts.insert(s, json!(n));
        }
    }
    if source.as_deref() != Some("queue") {
        for st in run_manager(gw).list().unwrap_or_default() {
            let s = status_str(&st);
            let c = counts.entry(s).or_insert(json!(0));
            *c = json!(c.as_i64().unwrap_or(0) + 1);
            rows.push(run_row(&st));
        }
    }
    if let Some(s) = &state {
        rows.retain(|r| r["state"].as_str() == Some(s));
    }
    rows.sort_by(|a, b| {
        b["updated_at"]
            .as_str()
            .unwrap_or("")
            .cmp(a["updated_at"].as_str().unwrap_or(""))
    });
    rows.truncate(limit);
    Response::json(200, &json!({"tasks": rows, "counts": counts}))
}

fn show_task(gw: &Gateway, id: &str) -> Response {
    let q = match open_queue(gw) {
        Ok(q) => q,
        Err(r) => return r,
    };
    if let Ok(Some(t)) = q.get(id) {
        let events: Vec<Value> = q
            .events(&t.id)
            .unwrap_or_default()
            .into_iter()
            .map(|(k, d)| json!({"kind": k, "data": d}))
            .collect();
        let result = t
            .result_ref
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok());
        let mut row = queue_row(&t);
        row["record"] = serde_json::to_value(&t).unwrap_or(Value::Null);
        row["events"] = json!(events);
        row["result"] = json!(result.map(|r| clip(&r, 64 * 1024)));
        return Response::json(200, &row);
    }
    match run_manager(gw).status(id) {
        Ok(st) => {
            let pending: Vec<Value> = crate::taskrunner::pending_approvals(&tasks_dir(gw))
                .into_iter()
                .filter(|(tid, _, _)| tid == &st.id)
                .map(|(_, n, title)| json!({"step": n, "title": title}))
                .collect();
            let mut row = run_row(&st);
            row["state_detail"] = serde_json::to_value(&st).unwrap_or(Value::Null);
            row["pending_approvals"] = json!(pending);
            Response::json(200, &row)
        }
        Err(_) => not_found("task"),
    }
}

fn create_task(gw: &Gateway, req: &Request, claims: &Option<super::auth::Claims>) -> Response {
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mode = match str_of(&b, "mode") {
        Ok(m) => m.map(String::from),
        Err(r) => return r,
    };
    let run_mode = match mode.as_deref() {
        Some("run") => true,
        Some("queue") => false,
        None => b.contains_key("goal") && !b.contains_key("prompt"),
        Some(_) => return bad("invalid_mode", "`mode` must be queue or run"),
    };
    let agent = match str_of(&b, "agent") {
        Ok(a) => a
            .filter(|a| !a.trim().is_empty())
            .unwrap_or("dev-team")
            .trim()
            .to_string(),
        Err(r) => return r,
    };
    if !agent.starts_with(crate::crews::PREFIX) && gw.engine.load_agent(&gw.cwd, &agent).is_err() {
        return bad("unknown_agent", &format!("no agent `{agent}`"));
    }
    let cwd = match str_of(&b, "cwd") {
        Ok(None) | Ok(Some("")) => gw.cwd.clone(),
        Ok(Some(p)) => match PathBuf::from(p).canonicalize() {
            Ok(c) if c.is_dir() && c.starts_with(&gw.cwd) => c,
            _ => {
                return bad(
                    "invalid_cwd",
                    "cwd must be an existing directory inside the gateway's working root",
                )
            }
        },
        Err(r) => return r,
    };
    if run_mode {
        let goal = match text_of(&b, "goal").or_else(|_| text_of(&b, "prompt")) {
            Ok(g) => crate::redact::redact(&g),
            Err(_) => return bad("missing_goal", "`goal` is required for a task run"),
        };
        let mut spec = TaskSpec::new(goal, cwd);
        spec.agent = agent;
        match str_of(&b, "title") {
            Ok(t) => {
                spec.title = t
                    .filter(|t| !t.trim().is_empty())
                    .map(|t| clip(t.trim(), 80))
            }
            Err(r) => return r,
        }
        match str_of(&b, "validate") {
            Ok(Some(v)) if !v.trim().is_empty() => {
                // A validation command is a shell command that skips the approval gate.
                if !super::dash_app::is_master(claims) {
                    return coded(
                        403,
                        "owner_only",
                        "validation commands can only be set with the master API token",
                    );
                }
                spec.validate = Some(v.to_string());
            }
            Ok(_) => {}
            Err(r) => return r,
        }
        let dir = tasks_dir(gw);
        let inbox = Arc::new(crate::notify::Notifier::new(gw.dash.paths().notify));
        let tr = Arc::new(
            run_manager(gw)
                .with_notify(crate::task_cmd::notifier_into(inbox))
                .with_approval(crate::taskrunner::file_approval(
                    dir,
                    std::time::Duration::from_secs(1800),
                    Arc::new(|m| tracing::info!("{m}")),
                )),
        );
        let broker = gw.broker.clone();
        let on_done: Box<dyn FnOnce(&TaskState) + Send> = Box::new(move |st| {
            broker.publish(json!({"type": "task_done", "id": st.id, "state": status_str(st)}));
        });
        return match tr.start(spec, Some(on_done)) {
            Ok(id) => Response::json(202, &json!({"ok": true, "id": id, "source": "run"})),
            Err(e) => coded(409, "run_refused", &format!("{e:#}")),
        };
    }
    let prompt = match text_of(&b, "prompt") {
        Ok(p) => crate::redact::redact(&p),
        Err(r) => return r,
    };
    let mut params = json!({"agent": agent, "prompt": prompt, "cwd": cwd.to_string_lossy()});
    match str_of(&b, "model") {
        Ok(Some(m)) if !m.trim().is_empty() => params["model"] = json!(m.trim()),
        Ok(_) => {}
        Err(r) => return r,
    }
    let run_at = match str_of(&b, "run_at") {
        Ok(Some(s)) if !s.trim().is_empty() => {
            match crate::cron::parse_time_in(s, crate::cron::JobTz::Local, chrono::Utc::now()) {
                Ok(t) => Some(t.timestamp_millis() as f64 / 1000.0),
                Err(e) => return bad("invalid_run_at", &format!("{e:#}")),
            }
        }
        Ok(_) => None,
        Err(r) => return r,
    };
    let max_attempts = match b.get("max_attempts") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64().filter(|n| (1..=10).contains(n)) {
            Some(n) => Some(n as u32),
            None => return bad("invalid_max_attempts", "`max_attempts` must be 1..=10"),
        },
    };
    let key = match str_of(&b, "idempotency_key") {
        Ok(k) => k.filter(|k| !k.is_empty()).map(String::from),
        Err(r) => return r,
    };
    let q = match open_queue(gw) {
        Ok(q) => q,
        Err(r) => return r,
    };
    let idem = b
        .get("idempotent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match q.accept(NewTask {
        kind: "agent".into(),
        lane: None,
        params,
        idempotency_key: key,
        side_effect: Some(if idem {
            SideEffect::Idempotent
        } else {
            SideEffect::Unknown
        }),
        max_attempts,
        run_at,
    }) {
        Ok(t) => Response::json(
            201,
            &json!({"ok": true, "id": t.id, "source": "queue", "task": queue_row(&t)}),
        ),
        Err(e) => bad("enqueue_failed", &format!("{e:#}")),
    }
}

fn cancel_task(gw: &Gateway, id: &str) -> Response {
    let q = match open_queue(gw) {
        Ok(q) => q,
        Err(r) => return r,
    };
    if let Ok(Some(t)) = q.get(id) {
        return match q.cancel(&t.id) {
            Ok(true) => Response::json(200, &json!({"ok": true, "id": t.id, "state": "cancelled"})),
            Ok(false) => coded(
                409,
                "already_finished",
                &format!("task {} is already {}", t.id, t.state),
            ),
            Err(e) => internal(e),
        };
    }
    let tr = run_manager(gw);
    match tr.request(id, Control::Cancel) {
        Ok(st) => Response::json(
            200,
            &json!({"ok": true, "id": st.id, "state": status_str(&st)}),
        ),
        Err(e) => {
            let m = format!("{e:#}");
            if m.contains("no such task") {
                not_found("task")
            } else {
                coded(409, "already_finished", &m)
            }
        }
    }
}

fn task_approval(gw: &Gateway, req: &Request, id: &str) -> Response {
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(step) = b.get("step").and_then(Value::as_u64) else {
        return bad("missing_step", "`step` (number) is required");
    };
    let Some(approve) = b.get("approve").and_then(Value::as_bool) else {
        return bad("missing_approve", "`approve` (boolean) is required");
    };
    let Ok(st) = run_manager(gw).status(id) else {
        return not_found("task run");
    };
    let pending = crate::taskrunner::pending_approvals(&tasks_dir(gw));
    if !pending
        .iter()
        .any(|(t, n, _)| *t == st.id && u64::from(*n) == step)
    {
        return coded(
            409,
            "no_pending_approval",
            "no approval is pending for that step",
        );
    }
    match crate::taskrunner::decide_approval(&tasks_dir(gw), &st.id, step as u32, approve) {
        Ok(()) => Response::json(200, &json!({"ok": true, "approved": approve})),
        Err(e) => internal(e),
    }
}

// ---------------------------------------------------------------------------------------------
// workflows

fn wf_store(gw: &Gateway) -> Store {
    Store::new(home(gw).join("workflows"))
}

fn list_workflows(gw: &Gateway) -> Response {
    let store = wf_store(gw);
    let rows: Vec<Value> = store
        .list(&gw.cwd)
        .into_iter()
        .map(|(name, source, description)| {
            let def = store.find(&name, &gw.cwd).ok();
            json!({
                "name": name, "source": source, "description": description,
                "args": def.as_ref().map(|d| serde_json::to_value(&d.args).unwrap_or(Value::Null)),
                "phases": def.as_ref().map(|d| d.phase_titles()),
                "steps": def.as_ref().map(|d| d.steps.len()),
                "valid": def.is_some(),
            })
        })
        .collect();
    Response::json(200, &json!({"workflows": rows}))
}

async fn run_workflow(gw: &Arc<Gateway>, req: &Request, name: &str) -> Response {
    let store = wf_store(gw);
    let def = match store.find(name, &gw.cwd) {
        Ok(d) => d,
        Err(_) => return not_found("workflow"),
    };
    let b = match body_obj(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut opts = RunOptions::new(&gw.cwd);
    match b.get("args") {
        None | Some(Value::Null) => {}
        Some(Value::Object(a)) => opts.args = a.clone(),
        Some(_) => return bad("invalid_args", "`args` must be an object"),
    }
    if let Err(e) = crate::workflows::resolve_args(&def, &opts.args) {
        return bad("invalid_args", &e);
    }
    opts.budget_total = b.get("budget").and_then(Value::as_u64);
    opts.timeout = b
        .get("timeout")
        .and_then(Value::as_u64)
        .map(|t| std::time::Duration::from_secs(crate::workflows::clamp_run_timeout(Some(t))));
    let cancel = opts.cancel.clone();
    let ports = Arc::new(crate::workflows::ports::LocalPorts::default_location(
        gw.cwd.clone(),
        None,
    ));
    let runner = Runner::new(agent_runner(gw), ports, wf_store(gw));
    let before: std::collections::HashSet<String> =
        store.list_runs().into_iter().map(|r| r.run_id).collect();
    let g2 = gw.clone();
    let cancel2 = cancel.clone();
    let handle = tokio::spawn(async move {
        let r = runner.start(&def, opts).await;
        if let Ok(s) = &r {
            g2.dash.app.wf_cancel.lock().unwrap().remove(&s.run_id);
            g2.broker.publish(
                json!({"type": "workflow_done", "run_id": s.run_id, "status": s.status.as_str()}),
            );
        }
        let _ = cancel2;
        r
    });
    for _ in 0..40 {
        if let Some(r) = store
            .list_runs()
            .into_iter()
            .find(|r| !before.contains(&r.run_id))
        {
            if !handle.is_finished() {
                gw.dash
                    .app
                    .wf_cancel
                    .lock()
                    .unwrap()
                    .insert(r.run_id.clone(), cancel);
            }
            return Response::json(
                202,
                &json!({"ok": true, "run_id": r.run_id, "name": r.name}),
            );
        }
        if handle.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    match handle.await {
        Ok(Ok(s)) => Response::json(
            202,
            &json!({"ok": true, "run_id": s.run_id, "status": s.status.as_str()}),
        ),
        Ok(Err(e)) => bad("run_failed", &format!("{e:#}")),
        Err(e) => internal(anyhow::anyhow!("workflow task failed: {e}")),
    }
}

fn run_summary(r: &crate::workflows::store::RunRecord) -> Value {
    json!({
        "run_id": r.run_id, "name": r.name, "status": r.status.as_str(),
        "started": r.started, "finished": r.finished, "error": r.error,
        "args": r.args, "budget_total": r.budget_total,
    })
}

fn list_runs(gw: &Gateway, req: &Request) -> Response {
    let limit = q_usize(req, "limit", 50, 500);
    let runs: Vec<Value> = wf_store(gw)
        .list_runs()
        .iter()
        .take(limit)
        .map(run_summary)
        .collect();
    Response::json(200, &json!({"runs": runs}))
}

fn show_run(gw: &Gateway, id: &str) -> Response {
    let store = wf_store(gw);
    let Ok(rid) = store.resolve_run(id) else {
        return not_found("workflow run");
    };
    let Ok(r) = store.load_run(&rid) else {
        return not_found("workflow run");
    };
    let calls: Vec<Value> = store
        .load_calls(&rid)
        .into_values()
        .map(|c| serde_json::to_value(&c).unwrap_or(Value::Null))
        .collect();
    let events = store.load_events(&rid);
    let tail = events.len().saturating_sub(500);
    let mut v = run_summary(&r);
    v["result"] = json!(r.result);
    v["phases"] = json!(r.definition.phase_titles());
    v["calls"] = json!(calls);
    v["events"] = json!(&events[tail..]);
    v["cancellable"] = json!(gw.dash.app.wf_cancel.lock().unwrap().contains_key(&rid));
    Response::json(200, &v)
}

fn cancel_run(gw: &Gateway, id: &str) -> Response {
    let store = wf_store(gw);
    let Ok(rid) = store.resolve_run(id) else {
        return not_found("workflow run");
    };
    let finished = store
        .load_run(&rid)
        .is_ok_and(|r| r.status != crate::workflows::store::RunStatus::Running);
    if finished {
        gw.dash.app.wf_cancel.lock().unwrap().remove(&rid);
        return coded(409, "not_running", "that workflow run already finished");
    }
    match gw.dash.app.wf_cancel.lock().unwrap().get(&rid) {
        Some(c) => {
            c.cancel();
            Response::json(200, &json!({"ok": true, "run_id": rid}))
        }
        None => coded(
            409,
            "not_running",
            "this gateway is not running that workflow",
        ),
    }
}

pub(super) async fn dispatch(
    gw: &Arc<Gateway>,
    req: &Request,
    m: &str,
    pattern: &str,
    caps: &[String],
    claims: &Option<super::auth::Claims>,
) -> Option<Response> {
    let id = caps.first().cloned().unwrap_or_default();
    Some(match (m, pattern) {
        ("GET", "/api/tasks") => list_tasks(gw, req),
        ("GET", "/api/tasks/{id}") => show_task(gw, &id),
        ("POST", "/api/tasks") => create_task(gw, req, claims),
        ("POST", "/api/tasks/{id}/cancel") => cancel_task(gw, &id),
        ("POST", "/api/tasks/{id}/approval") => task_approval(gw, req, &id),
        ("GET", "/api/workflows") => list_workflows(gw),
        ("GET", "/api/workflows/runs") => list_runs(gw, req),
        ("GET", "/api/workflows/runs/{id}") => show_run(gw, &id),
        ("POST", "/api/workflows/runs/{id}/cancel") => cancel_run(gw, &id),
        ("POST", "/api/workflows/{name}/run") => run_workflow(gw, req, &id).await,
        _ => return None,
    })
}
