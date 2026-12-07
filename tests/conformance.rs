//! Harness-parity style conformance: the same scenarios are driven through the real binary
//! against a scripted mock Bedrock Converse server (no network).
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct Mock {
    url: String,
    reqs: Arc<Mutex<Vec<String>>>,
}

/// Serves each scripted (status, body) reply to one connection, in order.
fn mock(replies: Vec<(u16, String)>) -> Mock {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let r2 = reqs.clone();
    std::thread::spawn(move || {
        for (status, body) in replies {
            let Ok((mut s, _)) = l.accept() else { return };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = s.read(&mut tmp).unwrap_or(0);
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
            r2.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf).to_string());
            let resp = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });
    Mock { url, reqs }
}

fn text_reply(t: &str) -> (u16, String) {
    (
        200,
        json!({"output":{"message":{"role":"assistant","content":[{"text":t}]}},
            "stopReason":"end_turn","usage":{"inputTokens":11,"outputTokens":4}})
        .to_string(),
    )
}

fn tool_reply(name: &str, input: Value) -> (u16, String) {
    (
        200,
        json!({"output":{"message":{"role":"assistant","content":[
            {"text":"using tool"},{"toolUse":{"toolUseId":"tu1","name":name,"input":input}}]}},
            "stopReason":"tool_use","usage":{"inputTokens":9,"outputTokens":3}})
        .to_string(),
    )
}

struct Env {
    _t: TempDir,
    home: PathBuf,
    work: PathBuf,
}

fn env() -> Env {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let work = t.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(work).unwrap();
    Env { _t: t, home, work }
}

impl Env {
    fn run(&self, m: &Mock, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_dev-team"))
            .args(args)
            .current_dir(&self.work)
            .env("DEV_TEAM_HOME", &self.home)
            .env("HOME", self.work.parent().unwrap())
            .env("DEV_TEAM_BACKEND", "bedrock")
            .env("DEV_TEAM_APPROVAL_MODE", "auto")
            .env("DEV_TEAM_BEDROCK_STREAMING", "off")
            .env("DEV_TEAM_BEDROCK_ENDPOINT", &m.url)
            .env("AWS_BEARER_TOKEN_BEDROCK", "tok")
            .env("AWS_REGION", "us-east-1")
            .env_remove("AWS_PROFILE")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
    fn ok(&self, m: &Mock, args: &[&str]) -> String {
        let o = self.run(m, args);
        assert!(
            o.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).to_string()
    }
}

#[test]
fn scenario_plain_text_turn() {
    let e = env();
    let m = mock(vec![text_reply("hello there")]);
    let out = e.ok(&m, &["run", "--json", "hi"]);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["text"], "hello there");
    assert_eq!(v["usage"]["input_tokens"], 11);
    assert_eq!(v["usage"]["output_tokens"], 4);
    let r = m.reqs.lock().unwrap();
    assert!(r[0].starts_with("POST /model/"), "{}", r[0]);
    assert!(r[0].to_lowercase().contains("authorization: bearer tok"));
}

#[test]
fn scenario_tool_roundtrip() {
    let e = env();
    std::fs::write(e.work.join("note.txt"), "secret-content-42").unwrap();
    let m = mock(vec![
        tool_reply("read_file", json!({"path":"note.txt"})),
        text_reply("file says it"),
    ]);
    let out = e.ok(&m, &["run", "--json", "read", "note.txt"]);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["text"], "file says it");
    let r = m.reqs.lock().unwrap();
    assert_eq!(r.len(), 2);
    assert!(r[1].contains("toolResult") && r[1].contains("secret-content-42"));
}

#[test]
fn scenario_throttle_then_success() {
    let e = env();
    let m = mock(vec![
        (429, r#"{"message":"Too many requests"}"#.into()),
        text_reply("recovered"),
    ]);
    let out = e.ok(&m, &["run", "--json", "hi"]);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["text"], "recovered");
    assert_eq!(m.reqs.lock().unwrap().len(), 2);
}

#[test]
fn scenario_hard_error_exits_nonzero() {
    let e = env();
    let m = mock(vec![(400, r#"{"message":"bad request"}"#.into())]);
    let o = e.run(&m, &["run", "hi"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("HTTP 400"));
}

#[test]
fn scenario_session_persists_and_resumes() {
    let e = env();
    let m = mock(vec![text_reply("one"), text_reply("two")]);
    let out = e.ok(&m, &["run", "--json", "first"]);
    let sid = serde_json::from_str::<Value>(out.trim()).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let out = e.ok(&m, &["run", "--json", "--session", &sid, "second"]);
    assert_eq!(
        serde_json::from_str::<Value>(out.trim()).unwrap()["text"],
        "two"
    );
    // Resumed turn replays history: first user msg, assistant reply, then the new prompt.
    let r = m.reqs.lock().unwrap();
    assert!(r[1].contains("first") && r[1].contains("one") && r[1].contains("second"));
    drop(r);
    let logs = e.ok(&m, &["logs", "--session", &sid]);
    assert!(logs.contains("first") && logs.contains("two"), "{logs}");
    // `status` exits 1 when no gateway answers; the report is still printed.
    let o = e.run(&m, &["status"]);
    assert_eq!(o.status.code(), Some(1));
    let status = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(status.contains("sessions:  1") && status.contains("gateway:   not running"));
}

#[test]
fn stop_without_gateway_and_stale_pid() {
    let e = env();
    let m = mock(vec![]);
    assert!(e.ok(&m, &["stop"]).contains("not running"));
    // A pid file pointing at a dead process is treated as not running and cleaned up.
    std::fs::write(e.home.join("gateway.pid"), "999999999").unwrap();
    assert!(e.ok(&m, &["stop"]).contains("not running"));
    assert!(!e.home.join("gateway.pid").exists());
}

#[test]
fn help_lists_command_groups() {
    let e = env();
    let m = mock(vec![]);
    let h = e.ok(&m, &["--help"]);
    assert!(
        h.contains("Command groups:") && h.contains("resume, stop, status, logs"),
        "{h}"
    );
}
