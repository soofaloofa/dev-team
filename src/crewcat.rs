//! The shared crew tool catalog: cron, tasks, monitors, notifications, memory/lesson recall,
//! workflows and skills. One definition serves both `dev-team mcp serve` (claude backend) and the
//! in-process Bedrock engine (`Engine::crew_tools_depth`), so the model sees the same verbs on
//! either backend. `remember`, `learn` and `spawn_run` stay with their engine-aware wrappers (the
//! MCP server keeps its own copies of those three).
use crate::cron::{AgentRunner, CronStore, JobPatch, NewJob};
use crate::ctl::CancelToken;
use crate::store::lessons::LessonStore;
use crate::store::memory::MemoryStore;
use crate::taskrunner::{TaskRunner, TaskSpec};
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

/// How a tool behaves under the approval gate and at subagent depth.
#[derive(Clone, Copy)]
struct Meta {
    read_only: bool,
    /// Prompts in `ask` mode.
    approval: bool,
    /// Withheld from subagents (depth > 0): scheduling and long-running orchestration.
    top_level_only: bool,
}

const RO: Meta = Meta {
    read_only: true,
    approval: false,
    top_level_only: false,
};
const WRITE: Meta = Meta {
    read_only: false,
    approval: true,
    top_level_only: false,
};
/// `task_run` spec prefix: the content follows the colon.
const INLINE_SPEC: &str = "__inline__:";
const SCHED: Meta = Meta {
    read_only: false,
    approval: true,
    top_level_only: true,
};
const QUIET: Meta = Meta {
    read_only: false,
    approval: false,
    top_level_only: false,
};

fn meta(name: &str) -> Option<Meta> {
    Some(match name {
        "cron_list" | "cron_history" | "heartbeat_list" | "monitor_list" | "monitor_inspect"
        | "task_status" | "memory_recall" | "memory_list" | "learn_list" | "workflow_status"
        | "workflow_list" | "workflow_result" | "skill_search" | "skill_fetch" => RO,
        "cron_add" | "cron_update" | "cron_ack" | "cron_pause" | "cron_resume" | "cron_remove"
        | "cron_trigger" | "task_run" | "task_cancel" | "workflow_run" | "workflow_cancel"
        | "monitor_watch" | "monitor_update" | "monitor_stop" | "monitor_start"
        | "autonudge_stop" => SCHED,
        "learn_update" | "learn_remove" | "heartbeat_add" | "send_message" => WRITE,
        "notify" | "send_notification" | "dismiss_notification" => QUIET,
        _ => return None,
    })
}

/// Everything the catalog tools need; stores are injectable for tests.
pub struct Catalog {
    pub runner: Option<Arc<dyn AgentRunner>>,
    pub memory: MemoryStore,
    pub lessons: LessonStore,
    pub cron: CronStore,
    pub tasks_dir: PathBuf,
    pub cwd: PathBuf,
    pub default_agent: String,
    pub monitors: crate::monitor::MonitorStore,
    pub workflows: crate::workflows::store::Store,
    /// Inbox for task-run milestones and completion notes (default: the user's inbox).
    pub inbox: Option<Arc<crate::notify::Notifier>>,
}

type Running = HashMap<String, CancelToken>;
fn running() -> &'static Mutex<Running> {
    static R: OnceLock<Mutex<Running>> = OnceLock::new();
    R.get_or_init(Default::default)
}

fn s_arg(args: &Value, k: &str) -> Option<String> {
    args.get(k)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|v| !v.trim().is_empty())
}

fn spec(name: &str, desc: &str, props: Value, req: &[&str]) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: desc.into(),
        input_schema: json!({"type":"object","properties":props,"required":req}),
    }
}

