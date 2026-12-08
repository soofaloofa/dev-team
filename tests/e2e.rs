//! End-to-end tests driving the real `dev-team` binary against a fake Bedrock Converse endpoint.
use serde_json::Value;
use std::collections::VecDeque;
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct Env {
    _t: TempDir,
    home: PathBuf,
    work: PathBuf,
    endpoint: String,
    log: PathBuf,
}

const REPLY: &str = r#"{"output":{"message":{"role":"assistant","content":[{"text":"fake reply"}]}},"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#;

/// A fake Bedrock Converse endpoint: appends every raw request to `log` and answers the next
/// reply of `script` (a JSON file holding a list of `{stopReason, content, usage}`), falling back
/// to `REPLY` when there is no script or it is used up.
fn fake_bedrock(log: PathBuf, script: Option<&Path>) -> String {
    let queue: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(
        script
            .map(|p| {
                let v: Vec<Value> =
                    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
                v.iter()
                    .map(|r| {
                        serde_json::json!({
                            "output": {"message": {"role": "assistant", "content": r["content"]}},
                            "stopReason": r["stopReason"],
                            "usage": r["usage"],
                        })
                        .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default(),
    ));
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut s) = conn else { continue };
            let log = log.clone();
            let queue = queue.clone();
            std::thread::spawn(move || {
                use std::io::Read;
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    let Ok(n) = s.read(&mut tmp) else { return };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let txt = String::from_utf8_lossy(&buf).to_string();
                    if let Some(i) = txt.find("\r\n\r\n") {
                        let cl = txt[..i]
                            .to_lowercase()
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() >= i + 4 + cl {
                            break;
                        }
                    }
                }
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)
                {
                    let _ = writeln!(f, "REQUEST\n{}\nEND", String::from_utf8_lossy(&buf));
                }
                let reply = queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| REPLY.to_string());
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = s.write_all(resp.as_bytes());
            });
        }
    });
    format!("http://{addr}")
}

fn env() -> Env {
    env_with_script(None)
}

/// Like `env`, with the fake endpoint answering `script` (see `fake_bedrock`) in order.
fn env_with_script(script: Option<Value>) -> Env {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let work = t.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let log = t.path().join("bedrock.log");
    let script_file = script.map(|v| {
        let p = t.path().join("script.json");
        std::fs::write(&p, v.to_string()).unwrap();
        p
    });
    let endpoint = fake_bedrock(log.clone(), script_file.as_deref());
    let work = std::fs::canonicalize(work).unwrap();
    Env {
        _t: t,
        home,
        work,
        endpoint,
        log,
    }
}

impl Env {
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dev-team"));
        c.args(args)
            .current_dir(&self.work)
            .env("DEV_TEAM_HOME", &self.home)
            .env("HOME", self.work.parent().unwrap())
            .env("DEV_TEAM_BACKEND", "bedrock")
            .env("DEV_TEAM_BEDROCK_ENDPOINT", &self.endpoint)
            .env("DEV_TEAM_BEDROCK_STREAMING", "0")
            .env("AWS_BEARER_TOKEN_BEDROCK", "tok")
            .env("AWS_REGION", "us-east-1")
            .env_remove("AWS_PROFILE")
            .env_remove("DEV_TEAM_APPROVAL_MODE");
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).stdin(Stdio::null()).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(
            o.status.success(),
            "{args:?} failed: {}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).to_string()
    }
    fn with_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut c = self
            .cmd(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        c.wait_with_output().unwrap()
    }
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
    /// Number of model requests the fake endpoint has seen.
    fn requests(&self) -> usize {
        self.log().matches("REQUEST\n").count()
    }
}

fn first_field(out: &str) -> String {
    out.lines()
        .next()
        .unwrap()
        .split('\t')
        .next()
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn run_json_persists_session_and_continues() {
    let e = env();
    let out = e.ok(&["run", "--json", "say", "hello"]);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["text"], "fake reply");
    assert_eq!(v["usage"]["output_tokens"], 2);
    let sid = v["session_id"].as_str().unwrap().to_string();

    // The prompt reached the model endpoint, with the crew tools mounted in-process.
    let log = e.log();
    assert!(log.contains("say hello"), "{log}");
    assert!(log.contains("toolConfig"), "{log}");

    let list = e.ok(&["sessions", "list"]);
    assert!(list.contains(&sid) && list.contains("say hello"), "{list}");
    let show = e.ok(&["sessions", "show", &sid]);
    assert!(
        show.contains("[user]") && show.contains("fake reply"),
        "{show}"
    );
    assert!(e.ok(&["sessions", "search", "hello"]).contains(&sid));

    // Second turn replays the stored history.
    let out = e.ok(&["run", "--json", "--session", &sid, "again"]);
    assert_eq!(
        serde_json::from_str::<Value>(out.trim()).unwrap()["session_id"],
        sid.as_str()
    );
    assert!(e.log().contains("fake reply"), "{}", e.log());

    e.ok(&["sessions", "rm", &sid]);
    assert!(!e.ok(&["sessions", "list"]).contains(&sid));
}

