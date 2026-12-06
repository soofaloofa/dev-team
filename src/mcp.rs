//! Minimal MCP stdio server (newline-delimited JSON-RPC 2.0) exposing crew tools to a headless
//! `claude` process: remember, learn, spawn_run, cron_add, cron_list, task_run.
use crate::cron::{AgentRunner, CronStore, NewJob};
use crate::store::lessons::LessonStore;
use crate::store::memory::MemoryStore;
use crate::taskrunner::{TaskRunner, TaskSpec};
use crate::types::ToolSpec;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// Everything the crew tools need. Build with [`CrewTools::new`], serve with [`serve`].
pub struct CrewTools {
    pub runner: Arc<dyn AgentRunner>,
    pub memory: MemoryStore,
    pub lessons: LessonStore,
    pub cron: CronStore,
    pub tasks_dir: PathBuf,
    pub cwd: PathBuf,
    pub default_agent: String,
}

impl CrewTools {
    /// Stores at their default `~/.dev-team` locations.
    pub fn new(runner: Arc<dyn AgentRunner>, cwd: PathBuf) -> Self {
        Self {
            runner,
            memory: MemoryStore::default_location(),
            lessons: LessonStore::default_location(),
            cron: CronStore::default_location(),
            tasks_dir: crate::paths::tasks_dir(),
            cwd,
            default_agent: "dev-team".into(),
        }
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let t = |name: &str, desc: &str, props: Value, req: &[&str]| ToolSpec {
            name: name.into(),
            description: desc.into(),
            input_schema: json!({"type":"object","properties":props,"required":req}),
        };
        vec![
            t("remember", "Save a durable fact, preference or decision to long-term memory.",
              json!({"text":{"type":"string"},"kind":{"type":"string","description":"fact|preference|decision|pinned"},
                     "tags":{"type":"array","items":{"type":"string"}},
                     "global":{"type":"boolean","description":"true = applies everywhere, default scoped to the current repo"}}),
              &["text"]),
            t("learn", "Record a lesson learned from a correction so it is applied in future sessions.",
              json!({"text":{"type":"string"},"global":{"type":"boolean"}}), &["text"]),
            t("spawn_run", "Run a prompt in an isolated sub-agent session and return its final answer.",
              json!({"prompt":{"type":"string"},"agent":{"type":"string"}}), &["prompt"]),
            t("cron_add", "Schedule a recurring or one-off job. schedule: 'every 30m' | 'at 2030-01-01 09:00' | 5-field cron expr.",
              json!({"schedule":{"type":"string"},"prompt":{"type":"string"},"agent":{"type":"string"},
                     "command":{"type":"string","description":"shell command to run instead of an agent prompt"}}),
              &["schedule"]),
            t("cron_list", "List scheduled jobs.", json!({}), &[]),
            t("task_run", "Plan, execute and validate a multi-step task (retries, replans, checkpoints). Provide goal or spec_path.",
              json!({"goal":{"type":"string"},"spec_path":{"type":"string"},"validate":{"type":"string","description":"shell command that must exit 0 when done"},
                     "agent":{"type":"string"}}), &[]),
        ]
        .into_iter()
        .chain(crate::monitor::tool_specs())
        .chain(crate::notify::tool_specs())
        .collect()
    }

    fn scope(&self, args: &Value) -> Option<String> {
        if args.get("global").and_then(Value::as_bool).unwrap_or(false) {
            None
        } else {
            Some(self.cwd.to_string_lossy().into_owned())
        }
    }