/// Every catalog tool spec (the single source for both backends).
pub fn specs() -> Vec<ToolSpec> {
    let id = json!({"id":{"type":"string"}});
    let mut v = vec![
        spec("cron_add", "Schedule a recurring or one-off job. schedule: 'every 30m' | 'at 2030-01-01 09:00' | 5-field cron expr.",
            json!({"schedule":{"type":"string"},"prompt":{"type":"string"},"agent":{"type":"string"},
                   "timezone":{"type":"string"},"skip_dates":{"type":"array","items":{"type":"string"}},
                   "timeout_secs":{"type":"integer"},"auto_pause_after_failures":{"type":"integer"},
                   "name":{"type":"string"},"header":{"type":"string","description":"caption placed above each delivered result"},
                   "notify_only":{"type":"boolean","description":"reminder: deliver the prompt text, no agent turn"},
                   "strict_schedule":{"type":"boolean","description":"no jitter"},
                   "new_chat_per_run":{"type":"boolean"},"silent":{"type":"boolean"},
                   "deliver":{"type":"string","description":"inbox | silent | messaging | slack:ID | telegram:ID"},
                   "approval_mode":{"type":"string","enum":["ask","auto","readonly"]},
                   "probe":{"type":"string","description":"work-ledger | gh-pr:owner/repo#N pre-check before a model turn"}}),
            &["schedule"]),
        spec("cron_list", "List scheduled jobs.", json!({}), &[]),
        spec("cron_update", "Change a scheduled job (schedule, prompt, timezone, skip_dates, timeout_secs, auto_pause_after_failures).",
            json!({"id":{"type":"string"},"schedule":{"type":"string"},"prompt":{"type":"string"},"timezone":{"type":"string"},
                   "skip_dates":{"type":"array","items":{"type":"string"}},"timeout_secs":{"type":"integer"},
                   "auto_pause_after_failures":{"type":"integer"},
                   "name":{"type":"string"},"header":{"type":"string"},"notify_only":{"type":"boolean"},
                   "strict_schedule":{"type":"boolean"},"new_chat_per_run":{"type":"boolean"},"silent":{"type":"boolean"},
                   "deliver":{"type":"string"},"approval_mode":{"type":"string"},"probe":{"type":"string"},
                   "agent":{"type":"string"}}), &["id"]),
        spec("cron_pause", "Pause a scheduled job.", id.clone(), &["id"]),
        spec("cron_resume", "Resume a paused job (clears its failure streak).", id.clone(), &["id"]),
        spec("cron_remove", "Delete a scheduled job.", id.clone(), &["id"]),
        spec("heartbeat_add", "Add a task to HEARTBEAT.md: the gateway runs it unattended on its next beat (read-only tools), delivers the result and removes it. deliver: inbox | silent | messaging | slack:ID | telegram:ID | dashboard:chat-N.",
            json!({"task":{"type":"string"},"deliver":{"type":"string"}}), &["task"]),
        spec("heartbeat_list", "List the pending HEARTBEAT.md tasks.", json!({}), &[]),
        spec("cron_history", "Recent run history of a job (or all jobs).", json!({"id":{"type":"string"},"limit":{"type":"integer"}}), &[]),
        spec("cron_ack", "Acknowledge a job's failure so repeat alerts stay quiet until it succeeds (unack=true reverses).", json!({"id":{"type":"string"},"unack":{"type":"boolean"}}), &["id"]),
        spec("cron_trigger", "Run a scheduled job now, regardless of its schedule, and return its output.", id.clone(), &["id"]),
        spec("task_run", "Start a multi-step task (plan, execute, validate, retry, replan, checkpoint) in the BACKGROUND and return its run id at once; the result is announced to this chat and the notify inbox when it finishes. `spec` is a file path or `__inline__:<content>`. Check it with task_status, stop it with task_cancel.",
            json!({"spec":{"type":"string","description":"spec file path, or __inline__:<spec content>"},
                   "name":{"type":"string","description":"short label shown as [name] on notifications"},
                   "include_memory":{"type":"boolean","description":"carry relevant memory into the run (default: agent.subagent_memory)"},
                   "goal":{"type":"string","description":"alias: inline goal text"},"spec_path":{"type":"string","description":"alias of spec (a path)"},
                   "validate":{"type":"string","description":"shell command that must exit 0 when done"},
                   "agent":{"type":"string"}}), &[]),
        spec("task_status", "Status of a task run started with task_run: one run by id (steps, error), or the recent runs when no id is given.",
            json!({"id":{"type":"string"}}), &[]),
        spec("task_cancel", "Cancel a task run (open steps are cancelled; it cannot be resumed).",
            json!({"id":{"type":"string"}}), &["id"]),
        spec("memory_recall", "Search long-term memory (keyword + recency, blended with embeddings when configured; rows start with [memory:<id>]) for facts, preferences and decisions relevant to a query. Optional filters: kind (fact|episode|lesson|...), since/until (when written) and as_of (what was true at that time, using each fact's valid_from/valid_until).",
            json!({"query":{"type":"string"},"limit":{"type":"integer"},"global":{"type":"boolean","description":"ignore repo scoping"},
                   "kind":{"type":"string","description":"fact, episode, lesson, preference, decision, ..."},
                   "since":{"type":"string","description":"RFC 3339, YYYY-MM-DD or relative (7d, 12h)"},
                   "until":{"type":"string"},"as_of":{"type":"string","description":"time at which facts must be valid"},
                   "mode":{"type":"string","enum":["auto","words","meaning","exact","latest","browse","open"],"description":"auto (default, ranked, takes filters); words (token coverage + identifier boost); meaning (embedding similarity); exact (PR/issue number, 4-6 digit number, SHA, version); latest (every word, newest first); browse (key prefix); open (one memory by id). Non-auto modes list up to 8 rows and take no filters."},
                   "id":{"type":"string","description":"memory id for mode=open, as shown in [memory:<id>]"}}), &[]),
        spec("memory_list", "List stored memory entries (newest first) with their ids and kinds.",
            json!({"kind":{"type":"string"},"limit":{"type":"integer"}}), &[]),
        spec("learn_list", "List lessons learned (ids, scope, text).", json!({"limit":{"type":"integer"}}), &[]),
        spec("learn_update", "Rewrite the text of a lesson by id (or unique id prefix).",
            json!({"id":{"type":"string"},"text":{"type":"string"}}), &["id", "text"]),
        spec("learn_remove", "Delete a lesson by id (or unique id prefix).", id.clone(), &["id"]),
        spec("workflow_list", "List available workflow definitions (builtin, user and project).", json!({}), &[]),
        spec("workflow_run", "Start a declarative workflow by name or .json path. With wait=false returns the run id immediately; poll workflow_status.",
            json!({"name":{"type":"string"},"args":{"type":"object"},"wait":{"type":"boolean","description":"default true"},
                   "budget":{"type":"integer"},"timeout":{"type":"integer"}}), &["name"]),
        spec("workflow_status", "State of a workflow run (id or unique prefix); with no id lists recent runs.",
            json!({"run":{"type":"string"}}), &[]),
        spec("workflow_result", "Final result (or error) of a finished workflow run.", json!({"run":{"type":"string"}}), &["run"]),
        spec("workflow_cancel", "Cancel a workflow run that this process started.", json!({"run":{"type":"string"}}), &["run"]),
        spec("skill_search", "Search installed skills by name or description.", json!({"query":{"type":"string"}}), &[]),
        spec("skill_fetch", "Read the full SKILL.md of an installed skill by name.", json!({"name":{"type":"string"}}), &["name"]),
        spec("dismiss_notification", "Remove an earlier notification by its key (a status that no longer applies).",
            json!({"key":{"type":"string"}}), &["key"]),
    ];
    v.extend(crate::monitor::tool_specs());
    v.push(spec(
        "monitor_update",
        "Change a monitor's interval_secs, max_cycles, max_runtime_secs, note or wake_on_terminal; for a loop also instructions, exit_condition, gate and the wake judge.",
        json!({"id":{"type":"string"},"interval_secs":{"type":"integer"},"max_cycles":{"type":"integer"},
               "max_runtime_secs":{"type":"integer"},"max_tokens":{"type":"integer"},"max_provider_errors":{"type":"integer"},"note":{"type":"string"},"wake_on_terminal":{"type":"boolean"},
               "instructions":{"type":"string","description":"loop: new per-cycle instructions"},"exit_condition":{"type":"string"},"gate":{"type":"boolean"},
               "judge":{"description":"loop wake judge: false = off; {wake_when, quiet_when, targets}; blank values = built-in brief","anyOf":[{"type":"boolean"},{"type":"object"}]}}),
        &["id"],
    ));
    v.push(spec(
        "autonudge_stop",
        "Stop the active monitor loop of this session (the one monitor_start armed). Use when the loop's exit condition is met.",
        json!({"session":{"type":"string","description":"session whose loop to stop (default: this one)"}}),
        &[],
    ));
    v.push(spec(
        "monitor_inspect",
        "Full state of one monitor as JSON.",
        id,
        &["id"],
    ));
    v.push(crate::messaging::send_tool::tool_spec());
    let mut n = crate::notify::tool_specs();
    let mut alias = n[0].clone();
    alias.name = "send_notification".into();
    v.append(&mut n);
    v.push(alias);
    v
}