#[test]
fn run_streams_text_and_reads_prompt_from_stdin() {
    let e = env();
    let o = e.with_stdin(&["run", "-"], "from stdin please");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("fake reply"));
    assert!(e.log().contains("from stdin please"));
}

#[test]
fn piped_chat_runs_slash_commands_as_commands_not_prompts() {
    let e = env();
    let o = e.with_stdin(
        &["chat"],
        "hi\n/learn piped-lesson-xyz\n/sessions\n/memory\n/quit\n/learn after-quit-abc\n",
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let err = String::from_utf8_lossy(&o.stderr);
    // The commands ran (whether typed before or during the turn) ...
    assert!(err.contains("lesson") && err.contains("saved"), "{err}");
    // ... exactly one model turn happened, and no slash command reached the model.
    let log = e.log();
    assert_eq!(e.requests(), 1, "{log}");
    assert!(
        !log.contains("/learn") && !log.contains("/sessions"),
        "{log}"
    );
    // /quit ended the session before the trailing command.
    assert!(
        !err.contains("lesson") || err.matches("saved").count() == 1,
        "{err}"
    );
    let lessons = e.ok(&["lessons", "list"]);
    assert!(!lessons.contains("after-quit-abc"), "{lessons}");
}

#[test]
fn piped_chat_with_eof_during_a_turn_still_ends_and_runs_trailing_commands() {
    let e = env();
    let o = e.with_stdin(&["chat"], "hi\n/sessions\n");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let log = e.log();
    assert_eq!(e.requests(), 1, "{log}");
    assert!(!log.contains("/sessions"));
}

#[test]
fn memory_and_lessons_roundtrip_and_reach_the_prompt() {
    let e = env();
    let id = e.ok(&[
        "memory",
        "add",
        "--global",
        "--tag",
        "db",
        "the project uses postgres sixteen",
    ]);
    let id = id.trim().to_string();
    assert!(e.ok(&["memory", "list"]).contains("postgres sixteen"));
    assert!(e.ok(&["memory", "search", "postgres"]).contains(&id));
    assert!(!e.ok(&["memory", "search", "zebra"]).contains(&id));

    let lid = e.ok(&[
        "lessons",
        "add",
        "--global",
        "always run cargo fmt before committing",
    ]);
    assert!(e.ok(&["lessons", "list"]).contains("cargo fmt"));

    e.ok(&["run", "--json", "which postgres version?"]);
    let log = e.log();
    assert!(
        log.contains("postgres sixteen"),
        "memory not injected: {log}"
    );
    assert!(log.contains("cargo fmt"), "lesson not injected: {log}");

    e.ok(&["memory", "rm", &id]);
    assert!(!e.ok(&["memory", "list"]).contains("postgres sixteen"));
    e.ok(&["lessons", "rm", lid.trim()]);
    assert!(!e.ok(&["lessons", "list"]).contains("cargo fmt"));
}

#[test]
fn agents_list_and_show() {
    let e = env();
    assert!(e.ok(&["agents", "list"]).contains("dev-team"));
    let dir = e.work.join(".dev-team/agents");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("poet.json"),
        r#"{"name":"poet","description":"writes verse","prompt":"You are a poet named Zorblax."}"#,
    )
    .unwrap();
    assert!(e.ok(&["agents", "list"]).contains("poet"));
    assert!(e.ok(&["agents", "show", "poet"]).contains("Zorblax"));
    e.ok(&["run", "--json", "--agent", "poet", "a poem"]);
    assert!(e.log().contains("Zorblax"));
}

