//! Minimal MCP stdio server (newline-delimited JSON-RPC 2.0) exposing crew tools to a headless
//! `claude` process: remember, learn, spawn_run, cron_add, cron_list, task_run.
use crate::cron::{AgentRunner, CronStore};
use crate::store::lessons::LessonStore;
use crate::store::memory::MemoryStore;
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
    /// Session-bound host for the engine's remaining crew tools (artifact_*, browser, knowledge,
    /// run_*, ledger, crewlog, radar/ops, ...). Absent: only the native catalog is served.
    pub host: Option<Arc<dyn crate::tools::ToolHost>>,
}

/// Approver for the MCP-side host: under the claude backend the PreToolUse hook already asked
/// (or denied) for `mcp__dev-team__*` before the call reached this process, so a second prompt
/// would only dead-end. Deny rules, governance and the blocklist still apply in the host's gate.
pub struct HookApproved;

#[async_trait::async_trait]
impl crate::tools::Approver for HookApproved {
    async fn approve(&self, tool: &str, input: &Value, _reason: &str) -> bool {
        // The hook cannot see input-dependent prompts: the raw `cdp` op is never approved here.
        !(tool == "browser" && input.get("op").and_then(Value::as_str) == Some("cdp"))
    }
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
            host: None,
        }
    }

    pub fn with_host(mut self, host: Arc<dyn crate::tools::ToolHost>) -> Self {
        self.host = Some(host);
        self
    }

    /// Specs served from the engine host: everything it holds that is not a file/shell builtin
    /// and not already in the native list.
    fn host_specs(&self, native: &[ToolSpec]) -> Vec<ToolSpec> {
        let Some(h) = &self.host else { return vec![] };
        let builtin: Vec<String> = crate::tools::builtin::builtin_specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        h.specs()
            .into_iter()
            .filter(|s| !builtin.contains(&s.name) && !native.iter().any(|n| n.name == s.name))
            .collect()
    }

    pub fn native_specs(&self) -> Vec<ToolSpec> {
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
            t("spawn_sub_agents", "Fan out to several sub-agents in parallel and block until all finish. agents: [{agent_or_mode, prompt}].",
              json!({"agents":{"type":"array","items":{"type":"object","properties":{"agent_or_mode":{"type":"string"},"prompt":{"type":"string"}},"required":["prompt"]}}}),
              &["agents"]),
            t("resource_status", "Free memory, load average and the concurrent subagent cap.", json!({}), &[]),
        ]
        .into_iter()
        .chain(crate::crewcat::specs())
        .collect()
    }

    /// Native catalog plus the host's crew tools.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut v = self.native_specs();
        let extra = self.host_specs(&v);
        v.extend(extra);
        v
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
        // A session bound with a blocklist (channel member) never gets the verb back through MCP.
        if let Ok(list) = std::env::var("DEV_TEAM_BLOCKED_TOOLS") {
            let blocked: Vec<String> = list
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if crate::crews::is_blocked(&blocked, name) {
                return Err(anyhow!(
                    "channel_blocked_tool: `{name}` is not available to channel members"
                ));
            }
        }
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
            "resource_status" => Ok(crate::runs::resource_status_text()),
            "spawn_sub_agents" => {
                let list = args
                    .get("agents")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                    .ok_or_else(|| anyhow!("missing required argument 'agents'"))?;
                let mut futs = vec![];
                for t in list {
                    let p = t
                        .get("prompt")
                        .and_then(Value::as_str)
                        .filter(|p| !p.trim().is_empty())
                        .ok_or_else(|| anyhow!("every agent needs a `prompt`"))?;
                    let agent = t
                        .get("agent_or_mode")
                        .and_then(Value::as_str)
                        .filter(|a| !a.is_empty())
                        .map(String::from)
                        .unwrap_or_else(|| self.default_agent.clone());
                    let session =
                        format!("spawn-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
                    let runner = self.runner.clone();
                    let p = p.to_string();
                    futs.push(async move { runner.run(&agent, &p, Some(session)).await });
                }
                let res = futures::future::join_all(futs).await;
                Ok(res
                    .into_iter()
                    .enumerate()
                    .map(|(i, r)| match r {
                        Ok(t) => format!("## {}\n{t}", i + 1),
                        Err(e) => format!("## {} (failed)\n{e:#}", i + 1),
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n"))
            }
            other => {
                if crate::crewcat::names().iter().any(|n| n == other) {
                    return self.catalog().call(other, args).await;
                }
                if let Some(h) = &self.host {
                    if self
                        .host_specs(&self.native_specs())
                        .iter()
                        .any(|t| t.name == other)
                    {
                        let o = h.execute(other, args.clone()).await;
                        return if o.is_error {
                            Err(anyhow!("{}", o.content))
                        } else {
                            Ok(o.content)
                        };
                    }
                }
                bail!("unknown tool '{other}'")
            }
        }
    }

    /// The shared catalog (cron, tasks, monitors, notify, memory, workflows, skills) over this
    /// server's stores, so `mcp serve` and the Bedrock engine expose one tool set.
    pub fn catalog(&self) -> crate::crewcat::Catalog {
        let mut c = crate::crewcat::Catalog::new(Some(self.runner.clone()), self.cwd.clone());
        c.memory = self.memory.clone();
        c.lessons = self.lessons.clone();
        c.cron = self.cron.clone();
        c.tasks_dir = self.tasks_dir.clone();
        c.default_agent = self.default_agent.clone();
        c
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
                let (text, imgs) = crate::computer_use::split_images(&text);
                let mut content = vec![json!({"type":"text","text":text})];
                for (f, d) in imgs {
                    let f = if f == "jpg" { "jpeg".to_string() } else { f };
                    content.push(json!({"type":"image","data":d,"mimeType":format!("image/{f}")}));
                }
                ok(id, json!({"content":content,"isError":is_err}))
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
            host: None,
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
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("started task run"),
            "{r}"
        );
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