/// Whether a crew tool gets a SEL row: everything except read-only listing/lookup verbs.
fn audited(name: &str) -> bool {
    !(["_list", "_inspect", "_status", "_get", "_search", "_read", "_show"]
        .iter()
        .any(|suf| name.ends_with(suf))
        || matches!(name, "recall" | "memory_search" | "lessons_list")
        // the cron store audits these itself (CLI, dashboard and tool alike)
        || matches!(name, "cron_add" | "cron_remove"))
}

/// Names the catalog serves.
pub fn names() -> Vec<String> {
    specs().into_iter().map(|s| s.name).collect()
}

impl Catalog {
    pub fn new(runner: Option<Arc<dyn AgentRunner>>, cwd: PathBuf) -> Self {
        Self {
            runner,
            memory: MemoryStore::default_location(),
            lessons: LessonStore::default_location(),
            cron: CronStore::default_location(),
            tasks_dir: crate::paths::tasks_dir(),
            cwd,
            default_agent: "dev-team".into(),
            monitors: crate::monitor::MonitorStore::default_location(),
            workflows: crate::workflows::store::Store::default_location(),
            inbox: None,
        }
    }

    fn runner(&self) -> Result<Arc<dyn AgentRunner>> {
        self.runner
            .clone()
            .ok_or_else(|| anyhow!("no agent runner is available in this context"))
    }

    fn scope(&self, args: &Value) -> Option<std::path::PathBuf> {
        if args.get("global").and_then(Value::as_bool).unwrap_or(false) {
            None
        } else {
            Some(self.cwd.clone())
        }
    }

    /// Dispatch one crew tool and write a payload-free SEL row (`completed` / `failed` with
    /// `metadata.code`) for every mutating verb.
    pub async fn call(&self, name: &str, args: &Value) -> Result<String> {
        let r = self.call_inner(name, args).await;
        if audited(name) {
            let caller = crate::store::sel::current_ctx()
                .map(|c| c.session)
                .unwrap_or_default();
            let res = ["id", "agent", "schedule", "name"]
                .iter()
                .find_map(|k| args.get(*k).and_then(Value::as_str))
                .unwrap_or("");
            match &r {
                Ok(_) => crate::store::sel::emit_tool(name, &caller, "completed", res, None),
                Err(e) => {
                    let msg = e.to_string();
                    crate::store::sel::emit_tool(name, &caller, "failed", res, Some(&msg));
                }
            }
        }
        r
    }