#[test]
fn cron_command_and_agent_jobs() {
    let e = env();
    let marker = e.work.join("marker.txt");
    let cmd = format!("echo cron-ran > {}", marker.display());
    let id = first_field(&e.ok(&[
        "cron",
        "add",
        "at 2000-01-01 00:00",
        "--command",
        &cmd,
        "marker job",
    ]));
    let id2 = first_field(&e.ok(&["cron", "add", "every 1h", "summarize", "the", "repo"]));
    let list = e.ok(&["cron", "list"]);
    assert!(list.contains(&id) && list.contains(&id2), "{list}");

    // Agent job through the engine and the fake endpoint.
    let out = e.ok(&["cron", "run", &id2]);
    assert!(out.contains("fake reply"), "{out}");
    assert!(e.log().contains("summarize the repo"));

    // Due command job (one-shot in the past) via run-due.
    let out = e.ok(&["cron", "run-due"]);
    assert!(out.contains(&id), "{out}");
    assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "cron-ran");
    // One-shot is now finished: nothing due.
    assert!(e.ok(&["cron", "run-due"]).contains("no jobs due"));

    e.ok(&["cron", "disable", &id2]);
    assert!(e.ok(&["cron", "list"]).contains("off"));
    e.ok(&["cron", "rm", &id]);
    assert!(!e.ok(&["cron", "list"]).contains(&id));
}

#[test]
fn doctor_reports_aws() {
    let e = env();
    let out = e.ok(&["doctor", "--offline"]);
    assert!(!out.contains("claude"), "{out}");
    assert!(
        out.contains("aws credentials") && out.contains("aws region"),
        "{out}"
    );

    // Bedrock with a bearer token and region passes the credential checks.
    let o = e
        .cmd(&["--backend", "bedrock", "doctor", "--offline"])
        .env("AWS_REGION", "us-west-2")
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{s}");
    assert!(
        s.contains("[ok  ] aws credentials") && s.contains("us-west-2"),
        "{s}"
    );

    // Bedrock without credentials fails.
    let o = e
        .cmd(&["--backend", "bedrock", "doctor", "--offline"])
        .env_remove("AWS_BEARER_TOKEN_BEDROCK")
        .env_remove("AWS_ACCESS_KEY_ID")
        .env_remove("AWS_SECRET_ACCESS_KEY")
        .output()
        .unwrap();
    assert!(!o.status.success());
}

#[test]
fn setup_writes_config_and_dirs() {
    let e = env();
    e.ok(&["setup", "--yes", "--region", "eu-west-1"]);
    let cfg = std::fs::read_to_string(e.home.join("config.toml")).unwrap();
    assert!(cfg.contains("eu-west-1"), "{cfg}");
    assert!(Path::new(&e.home.join("agents/reviewer.json")).exists());
    assert!(e.home.join("sessions").is_dir());
    assert!(e.ok(&["agents", "list"]).contains("reviewer"));
}

#[test]
fn bad_backend_is_rejected() {
    let e = env();
    let o = e.run(&["--backend", "nope", "sessions", "list"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("backend"));
}

#[test]
fn claude_backend_is_removed_with_a_clear_error() {
    let e = env();
    let o = e.run(&["--backend", "claude", "sessions", "list"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("the claude backend was removed; use backend = \"bedrock\""),
        "{err}"
    );
    let o = e
        .cmd(&["sessions", "list"])
        .env("DEV_TEAM_BACKEND", "claude")
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("claude backend was removed"));
}

#[test]
fn task_status_empty() {
    let e = env();
    assert!(e.ok(&["task", "status"]).trim().is_empty());
    assert!(!e.run(&["task", "status", "task-nope"]).status.success());
}

#[test]
fn scripted_tool_use_round_trips_the_tool_result() {
    let e = env_with_script(Some(serde_json::json!([
        {
            "stopReason": "tool_use",
            "content": [{"toolUse": {"toolUseId": "t1", "name": "bash", "input": {"command": "echo TOKEN_$((7*1000))"}}}],
            "usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 15}
        },
        {
            "stopReason": "end_turn",
            "content": [{"text": "all done"}],
            "usage": {"inputTokens": 20, "outputTokens": 3, "totalTokens": 23}
        }
    ])));
    let out = e.ok(&["run", "--json", "--approval", "auto", "say hi via bash"]);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["text"], "all done");
    assert_eq!(e.requests(), 2, "{}", e.log());
    // Only the second request carries the tool result, and it holds the command output.
    let log = e.log();
    let second = log.split("REQUEST\n").nth(2).unwrap();
    assert!(second.contains("toolResult"), "{second}");
    assert!(!log
        .split("REQUEST\n")
        .nth(1)
        .unwrap()
        .contains("toolResult"));
    // The output (computed by the shell, so absent from the command text) sits inside a toolResult.
    let reqs = request_bodies(&e);
    let results = tool_results(&reqs[1]);
    assert_eq!(results.len(), 1, "{second}");
    assert!(results[0].contains("TOKEN_7000"), "{results:?}");
}