    pub async fn call(&self, name: &str, args: &Value) -> Result<String> {
        let s = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|v| !v.trim().is_empty())
        };
        let req = |k: &str| s(k).ok_or_else(|| anyhow!("missing required argument '{k}'"));
        match name {
            "remember" => {
                let tags = args
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|t| t.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let e = self.memory.add(
                    &s("kind").unwrap_or_else(|| "fact".into()),
                    &req("text")?,
                    tags,
                    self.scope(args),
                )?;
                Ok(format!("remembered {}", e.id))
            }
            "learn" => {
                let l = self.lessons.add(&req("text")?, self.scope(args))?;
                Ok(format!("lesson saved {}", l.id))
            }
            "spawn_run" => {
                let agent = s("agent").unwrap_or_else(|| self.default_agent.clone());
                let session = format!("spawn-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
                self.runner
                    .run(&agent, &req("prompt")?, Some(session))
                    .await
            }
            "cron_add" => {
                let job = self.cron.add(NewJob {
                    schedule: req("schedule")?,
                    agent: s("agent"),
                    prompt: s("prompt").unwrap_or_default(),
                    command: s("command"),
                    cwd: Some(self.cwd.clone()),
                    ..Default::default()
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
            "task_run" => {
                let tr = TaskRunner::new(self.runner.clone(), self.tasks_dir.clone());
                let spec = match (s("spec_path"), s("goal")) {
                    (Some(p), _) => {
                        let path = self.cwd.join(p);
                        let text = std::fs::read_to_string(&path)
                            .map_err(|e| anyhow!("read {}: {e}", path.display()))?;
                        TaskSpec::parse(
                            &text,
                            path.extension().is_some_and(|e| e == "json"),
                            &self.cwd,
                        )?
                    }
                    (None, Some(g)) => {
                        let mut sp = TaskSpec::new(g, self.cwd.clone());
                        if let Some(a) = s("agent") {
                            sp.agent = a;
                        }
                        sp.validate = s("validate");
                        sp
                    }
                    _ => bail!("task_run needs 'goal' or 'spec_path'"),
                };
                let st = tr.run(spec).await?;
                let mut out = st.summary();
                for step in &st.steps {
                    out.push_str(&format!(
                        "\n- {} [{:?}] {}",
                        step.n, step.status, step.title
                    ));
                }
                if st.status != crate::taskrunner::TaskStatus::Done {
                    bail!("{out}");
                }
                Ok(out)
            }
            other => {
                if let Some(r) = crate::monitor::tool_call(
                    other,
                    args,
                    &crate::monitor::MonitorStore::default_location(),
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

    /// Handle one JSON-RPC message; `None` for notifications (and anything without an id).
    pub async fn handle(&self, msg: &Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str);
        let Some(method) = method else {
            // A response or garbage; servers ignore stray responses.
            return id.map(|id| err(id, -32600, "invalid request"));
        };
        let id = match id {
            Some(i) if !i.is_null() => i,
            _ => return None, // notification
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => ok(
                id,
                json!({
                    "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION),
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "dev-team", "version": env!("CARGO_PKG_VERSION")},
                }),
            ),
            "ping" => ok(id, json!({})),
            "tools/list" => {
                let tools: Vec<Value> = self
                    .specs()
                    .into_iter()
                    .map(|t| json!({"name":t.name,"description":t.description,"inputSchema":t.input_schema}))
                    .collect();
                ok(id, json!({"tools": tools}))
            }
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(err(id, -32602, "missing tool name"));
                };
                if !self.specs().iter().any(|t| t.name == name) {
                    return Some(err(id, -32602, &format!("unknown tool '{name}'")));
                }
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let (text, is_err) = match self.call(name, &args).await {
                    Ok(t) => (t, false),
                    Err(e) => (format!("{e:#}"), true),
                };
                ok(
                    id,
                    json!({"content":[{"type":"text","text":text}],"isError":is_err}),
                )
            }
            _ => err(id, -32601, &format!("method not found: {method}")),
        })
    }
}

fn ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn err(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

/// Serve newline-delimited JSON-RPC until EOF. Requests are handled concurrently so a long
/// `task_run` never blocks `ping`; writes are serialized through one channel.
pub async fn serve<R, W>(tools: Arc<CrewTools>, reader: R, mut writer: W) -> Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let w = tokio::spawn(async move {
        while let Some(v) = rx.recv().await {
            let mut line = v.to_string();
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });
    let mut lines = reader.lines();
    let mut inflight = tokio::task::JoinSet::new();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Err(e) => {
                let _ = tx.send(err(Value::Null, -32700, &format!("parse error: {e}")));
            }
            Ok(Value::Array(batch)) => {
                for m in batch {
                    spawn_one(&mut inflight, tools.clone(), m, tx.clone());
                }
            }
            Ok(m) => spawn_one(&mut inflight, tools.clone(), m, tx.clone()),
        }
    }
    while inflight.join_next().await.is_some() {}
    drop(tx);
    let _ = w.await;
    Ok(())
}

fn spawn_one(
    set: &mut tokio::task::JoinSet<()>,
    tools: Arc<CrewTools>,
    m: Value,
    tx: tokio::sync::mpsc::UnboundedSender<Value>,
) {
    set.spawn(async move {
        if let Some(resp) = tools.handle(&m).await {
            let _ = tx.send(resp);
        }
    });
}