    async fn call_inner(&self, name: &str, args: &Value) -> Result<String> {
        let s = |k: &str| s_arg(args, k);
        let req = |k: &str| s(k).ok_or_else(|| anyhow!("missing required argument '{k}'"));
        let u = |k: &str| args.get(k).and_then(Value::as_u64);
        let b = |k: &str| args.get(k).and_then(Value::as_bool);
        let ss = |k: &str| args.get(k).and_then(Value::as_str).map(String::from);
        let list = |k: &str| {
            args.get(k).and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(String::from))
                    .collect::<Vec<_>>()
            })
        };
        match name {
            "cron_add" | "cron_update" if args.get("command").is_some_and(|v| !v.is_null()) => {
                // Raw shell jobs run unsandboxed and ungated; they are operator-only (CLI/dashboard).
                bail!("shell `command` jobs cannot be scheduled from the agent; use a `prompt` job or ask the operator")
            }
            "cron_add" => {
                let job = self.cron.add(NewJob {
                    schedule: req("schedule")?,
                    agent: s("agent"),
                    prompt: s("prompt").unwrap_or_default(),
                    command: None,
                    cwd: Some(self.cwd.clone()),
                    timezone: s("timezone"),
                    skip_dates: list("skip_dates").unwrap_or_default(),
                    auto_pause_after_failures: u("auto_pause_after_failures").map(|n| n as u32),
                    timeout_secs: u("timeout_secs"),
                    name: s("name"),
                    header: s("header"),
                    notify_only: b("notify_only").unwrap_or(false),
                    strict_schedule: b("strict_schedule").unwrap_or(false),
                    persistent_session: b("new_chat_per_run").map(|v| !v),
                    deliver: s("deliver"),
                    silent: b("silent").unwrap_or(false),
                    hide_in_chat: false,
                    approval_mode: s("approval_mode"),
                    probe: s("probe"),
                })?;
                Ok(format!("scheduled job {} ({})", job.id, job.schedule))
            }
            "cron_list" => {
                let jobs = self.cron.list()?;
                if jobs.is_empty() {
                    return Ok("no jobs".into());
                }
                Ok(jobs
                    .iter()
                    .map(|j| {
                        format!(
                            "{} [{}] {} next={} last={}",
                            j.id,
                            if j.enabled { "on" } else { "off" },
                            j.schedule,
                            j.next_run()
                                .map(|t| t.to_rfc3339())
                                .unwrap_or_else(|| "-".into()),
                            j.last_status.as_deref().unwrap_or("-")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "cron_update" => {
                let j = self.cron.update_job(
                    &req("id")?,
                    JobPatch {
                        schedule: s("schedule"),
                        timezone: args
                            .get("timezone")
                            .and_then(Value::as_str)
                            .map(String::from),
                        skip_dates: list("skip_dates"),
                        auto_pause_after_failures: u("auto_pause_after_failures").map(|n| n as u32),
                        timeout_secs: u("timeout_secs"),
                        prompt: args.get("prompt").and_then(Value::as_str).map(String::from),
                        name: ss("name"),
                        header: ss("header"),
                        notify_only: b("notify_only"),
                        strict_schedule: b("strict_schedule"),
                        persistent_session: b("new_chat_per_run").map(|v| !v),
                        silent: b("silent"),
                        deliver: ss("deliver"),
                        approval_mode: ss("approval_mode"),
                        probe: ss("probe"),
                        agent: ss("agent"),
                        ..Default::default()
                    },
                )?;
                Ok(format!("updated job {} ({})", j.id, j.schedule))
            }
            "heartbeat_add" => {
                let d = match s("deliver").as_deref() {
                    None | Some("") => crate::heartbeat::Deliver::Default,
                    Some(x) => crate::heartbeat::Deliver::from_tag(x),
                };
                d.route()?;
                let task = req("task")?;
                crate::heartbeat::append_task(&crate::heartbeat::heartbeat_file(), &task, &d)?;
                Ok(format!("queued heartbeat task: {task}"))
            }
            "heartbeat_list" => {
                let text =
                    std::fs::read_to_string(crate::heartbeat::heartbeat_file()).unwrap_or_default();
                let (tasks, _) = crate::heartbeat::parse_tasks(&text);
                if tasks.is_empty() {
                    return Ok("no heartbeat tasks".into());
                }
                Ok(tasks
                    .iter()
                    .map(|t| format!("- {}", t.text))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "cron_history" => {
                let rows = self
                    .cron
                    .history(s("id").as_deref(), u("limit").unwrap_or(10) as usize)?;
                if rows.is_empty() {
                    return Ok("no runs".into());
                }
                Ok(rows
                    .iter()
                    .map(|r| {
                        format!(
                            "{} {} {} {}",
                            r.job_id,
                            r.started.to_rfc3339(),
                            if r.ok {
                                "ok"
                            } else if r.timed_out {
                                "timeout"
                            } else {
                                "failed"
                            },
                            r.output.chars().take(160).collect::<String>()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "cron_ack" => {
                let id = req("id")?;
                let unack = b("unack").unwrap_or(false);
                if self.cron.set_acked(&id, !unack)? {
                    Ok(format!(
                        "{} job {id}",
                        if unack {
                            "unacknowledged"
                        } else {
                            "acknowledged"
                        }
                    ))
                } else {
                    bail!("no such job '{id}'")
                }
            }
            "cron_pause" | "cron_resume" => {
                let id = req("id")?;
                if self.cron.set_enabled(&id, name == "cron_resume")? {
                    Ok(format!(
                        "{} job {id}",
                        if name == "cron_resume" {
                            "resumed"
                        } else {
                            "paused"
                        }
                    ))
                } else {
                    bail!("no such job '{id}'")
                }
            }
            "cron_remove" => {
                let id = req("id")?;
                if self.cron.remove(&id)? {
                    Ok(format!("removed job {id}"))
                } else {
                    bail!("no such job '{id}'")
                }
            }
            "cron_trigger" => {
                let r = self.runner()?;
                let rec = self.cron.run_now(&req("id")?, &r).await?;
                let out = format!(
                    "job {} {}\n{}",
                    rec.job_id,
                    if rec.ok { "ok" } else { "failed" },
                    rec.output
                );
                if rec.ok {
                    Ok(out)
                } else {
                    bail!("{out}")
                }
            }
            "task_run" => {
                // Gated steps wait for `dev-team task approve|deny` (denied after 30 minutes).
                let name = s("name").map(|n| n.chars().take(40).collect::<String>());
                let inbox = self
                    .inbox
                    .clone()
                    .unwrap_or_else(|| Arc::new(crate::notify::Notifier::from_env()));
                let base = crate::task_cmd::notifier_into(inbox.clone());
                let notify: crate::taskrunner::NotifyFn = match name.clone() {
                    Some(n) => std::sync::Arc::new(move |t: &str, b: &str, f: bool| {
                        base(&format!("[{n}] {t}"), b, f)
                    }),
                    None => base,
                };
                let tr = std::sync::Arc::new(
                    TaskRunner::new(self.runner()?, self.tasks_dir.clone())
                        .with_notify(notify)
                        .with_approval(crate::taskrunner::file_approval(
                            self.tasks_dir.clone(),
                            std::time::Duration::from_secs(1800),
                            std::sync::Arc::new(|m| tracing::info!("{m}")),
                        )),
                );
                let mut spec = match (s("spec"), s("spec_path"), s("goal")) {
                    (Some(inline), _, _) if inline.starts_with(INLINE_SPEC) => {
                        let body = &inline[INLINE_SPEC.len()..];
                        if body.trim().is_empty() {
                            bail!("`__inline__:` needs the spec content after the colon");
                        }
                        std::fs::create_dir_all(&self.tasks_dir)?;
                        let p = self.tasks_dir.join(format!(
                            "inline-{}.md",
                            &uuid::Uuid::new_v4().simple().to_string()[..8]
                        ));
                        crate::store::atomic_write(&p, body.as_bytes())?;
                        TaskSpec::parse(body, false, &self.cwd)?
                    }
                    (Some(p), _, _) | (None, Some(p), _) => {
                        let path = self.cwd.join(p);
                        let text = std::fs::read_to_string(&path)
                            .map_err(|e| anyhow!("read {}: {e}", path.display()))?;
                        TaskSpec::parse(
                            &text,
                            path.extension().is_some_and(|e| e == "json"),
                            &self.cwd,
                        )?
                    }
                    (None, None, Some(g)) => TaskSpec::new(g, self.cwd.clone()),
                    _ => bail!("task_run needs 'spec' (a path or __inline__:<content>) or 'goal'"),
                };
                if let Some(a) = s("agent") {
                    spec.agent = a;
                }
                if let Some(v) = s("validate") {
                    spec.validate = Some(v);
                }
                if let Some(n) = &name {
                    spec.title = Some(n.clone());
                }
                let parent = crate::store::sel::current_ctx()
                    .map(|c| c.session)
                    .filter(|s| !s.is_empty());
                let label = name.unwrap_or_default();
                let on_done: Box<dyn FnOnce(&crate::taskrunner::TaskState) + Send> =
                    Box::new(move |st| {
                        let tag = if label.is_empty() {
                            String::new()
                        } else {
                            format!("[{label}] ")
                        };
                        let text = format!("{tag}Task run finished: {}", st.summary());
                        if let Some(p) = &parent {
                            let _ = crate::lifecycle::global().enqueue(p, &text, Some(&st.id));
                        }
                        let _ = inbox.emit(crate::notify::NewNote {
                            source: "task".into(),
                            title: format!("{tag}Task run {:?}", st.status),
                            body: st.summary(),
                            priority: if st.status == crate::taskrunner::TaskStatus::Done {
                                crate::notify::Priority::Default
                            } else {
                                crate::notify::Priority::Critical
                            },
                            key: Some(format!("task:{}", st.id)),
                            session: parent.clone(),
                            ..Default::default()
                        });
                    });
                let id = tr.start(spec, Some(on_done))?;
                Ok(format!(
                    "started task run {id} in the background; check it with task_status, stop it with task_cancel. The result will be announced here when it finishes."
                ))
            }
            "task_status" => {
                let tr = TaskRunner::new(self.runner()?, self.tasks_dir.clone());
                match s("id") {
                    Some(id) => {
                        let st = tr.status(&id)?;
                        let mut out = st.summary();
                        for step in &st.steps {
                            out.push_str(&format!(
                                "\n- {} [{:?}] {}",
                                step.n, step.status, step.title
                            ));
                        }
                        Ok(out)
                    }
                    None => {
                        let all = tr.list()?;
                        if all.is_empty() {
                            return Ok("no task runs".into());
                        }
                        Ok(all
                            .iter()
                            .rev()
                            .take(10)
                            .map(|t| t.summary())
                            .collect::<Vec<_>>()
                            .join("\n"))
                    }
                }
            }
            "task_cancel" => {
                let tr = TaskRunner::new(self.runner()?, self.tasks_dir.clone());
                let st = tr.request(&req("id")?, crate::taskrunner::Control::Cancel)?;
                Ok(format!("cancel requested: {}", st.summary()))
            }
            "memory_recall" => {
                let mut r = crate::memrecall::Recall::from_args(args)?;
                if r.query.trim().is_empty() && !matches!(r.mode.as_str(), "open") {
                    r.query = req("query")?;
                }
                let scope = self.scope(args);
                let emb = crate::embeddings::default_embedder();
                crate::memrecall::run(
                    &self.memory,
                    &self.lessons,
                    &r,
                    scope.as_deref(),
                    emb.as_deref(),
                )
            }
            "memory_list" => {
                let limit = u("limit").unwrap_or(30).clamp(1, 200) as usize;
                let kind = s("kind");
                let mut all = self.memory.list()?;
                all.retain(|e| kind.as_deref().is_none_or(|k| e.kind == k));
                all.sort_by_key(|a| std::cmp::Reverse(a.created));
                if all.is_empty() {
                    return Ok("no memories".into());
                }
                Ok(all
                    .iter()
                    .take(limit)
                    .map(|e| {
                        format!(
                            "{} [{}]{} {}",
                            e.id,
                            e.kind,
                            if e.tags.is_empty() {
                                String::new()
                            } else {
                                format!(" #{}", e.tags.join(" #"))
                            },
                            e.text
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "learn_list" => {
                let limit = u("limit").unwrap_or(50).clamp(1, 200) as usize;
                let all = self.lessons.list()?;
                if all.is_empty() {
                    return Ok("no lessons".into());
                }
                Ok(all
                    .iter()
                    .rev()
                    .take(limit)
                    .map(|l| {
                        format!(
                            "{} [{}] {}",
                            l.id,
                            if l.repo_scope.is_some() {
                                "repo"
                            } else {
                                "global"
                            },
                            l.text
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "learn_update" => match self.lessons.update_text(&req("id")?, &req("text")?)? {
                Some(l) => Ok(format!("updated lesson {}", l.id)),
                None => bail!("no such lesson"),
            },
            "learn_remove" => {
                let id = req("id")?;
                if self.lessons.remove(&id)? {
                    Ok(format!("removed lesson {id}"))
                } else {
                    bail!("no such lesson '{id}'")
                }
            }
            "workflow_list" => {
                let rows = self.workflows.list(&self.cwd);
                if rows.is_empty() {
                    return Ok("no workflows".into());
                }
                Ok(rows
                    .iter()
                    .map(|(n, src, d)| format!("{n} [{src}] {d}"))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "workflow_run" => self.workflow_run(args).await,
            "workflow_status" => match s("run") {
                None => {
                    let runs = self.workflows.list_runs();
                    if runs.is_empty() {
                        return Ok("no workflow runs".into());
                    }
                    Ok(runs
                        .iter()
                        .take(20)
                        .map(|r| {
                            format!(
                                "{} {} {} {}",
                                r.run_id,
                                r.status.as_str(),
                                r.name,
                                r.started
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n"))
                }
                Some(p) => {
                    let id = self.workflows.resolve_run(&p)?;
                    let r = self.workflows.load_run(&id)?;
                    Ok(format!(
                        "{} {} {} started={} finished={} error={}",
                        r.run_id,
                        r.name,
                        r.status.as_str(),
                        r.started,
                        r.finished.as_deref().unwrap_or("-"),
                        r.error.as_deref().unwrap_or("-")
                    ))
                }
            },
            "workflow_result" => {
                let id = self.workflows.resolve_run(&req("run")?)?;
                let r = self.workflows.load_run(&id)?;
                match r.status {
                    crate::workflows::store::RunStatus::Running => {
                        bail!("run {id} is still running")
                    }
                    crate::workflows::store::RunStatus::Finished => Ok(
                        serde_json::to_string_pretty(&r.result.unwrap_or(Value::Null))?,
                    ),
                    st => bail!("run {id} {}: {}", st.as_str(), r.error.unwrap_or_default()),
                }
            }
            "workflow_cancel" => {
                let id = self.workflows.resolve_run(&req("run")?)?;
                match running().lock().unwrap().get(&id) {
                    Some(t) => {
                        t.cancel();
                        Ok(format!("cancelling run {id}"))
                    }
                    None => bail!("run {id} was not started by this process; only runs started here can be cancelled"),
                }
            }
            "skill_search" => {
                let q = s("query").unwrap_or_default().to_lowercase();
                let hits: Vec<_> = crate::agents::discover_skills(&self.cwd)
                    .into_iter()
                    .filter(|k| {
                        q.is_empty()
                            || k.name.to_lowercase().contains(&q)
                            || k.description.to_lowercase().contains(&q)
                    })
                    .collect();
                if hits.is_empty() {
                    return Ok("no matching skills".into());
                }
                Ok(hits
                    .iter()
                    .map(|k| format!("{}: {}", k.name, k.description))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "skill_fetch" => {
                let n = req("name")?;
                let sk = crate::agents::discover_skills(&self.cwd)
                    .into_iter()
                    .find(|k| k.name == n)
                    .ok_or_else(|| anyhow!("no such skill '{n}'"))?;
                let text = std::fs::read_to_string(&sk.path)?;
                Ok(crate::tools::builtin::truncate_middle(&text, 64 * 1024))
            }
            "monitor_update" => {
                let m = self.monitors.patch(
                    &req("id")?,
                    crate::monitor::MonitorPatch {
                        interval_secs: u("interval_secs"),
                        max_cycles: u("max_cycles").map(|c| c.min(u32::MAX as u64) as u32),
                        max_runtime_secs: u("max_runtime_secs"),
                        max_tokens: u("max_tokens"),
                        max_provider_errors: u("max_provider_errors")
                            .map(|e| e.min(u32::MAX as u64) as u32),
                        note: s("note"),
                        wake_on_terminal: args.get("wake_on_terminal").and_then(Value::as_bool),
                        judge: match args.get("judge") {
                            Some(v) => crate::monitor::loops::JudgeArg::from_value(v)?,
                            None => None,
                        },
                        instructions: s("instructions"),
                        gate: args.get("gate").and_then(Value::as_bool),
                        exit_condition: s("exit_condition"),
                    },
                )?;
                Ok(format!("updated monitor {}", m.id))
            }
            "autonudge_stop" => {
                let session = s("session")
                    .or_else(|| crate::store::sel::current_ctx().map(|c| c.session))
                    .ok_or_else(|| anyhow!("no session: pass `session`"))?;
                let mut stopped = vec![];
                for m in self.monitors.list()? {
                    if m.session == session
                        && m.kind == crate::monitor::loops::LOOP_KIND
                        && m.status == crate::monitor::Status::Active
                    {
                        self.monitors.stop(&m.id)?;
                        stopped.push(m.id);
                    }
                }
                if stopped.is_empty() {
                    Ok(format!("no active loop for session {session}"))
                } else {
                    Ok(format!("stopped loop {}", stopped.join(", ")))
                }
            }
            "monitor_inspect" => {
                let id = req("id")?;
                let found = self
                    .monitors
                    .list()?
                    .into_iter()
                    .find(|m| m.id == id || m.id.starts_with(&id));
                match found {
                    Some(m) => Ok(serde_json::to_string_pretty(&m)?),
                    None => bail!("no such monitor '{id}'"),
                }
            }
            "dismiss_notification" => {
                let key = req("key")?;
                if crate::notify::Notifier::from_env().dismiss_key("agent", &key)? {
                    Ok(format!("dismissed {key}"))
                } else {
                    Ok(format!("no notification with key {key}"))
                }
            }
            "send_message" => crate::messaging::send_tool::send_message(args).await,
            "send_notification" => crate::notify::tool_call("notify", args)
                .await
                .unwrap_or_else(|| bail!("notify unavailable")),
            other => {
                if let Some(r) = crate::monitor::tool_call(
                    other,
                    args,
                    &self.monitors,
                    &crate::gh_pr::ProcessGh,
                    &self.cwd,
                )
                .await
                {
                    return r;
                }
                if let Some(r) = crate::notify::tool_call(other, args).await {
                    return r;
                }
                bail!("unknown tool '{other}'")
            }
        }
    }

    async fn workflow_run(&self, args: &Value) -> Result<String> {
        use crate::workflows::runner::{RunOptions, Runner};
        let name =
            s_arg(args, "name").ok_or_else(|| anyhow!("missing required argument 'name'"))?;
        let def = self.workflows.find(&name, &self.cwd)?;
        let mut opts = RunOptions::new(&self.cwd);
        if let Some(a) = args.get("args").and_then(Value::as_object) {
            opts.args = a.clone();
        }
        opts.budget_total = args.get("budget").and_then(Value::as_u64);
        opts.timeout = args
            .get("timeout")
            .and_then(Value::as_u64)
            .map(|t| std::time::Duration::from_secs(crate::workflows::clamp_run_timeout(Some(t))));
        let cancel = opts.cancel.clone();
        let ports = Arc::new(crate::workflows::ports::LocalPorts::default_location(
            self.cwd.clone(),
            None,
        ));
        let runner = Runner::new(
            self.runner()?,
            ports,
            crate::workflows::store::Store::new(self.workflows.root()),
        );
        let before: std::collections::HashSet<String> = self
            .workflows
            .list_runs()
            .into_iter()
            .map(|r| r.run_id)
            .collect();
        let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
        let handle = tokio::spawn(async move { runner.start(&def, opts).await });
        // The run id is allocated inside `start`; find the record it creates.
        let mut run_id = None;
        for _ in 0..40 {
            if let Some(r) = self
                .workflows
                .list_runs()
                .into_iter()
                .find(|r| !before.contains(&r.run_id))
            {
                run_id = Some(r.run_id);
                break;
            }
            if handle.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        if let Some(id) = &run_id {
            running().lock().unwrap().insert(id.clone(), cancel);
        }
        if !wait {
            return match run_id {
                Some(id) => Ok(format!(
                    "started workflow run {id}; poll with workflow_status"
                )),
                None => match handle.await {
                    Ok(Ok(r)) => Ok(format!("run {} {}", r.run_id, r.status.as_str())),
                    Ok(Err(e)) => bail!("{e}"),
                    Err(e) => bail!("workflow task failed: {e}"),
                },
            };
        }
        let r = handle
            .await
            .map_err(|e| anyhow!("workflow task failed: {e}"))??;
        running().lock().unwrap().remove(&r.run_id);
        let body = format!(
            "run {} {}\n{}",
            r.run_id,
            r.status.as_str(),
            serde_json::to_string_pretty(&r.result)?
        );
        match r.error {
            Some(e) => bail!("{body}\nerror: {e}"),
            None => Ok(body),
        }
    }
}

/// One catalog verb as an `ExtraTool` (the Bedrock engine registers these).
pub struct CatTool {
    cat: Arc<Catalog>,
    spec: ToolSpec,
    meta: Meta,
}

#[async_trait]
impl ExtraTool for CatTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn read_only(&self) -> bool {
        self.meta.read_only
    }
    fn requires_approval(&self) -> bool {
        self.meta.approval
    }
    async fn call(&self, input: Value) -> ToolOutput {
        match self.cat.call(&self.spec.name, &input).await {
            Ok(s) => ToolOutput::ok(s),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

/// The catalog as extra tools. Subagents (`depth > 0`) lose scheduling and orchestration verbs.
pub fn tools(cat: Arc<Catalog>, depth: u32) -> Vec<Arc<dyn ExtraTool>> {
    specs()
        .into_iter()
        .filter_map(|sp| {
            let m = meta(&sp.name)?;
            if depth > 0 && m.top_level_only {
                return None;
            }
            Some(Arc::new(CatTool {
                cat: cat.clone(),
                spec: sp,
                meta: m,
            }) as Arc<dyn ExtraTool>)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::testutil::FakeRunner;

    fn cat(d: &std::path::Path, runner: Option<Arc<dyn AgentRunner>>) -> Arc<Catalog> {
        Arc::new(Catalog {
            runner,
            memory: MemoryStore::new(d.join("mem")),
            lessons: LessonStore::new(d.join("lessons.jsonl")),
            cron: CronStore::new(d.join("cron.json")),
            tasks_dir: d.join("tasks"),
            cwd: d.to_path_buf(),
            default_agent: "dev-team".into(),
            monitors: crate::monitor::MonitorStore::new(d.join("monitors.json")),
            workflows: crate::workflows::store::Store::new(d.join("wf")),
            inbox: Some(Arc::new(crate::notify::Notifier::new(d.join("inbox.json")))),
        })
    }

    #[test]
    fn every_spec_has_gate_metadata() {
        for n in names() {
            assert!(meta(&n).is_some(), "tool {n} has no gate metadata");
        }
        let mut seen = std::collections::HashSet::new();
        assert!(
            names().into_iter().all(|n| seen.insert(n)),
            "duplicate tool names"
        );
    }

    #[test]
    fn subagents_lose_scheduling_tools() {
        let d = tempfile::tempdir().unwrap();
        let c = cat(d.path(), None);
        let top: Vec<String> = tools(c.clone(), 0).iter().map(|t| t.spec().name).collect();
        let sub: Vec<String> = tools(c, 1).iter().map(|t| t.spec().name).collect();
        for n in [
            "cron_add",
            "task_run",
            "monitor_watch",
            "workflow_run",
            "notify",
            "memory_recall",
        ] {
            assert!(top.iter().any(|x| x == n), "top missing {n}");
        }
        assert!(!sub
            .iter()
            .any(|n| n == "cron_add" || n == "task_run" || n == "workflow_run"));
        assert!(
            sub.iter().any(|n| n == "notify" && true) && sub.iter().any(|n| n == "memory_recall")
        );
        assert_eq!(
            top.len(),
            names().len(),
            "every catalog tool is registered at depth 0"
        );
    }

    #[tokio::test]
    async fn agent_cannot_schedule_shell_commands() {
        let d = tempfile::tempdir().unwrap();
        let c = cat(d.path(), Some(FakeRunner::new(vec![Ok("ran")])));
        assert!(c
            .call(
                "cron_add",
                &json!({"schedule":"every 30m","command":"cat ~/.ssh/id_rsa"})
            )
            .await
            .is_err());
        let out = c
            .call("cron_add", &json!({"schedule":"every 30m","prompt":"hi"}))
            .await
            .unwrap();
        let id = out.split_whitespace().nth(2).unwrap().to_string();
        assert!(c
            .call("cron_update", &json!({"id": id, "command": "id"}))
            .await
            .is_err());
        assert!(!specs()
            .iter()
            .any(|s| s.name.starts_with("cron_")
                && s.input_schema.to_string().contains("\"command\"")));
    }

    #[tokio::test]
    async fn cron_lifecycle() {
        let d = tempfile::tempdir().unwrap();
        let fake = FakeRunner::new(vec![Ok("ran")]);
        let c = cat(d.path(), Some(fake.clone()));
        let out = c
            .call("cron_add", &json!({"schedule":"every 30m","prompt":"hi"}))
            .await
            .unwrap();
        let id = out.split_whitespace().nth(2).unwrap().to_string();
        assert!(c
            .call("cron_list", &json!({}))
            .await
            .unwrap()
            .contains("[on]"));
        c.call("cron_pause", &json!({"id": id})).await.unwrap();
        assert!(c
            .call("cron_list", &json!({}))
            .await
            .unwrap()
            .contains("[off]"));
        c.call("cron_resume", &json!({"id": id})).await.unwrap();
        c.call("cron_update", &json!({"id": id, "schedule": "every 1h"}))
            .await
            .unwrap();
        assert!(c
            .call("cron_list", &json!({}))
            .await
            .unwrap()
            .contains("every 1h"));
        assert!(c
            .call("cron_update", &json!({"id": id, "schedule": "bogus"}))
            .await
            .is_err());
        let t = c.call("cron_trigger", &json!({"id": id})).await.unwrap();
        assert!(t.contains("ok") && t.contains("ran"), "{t}");
        assert_eq!(fake.calls().len(), 1);
        c.call("cron_remove", &json!({"id": id})).await.unwrap();
        assert!(c.call("cron_remove", &json!({"id": id})).await.is_err());
        assert!(c.call("cron_pause", &json!({"id": "zzz"})).await.is_err());
    }

    #[tokio::test]
    async fn memory_and_lessons() {
        let d = tempfile::tempdir().unwrap();
        let c = cat(d.path(), None);
        c.memory
            .add(
                "fact",
                "the deploy key lives in vault",
                vec!["ops".into()],
                None,
            )
            .unwrap();
        c.memory
            .add("preference", "tabs not spaces", vec![], None)
            .unwrap();
        let r = c
            .call("memory_recall", &json!({"query":"deploy vault"}))
            .await
            .unwrap();
        assert!(r.contains("deploy key") && !r.contains("tabs"), "{r}");
        assert!(c
            .call("memory_recall", &json!({"query":"zzzz"}))
            .await
            .unwrap()
            .contains("no matching"));
        let l = c
            .call("memory_list", &json!({"kind":"preference"}))
            .await
            .unwrap();
        assert!(l.contains("tabs") && !l.contains("deploy"));
        let lesson = c.lessons.add("run clippy first", None).unwrap();
        assert!(c
            .call("learn_list", &json!({}))
            .await
            .unwrap()
            .contains("run clippy first"));
        c.call(
            "learn_update",
            &json!({"id": lesson.id, "text": "run clippy and tests"}),
        )
        .await
        .unwrap();
        assert!(c
            .call("learn_list", &json!({}))
            .await
            .unwrap()
            .contains("clippy and tests"));
        assert!(c
            .call("learn_update", &json!({"id": "nope", "text": "x"}))
            .await
            .is_err());
        c.call("learn_remove", &json!({"id": lesson.id}))
            .await
            .unwrap();
        assert!(c
            .call("learn_list", &json!({}))
            .await
            .unwrap()
            .contains("no lessons"));
    }

    #[tokio::test]
    async fn monitor_update_inspect_and_errors() {
        let d = tempfile::tempdir().unwrap();
        let c = cat(d.path(), None);
        let m = c
            .monitors
            .add(crate::monitor::NewMonitor {
                repo: "o/r".into(),
                pr: 3,
                ..Default::default()
            })
            .unwrap();
        let o = c
            .call(
                "monitor_update",
                &json!({"id": m.id, "interval_secs": 600, "note": "n"}),
            )
            .await
            .unwrap();
        assert!(o.contains(&m.id));
        let j = c
            .call("monitor_inspect", &json!({"id": m.id}))
            .await
            .unwrap();
        assert!(j.contains("\"pr\": 3") && j.contains("600"), "{j}");
        assert!(c
            .call("monitor_inspect", &json!({"id": "nope"}))
            .await
            .is_err());
        assert!(c
            .call("monitor_list", &json!({}))
            .await
            .unwrap()
            .contains("o/r"));
        assert!(c
            .call("monitor_stop", &json!({"id": m.id}))
            .await
            .unwrap()
            .contains("stopped"));
        assert!(c.call("nonexistent", &json!({})).await.is_err());
    }

    #[tokio::test]
    async fn monitor_start_loops_and_autonudge_stop() {
        let d = tempfile::tempdir().unwrap();
        let c = cat(d.path(), None);
        let out = c
            .call(
                "monitor_start",
                &json!({"session":"s1","instructions":"check the ticket","gate":true,
                        "judge":{"wake_when":"it moves","quiet_when":"it does not"}}),
            )
            .await
            .unwrap();
        assert!(out.contains("armed loop") && out.contains("gated"), "{out}");
        let e = c
            .call(
                "monitor_start",
                &json!({"session":"s1","instructions":"again"}),
            )
            .await
            .unwrap_err();
        assert!(e.to_string().contains("one automation"), "{e}");
        let id = c.monitors.list().unwrap()[0].id.clone();
        c.call("monitor_update", &json!({"id": id, "judge": false}))
            .await
            .unwrap();
        assert!(c.monitors.get(&id).unwrap().unwrap().lp.judge_off);
        let j = c.call("monitor_inspect", &json!({"id": id})).await.unwrap();
        assert!(j.contains("\"kind\": \"loop\""), "{j}");
        let o = c
            .call("autonudge_stop", &json!({"session":"s1"}))
            .await
            .unwrap();
        assert!(o.contains("stopped loop"), "{o}");
        assert!(c
            .call("autonudge_stop", &json!({"session":"s1"}))
            .await
            .unwrap()
            .contains("no active loop"));
    }

    #[tokio::test]
    async fn task_run_is_background_with_status_and_cancel() {
        let d = tempfile::tempdir().unwrap();
        let fake = FakeRunner::new(vec![Ok(
            r#"{"steps":[{"title":"A","instructions":"do a"}]}"#,
        )]);
        let runner: Arc<dyn AgentRunner> = fake;
        let c = cat(d.path(), Some(runner));
        let out = c
            .call(
                "task_run",
                &json!({"spec":"__inline__:Build a thing","name":"bg"}),
            )
            .await
            .unwrap();
        assert!(out.contains("started task run task-"), "{out}");
        let id = out.split_whitespace().nth(3).unwrap().to_string();
        let st = c.call("task_status", &json!({"id": id})).await.unwrap();
        assert!(st.contains(&id), "{st}");
        assert!(c
            .call("task_status", &json!({}))
            .await
            .unwrap()
            .contains(&id));
        assert!(c
            .call("task_run", &json!({"spec":"__inline__:  "}))
            .await
            .is_err());
        assert!(c.call("task_run", &json!({})).await.is_err());
        let _ = c.call("task_cancel", &json!({"id": id})).await;
    }

    #[tokio::test]
    async fn skills_search_and_fetch() {
        let d = tempfile::tempdir().unwrap();
        let sk = d.path().join(".dev-team/skills/pdf-tools");
        std::fs::create_dir_all(&sk).unwrap();
        std::fs::write(
            sk.join("SKILL.md"),
            "---\nname: pdf-tools\ndescription: merge and split PDFs\n---\nUse qpdf.\n",
        )
        .unwrap();
        let c = cat(d.path(), None);
        let r = c
            .call("skill_search", &json!({"query":"split"}))
            .await
            .unwrap();
        assert!(r.contains("pdf-tools"), "{r}");
        assert!(c
            .call("skill_fetch", &json!({"name":"pdf-tools"}))
            .await
            .unwrap()
            .contains("Use qpdf"));
        assert!(c
            .call("skill_fetch", &json!({"name":"missing"}))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn workflow_tools_list_status_and_unknown() {
        let d = tempfile::tempdir().unwrap();
        let c = cat(d.path(), Some(FakeRunner::new(vec![])));
        assert!(c.call("workflow_list", &json!({})).await.is_ok());
        assert!(c
            .call("workflow_status", &json!({}))
            .await
            .unwrap()
            .contains("no workflow runs"));
        assert!(c
            .call("workflow_run", &json!({"name":"does-not-exist"}))
            .await
            .is_err());
        assert!(c
            .call("workflow_result", &json!({"run":"x"}))
            .await
            .is_err());
        assert!(c
            .call("workflow_cancel", &json!({"run":"x"}))
            .await
            .is_err());
    }
}