/// JSON bodies of the model requests the fake endpoint logged.
fn request_bodies(e: &Env) -> Vec<Value> {
    e.log()
        .split("REQUEST\n")
        .skip(1)
        .map(|r| {
            let body = r.split("\r\n\r\n").nth(1).unwrap();
            serde_json::from_str(body.trim_end().trim_end_matches("END").trim()).unwrap()
        })
        .collect()
}

#[test]
fn system_stays_identical_and_memory_rides_in_the_user_message() {
    let e = env();
    e.ok(&[
        "memory",
        "add",
        "--global",
        "the project uses postgres sixteen",
    ]);
    let o = e.with_stdin(
        &["chat"],
        "which postgres version?\nthanks, now something else\n",
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let reqs = request_bodies(&e);
    assert_eq!(reqs.len(), 2, "{}", e.log());
    assert_eq!(reqs[0]["system"], reqs[1]["system"]);
    assert_eq!(reqs[0]["toolConfig"], reqs[1]["toolConfig"]);
    assert!(!reqs[0]["system"].to_string().contains("postgres sixteen"));
    let first_user = reqs[0]["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(first_user.starts_with("<context>"), "{first_user}");
    assert!(first_user.contains("postgres sixteen"), "{first_user}");
}

/// The text of every `toolResult` block in a request body.
fn tool_results(req: &Value) -> Vec<String> {
    req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap().iter())
        .filter_map(|b| b.get("toolResult"))
        .map(|r| r["content"].to_string())
        .collect()
}

fn tool_names(req: &Value) -> Vec<String> {
    req["toolConfig"]["tools"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| t["toolSpec"]["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn bash_round(cmd: &str, input_tokens: u64) -> Value {
    serde_json::json!({
        "stopReason": "tool_use",
        "content": [{"toolUse": {"toolUseId": format!("t{}", cmd.len()), "name": "bash", "input": {"command": cmd}}}],
        "usage": {"inputTokens": input_tokens, "outputTokens": 5, "totalTokens": input_tokens + 5}
    })
}

#[test]
fn meter_rides_with_the_tool_result_but_not_the_first_request() {
    let e = env_with_script(Some(serde_json::json!([
        bash_round("echo one", 1000),
        {"stopReason": "end_turn", "content": [{"text": "done"}],
         "usage": {"inputTokens": 1200, "outputTokens": 3, "totalTokens": 1203}}
    ])));
    e.ok(&["run", "--json", "--approval", "auto", "go"]);
    let reqs = request_bodies(&e);
    assert_eq!(reqs.len(), 2, "{}", e.log());
    assert!(!reqs[0]["messages"].to_string().contains("[meter]"));
    let last = reqs[1]["messages"].as_array().unwrap().last().unwrap();
    let blocks = last["content"].as_array().unwrap();
    assert!(blocks[0].get("toolResult").is_some(), "{last}");
    let meter = blocks
        .iter()
        .filter_map(|b| b["text"].as_str())
        .find(|t| t.starts_with("[meter]"))
        .unwrap_or_else(|| panic!("no meter block in {last}"));
    assert!(meter.starts_with("[meter] iter 1/"), "{meter}");
}

#[test]
fn tools_start_small_and_tool_search_loads_more_stably() {
    let e = env_with_script(Some(serde_json::json!([
        {"stopReason": "tool_use",
         "content": [{"toolUse": {"toolUseId": "s1", "name": "tool_search", "input": {"query": "select:remember"}}}],
         "usage": {"inputTokens": 100, "outputTokens": 5, "totalTokens": 105}},
        {"stopReason": "end_turn", "content": [{"text": "loaded"}],
         "usage": {"inputTokens": 120, "outputTokens": 3, "totalTokens": 123}},
        {"stopReason": "end_turn", "content": [{"text": "again"}],
         "usage": {"inputTokens": 130, "outputTokens": 3, "totalTokens": 133}}
    ])));
    let o = e.with_stdin(&["chat"], "find me a memory tool\nand once more\n");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let reqs = request_bodies(&e);
    assert_eq!(reqs.len(), 3, "{}", e.log());
    let first = tool_names(&reqs[0]);
    assert!(first.len() <= 12, "{first:?}");
    assert!(first.contains(&"tool_search".to_string()), "{first:?}");
    assert!(first.contains(&"bash".to_string()), "{first:?}");
    assert!(!first.contains(&"remember".to_string()), "{first:?}");
    let second = tool_names(&reqs[1]);
    assert!(second.contains(&"remember".to_string()), "{second:?}");
    // the array is stable from then on, including the next turn
    assert_eq!(reqs[1]["toolConfig"], reqs[2]["toolConfig"]);
}

#[test]
fn the_binary_refuses_to_run_as_a_cli_inside_a_member_session() {
    let e = env();
    let o = e
        .cmd(&["sessions", "list"])
        .env("DEV_TEAM_BLOCKED_TOOLS", "notify")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(126));
    assert!(String::from_utf8_lossy(&o.stderr).contains("not available"));
    // an empty value is not a member session
    let o = e
        .cmd(&["sessions", "list"])
        .env("DEV_TEAM_BLOCKED_TOOLS", "")
        .output()
        .unwrap();
    assert!(o.status.success());
}

fn end_round(text: &str) -> Value {
    serde_json::json!({"stopReason": "end_turn", "content": [{"text": text}],
        "usage": {"inputTokens": 1300, "outputTokens": 3, "totalTokens": 1303}})
}

/// Start a session (one plain turn), then run a second turn on it against a script whose first
/// round is the bash command `mk(context file)`. Returns the env (its log holds the second turn
/// only) and the context file.
fn ctx_turn(mode: &str, mk: impl Fn(&Path) -> String) -> (Env, PathBuf) {
    let e = env();
    let out = e.ok(&["run", "--json", "start ORIGINALWORD"]);
    let sid = serde_json::from_str::<Value>(out.trim()).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let f = std::fs::canonicalize(&e.home)
        .unwrap()
        .join("scratch/ctx")
        .join(&sid)
        .join("context.json");
    let script = serde_json::json!([bash_round(&mk(&f), 1000), end_round("done")]);
    let script_file = e._t.path().join("script2.json");
    std::fs::write(&script_file, script.to_string()).unwrap();
    let log = e._t.path().join("second.log");
    let endpoint = fake_bedrock(log.clone(), Some(&script_file));
    let e = Env { endpoint, log, ..e };
    e.ok(&[
        "run",
        "--json",
        "--session",
        &sid,
        "--approval",
        mode,
        "next",
    ]);
    (e, f)
}

fn sed_cmd(f: &Path) -> String {
    // split pattern: the command text itself must not carry the word it removes
    format!("sed -i.bak 's/ORIGINAL[W]ORD/EDITEDWORD/' {}", f.display())
}

#[test]
fn the_model_edits_its_context_file_through_bash_and_the_next_request_reflects_it() {
    let (e, f) = ctx_turn("auto", sed_cmd);
    let reqs = request_bodies(&e);
    assert_eq!(reqs.len(), 2, "{}", e.log());
    let first = reqs[0]["messages"].to_string();
    assert!(first.contains("ORIGINALWORD"), "{first}");
    let second = reqs[1]["messages"].to_string();
    assert!(second.contains("EDITEDWORD"), "{second}");
    assert!(!second.contains("ORIGINALWORD"), "{second}");
    assert!(second.contains("context file edited:"), "{second}");
    assert!(second.contains("toolResult"), "the tool result is kept");
    assert!(std::fs::read_to_string(&f).unwrap().contains("EDITEDWORD"));
    // the stored session matches what the model now sees
    let sid = f.parent().unwrap().file_name().unwrap().to_str().unwrap();
    let show = e.ok(&["sessions", "show", sid]);
    assert!(
        show.contains("EDITEDWORD") && !show.contains("ORIGINALWORD"),
        "{show}"
    );
}

#[test]
fn readonly_sessions_cannot_edit_the_context_file() {
    let (e, f) = ctx_turn("readonly", sed_cmd);
    let reqs = request_bodies(&e);
    assert_eq!(reqs.len(), 2, "{}", e.log());
    let second = reqs[1]["messages"].to_string();
    assert!(
        second.contains("ORIGINALWORD") && second.contains("Denied"),
        "{second}"
    );
    assert!(!second.contains("context file edited"), "{second}");
    assert!(std::fs::read_to_string(&f)
        .unwrap()
        .contains("ORIGINALWORD"));
}

#[test]
fn an_invalid_context_file_edit_is_ignored_with_a_note() {
    let (e, f) = ctx_turn("auto", |f| format!("echo '{{ broken' > {}", f.display()));
    let reqs = request_bodies(&e);
    let second = reqs[1]["messages"].to_string();
    assert!(second.contains("context file edit ignored"), "{second}");
    assert!(second.contains("ORIGINALWORD"), "{second}");
    assert!(std::fs::read_to_string(&f)
        .unwrap()
        .contains("ORIGINALWORD"));
}