/// Entry point for `dev-team mcp`: serve on stdin/stdout.
pub async fn serve_stdio(tools: Arc<CrewTools>) -> Result<()> {
    serve(
        tools,
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::testutil::FakeRunner;

    fn tools(d: &std::path::Path, fake: Arc<FakeRunner>) -> Arc<CrewTools> {
        Arc::new(CrewTools {
            runner: fake,
            memory: MemoryStore::new(d.join("mem")),
            lessons: LessonStore::new(d.join("lessons.jsonl")),
            cron: CronStore::new(d.join("cron.json")),
            tasks_dir: d.join("tasks"),
            cwd: d.to_path_buf(),
            default_agent: "dev-team".into(),
        })
    }

    async fn rpc(t: &CrewTools, v: Value) -> Value {
        t.handle(&v).await.expect("response")
    }

    fn call(id: u32, name: &str, args: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})
    }

    #[tokio::test]
    async fn handshake_and_list() {
        let d = tempfile::tempdir().unwrap();
        let t = tools(d.path(), FakeRunner::new(vec![]));
        let r = rpc(&t, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}})).await;
        assert_eq!(r["id"], 1);
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        assert_eq!(r["result"]["serverInfo"]["name"], "dev-team");
        assert!(t
            .handle(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await
            .is_none());
        let r = rpc(&t, json!({"jsonrpc":"2.0","id":"a","method":"tools/list"})).await;
        assert_eq!(r["id"], "a");
        let names: Vec<&str> = r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        for n in ["remember", "learn", "spawn_run", "cron_add", "task_run"] {
            assert!(names.contains(&n), "{n}");
        }
        assert!(r["result"]["tools"][0]["inputSchema"].is_object());
        assert_eq!(
            rpc(&t, json!({"jsonrpc":"2.0","id":2,"method":"ping"})).await["result"],
            json!({})
        );
        let r = rpc(&t, json!({"jsonrpc":"2.0","id":3,"method":"nope"})).await;
        assert_eq!(r["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn remember_learn_cron() {
        let d = tempfile::tempdir().unwrap();
        let t = tools(d.path(), FakeRunner::new(vec![]));
        let r = rpc(
            &t,
            call(1, "remember", json!({"text":"uses tabs","tags":["style"]})),
        )
        .await;
        assert_eq!(r["result"]["isError"], false);
        let mem = t.memory.list().unwrap();
        assert_eq!(mem.len(), 1);
        assert_eq!(mem[0].tags, vec!["style"]);
        assert!(mem[0].repo_scope.is_some());
        rpc(
            &t,
            call(2, "remember", json!({"text":"global thing","global":true})),
        )
        .await;
        assert!(t.memory.list().unwrap()[1].repo_scope.is_none());
        rpc(&t, call(3, "learn", json!({"text":"never force push"}))).await;
        assert_eq!(t.lessons.list().unwrap().len(), 1);

        let r = rpc(
            &t,
            call(
                4,
                "cron_add",
                json!({"schedule":"every 1h","prompt":"ping"}),
            ),
        )
        .await;
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(t.cron.list().unwrap().len(), 1);
        let r = rpc(
            &t,
            call(5, "cron_add", json!({"schedule":"garbage","prompt":"x"})),
        )
        .await;
        assert_eq!(r["result"]["isError"], true);
        let r = rpc(&t, call(6, "cron_list", json!({}))).await;
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("every 1h"));
    }

    #[tokio::test]
    async fn errors_are_tool_errors_or_rpc_errors() {
        let d = tempfile::tempdir().unwrap();
        let t = tools(d.path(), FakeRunner::new(vec![]));
        let r = rpc(&t, call(1, "remember", json!({}))).await;
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("missing required"));
        let r = rpc(&t, call(2, "nonexistent", json!({}))).await;
        assert_eq!(r["error"]["code"], -32602);
        let r = rpc(
            &t,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{}}),
        )
        .await;
        assert_eq!(r["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn spawn_run_and_task_run_use_runner() {
        let d = tempfile::tempdir().unwrap();
        let fake = FakeRunner::new(vec![Ok("sub answer")]);
        let t = tools(d.path(), fake.clone());
        let r = rpc(
            &t,
            call(1, "spawn_run", json!({"prompt":"research x","agent":"r"})),
        )
        .await;
        assert_eq!(r["result"]["content"][0]["text"], "sub answer");
        let c = fake.calls();
        assert_eq!((c[0].0.as_str(), c[0].1.as_str()), ("r", "research x"));
        assert!(c[0].2.as_ref().unwrap().starts_with("spawn-"));

        let fake = FakeRunner::new(vec![Ok(r#"["only"]"#), Ok("done"), Ok("PASS")]);
        let t = tools(d.path(), fake);
        let r = rpc(&t, call(2, "task_run", json!({"goal":"do it"}))).await;
        assert_eq!(r["result"]["isError"], false, "{r}");
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("1/1"));
        let r = rpc(&t, call(3, "task_run", json!({}))).await;
        assert_eq!(r["result"]["isError"], true);
    }

    #[tokio::test]
    async fn serves_over_streams() {
        let d = tempfile::tempdir().unwrap();
        let t = tools(d.path(), FakeRunner::new(vec![]));
        let input = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
            "".into(),
            "{not json".into(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string(),
        ]
        .join("\n");
        let (mut client, server) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server);
        let h = tokio::spawn(serve(t, tokio::io::BufReader::new(sr), sw));
        client.write_all(input.as_bytes()).await.unwrap();
        client.write_all(b"\n").await.unwrap();
        client.shutdown().await.unwrap();
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut client, &mut out)
            .await
            .unwrap();
        h.await.unwrap().unwrap();
        let msgs: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(msgs.len(), 3);
        assert!(msgs.iter().any(|m| m["id"] == 1 && m["result"].is_object()));
        assert!(msgs
            .iter()
            .any(|m| m["id"] == 2 && m["result"]["tools"].is_array()));
        assert!(msgs.iter().any(|m| m["error"]["code"] == -32700));
    }
}
