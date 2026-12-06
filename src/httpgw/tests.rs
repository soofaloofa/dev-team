use super::*;
use crate::backend::Backend;
use crate::config::Config;
use crate::engine::BackendFactory;
use crate::store::lessons::LessonStore;
use crate::store::memory::MemoryStore;
use crate::store::sessions::SessionStore;
use crate::tools::ToolHost;
use crate::types::{EventTx, Message, TurnRequest, TurnResult};
use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Scripted backend: "tool" writes a file through the gated tool host, "wait" blocks until the
/// turn is cancelled, anything else echoes.
struct Mock;

#[async_trait]
impl Backend for Mock {
    fn name(&self) -> &'static str {
        "mock"
    }
    async fn run_turn(
        &self,
        req: TurnRequest,
        tools: Arc<dyn ToolHost>,
        ev: EventTx,
    ) -> anyhow::Result<TurnResult> {
        let last = req.messages.last().map(|m| m.text()).unwrap_or_default();
        let _ = ev.send(Event::Text("working ".into()));
        let text = if last.starts_with("tool") {
            let o = tools
                .execute("write_file", json!({"path": "out.txt", "content": "hi"}))
                .await;
            format!("tool said: {} err={}", o.content, o.is_error)
        } else if last.starts_with("wait") {
            while !req.ctl.cancel.is_cancelled() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            "cancelled".to_string()
        } else {
            format!("echo: {last}")
        };
        Ok(TurnResult {
            text: text.clone(),
            new_messages: vec![Message::assistant_text(text)],
            ..Default::default()
        })
    }
}

struct Env {
    addr: std::net::SocketAddr,
    gw: Arc<Gateway>,
    dir: tempfile::TempDir,
    _stop: watch::Sender<bool>,
}

async fn env() -> Env {
    let d = tempfile::tempdir().unwrap();
    let work = d.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let broker = ApprovalBroker::new(std::time::Duration::from_secs(30));
    let cfg = Config {
        approval_mode: "ask".into(),
        ..Config::default()
    };
    let factory: BackendFactory = Arc::new(|_, _| Ok(Arc::new(Mock) as Arc<dyn Backend>));
    let engine = Engine::with_parts(
        cfg,
        SessionStore::new(d.path().join("s")),
        MemoryStore::new(d.path().join("m")),
        LessonStore::new(d.path().join("l.jsonl")),
        factory,
        Arc::new(approvals::HttpApprover(broker.clone())),
    )
    .with_dirs(vec![], vec![]);
    let auth = Auth::load(&d.path().join("auth"), Some("test-master-token".into())).unwrap();
    let gw = Gateway::new(
        engine,
        auth,
        broker,
        &work,
        CronStore::new(d.path().join("cron.json")),
        Some(Sel::at(d.path().join("sel"))),
        true,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    tokio::spawn(serve(gw.clone(), listener, rx));
    Env {
        addr,
        gw,
        dir: d,
        _stop: tx,
    }
}

struct Resp {
    status: u16,
    headers: String,
    body: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("bad json {e}: {}", self.body))
    }
    fn header(&self, name: &str) -> Option<String> {
        self.headers.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
    }
}

async fn raw(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Resp {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    let b = body.unwrap_or("");
    req.push_str(&format!("Content-Length: {}\r\n\r\n{b}", b.len()));
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = vec![];
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    Resp {
        status,
        headers: head.to_string(),
        body: body.to_string(),
    }
}

const AUTH: (&str, &str) = ("Authorization", "Bearer test-master-token");

async fn call(e: &Env, method: &str, path: &str, body: Option<Value>) -> Resp {
    let b = body.map(|b| b.to_string());
    raw(e.addr, method, path, &[AUTH], b.as_deref()).await
}

fn sse_events(body: &str) -> Vec<(String, Value)> {
    body.split("\n\n")
        .filter_map(|f| {
            let mut name = None;
            let mut data = None;
            for l in f.lines() {
                if let Some(n) = l.strip_prefix("event: ") {
                    name = Some(n.to_string());
                }
                if let Some(d) = l.strip_prefix("data: ") {
                    data = serde_json::from_str(d).ok();
                }
            }
            Some((name?, data?))
        })
        .collect()
}

#[tokio::test]
async fn registered_routes_match_label_table() {
    let reg: std::collections::BTreeSet<_> = REGISTERED
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    let tab: std::collections::BTreeSet<_> = route_access::ROUTES
        .iter()
        .map(|(m, p, _)| (m.to_string(), p.to_string()))
        .collect();
    assert_eq!(
        reg, tab,
        "every registered route needs a label and vice versa"
    );
    for (m, p) in PUBLIC {
        assert!(REGISTERED.contains(&(*m, *p)));
    }
    let e = env().await;
    let r = call(&e, "GET", "/api/routes", None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json().as_array().unwrap().len(), REGISTERED.len());
}

#[tokio::test]
async fn public_routes_auth_host_and_errors() {
    let e = env().await;
    let r = raw(e.addr, "GET", "/api/health", &[], None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["ok"], true);
    let r = raw(e.addr, "GET", "/", &[], None).await;
    assert_eq!(r.status, 200);
    assert!(r.body.contains("<title>dev-team</title>"));
    assert!(r.header("content-security-policy").is_some());
    let r = raw(e.addr, "GET", "/api/sessions", &[], None).await;
    assert_eq!(r.status, 401);
    let r = raw(
        e.addr,
        "GET",
        "/api/sessions",
        &[("Authorization", "Bearer wrong")],
        None,
    )
    .await;
    assert_eq!(r.status, 401);
    // Master token in the query string is not accepted.
    let r = raw(
        e.addr,
        "GET",
        "/api/sessions?token=test-master-token",
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, 401);
    let r = raw(
        e.addr,
        "GET",
        "/api/health",
        &[("Host", "evil.example")],
        None,
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(call(&e, "GET", "/nope", None).await.status, 404);
    assert_eq!(call(&e, "PUT", "/api/sessions", None).await.status, 405);
    let r = raw(e.addr, "HEAD", "/api/health", &[], None).await;
    assert_eq!(r.status, 200);
    assert!(r.body.is_empty());
    // Cross-origin POST refused even with a valid bearer.
    let r = raw(
        e.addr,
        "POST",
        "/api/sessions",
        &[AUTH, ("Origin", "http://evil.example")],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 403);
}

#[tokio::test]
async fn session_crud_and_blocking_turn() {
    let e = env().await;
    let r = call(&e, "POST", "/api/sessions", Some(json!({}))).await;
    assert_eq!(r.status, 201);
    let id = r.json()["id"].as_str().unwrap().to_string();
    let r = call(&e, "POST", "/api/sessions", Some(json!({"cwd": "/"}))).await;
    assert_eq!(r.status, 400, "cwd outside the root is refused");
    let r = call(
        &e,
        "POST",
        "/api/sessions",
        Some(json!({"agent": "no-such-agent"})),
    )
    .await;
    assert_eq!(r.status, 400);
    let r = call(&e, "GET", "/api/sessions", None).await;
    assert_eq!(r.json().as_array().unwrap().len(), 1);

    let r = call(
        &e,
        "POST",
        &format!("/api/sessions/{id}/turns"),
        Some(json!({"text": "hello"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["text"], "echo: hello");
    let r = call(&e, "GET", &format!("/api/sessions/{id}"), None).await;
    let j = r.json();
    assert_eq!(j["total"], 2);
    assert_eq!(j["messages"][0]["role"], "user");
    assert_eq!(j["running"], false);

    assert_eq!(
        call(
            &e,
            "POST",
            &format!("/api/sessions/{id}/turns"),
            Some(json!({}))
        )
        .await
        .status,
        400
    );
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/sessions/nope/turns",
            Some(json!({"text": "x"}))
        )
        .await
        .status,
        404
    );
    assert_eq!(call(&e, "GET", "/api/sessions/a.b", None).await.status, 400);
    let r = call(&e, "DELETE", &format!("/api/sessions/{id}"), None).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        call(&e, "GET", &format!("/api/sessions/{id}"), None)
            .await
            .status,
        404
    );
    assert_eq!(
        call(&e, "GET", "/api/sessions", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        0
    );
    // Mutations were audited with the route label.
    let evs = e.gw.sel.as_ref().unwrap().recent(50).unwrap();
    assert!(evs
        .iter()
        .any(|v| v.operation == "sessions.turn" && v.outcome == "allowed"));
    assert!(evs.iter().any(|v| v.operation == "sessions.create"));
}

#[tokio::test]
async fn streaming_turn_with_approval_round_trip() {
    let e = env().await;
    let id = call(&e, "POST", "/api/sessions", Some(json!({})))
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let addr = e.addr;
    let sid = id.clone();
    let stream = tokio::spawn(async move {
        raw(
            addr,
            "POST",
            &format!("/api/sessions/{sid}/turns"),
            &[AUTH, ("Accept", "text/event-stream")],
            Some(r#"{"text":"tool please"}"#),
        )
        .await
    });
    // The write needs approval: it shows up in the approvals list.
    let mut approval = None;
    for _ in 0..100 {
        let l = call(&e, "GET", "/api/approvals", None).await.json();
        if let Some(a) = l.as_array().and_then(|a| a.first()) {
            approval = Some(a.clone());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let a = approval.expect("approval requested");
    assert_eq!(a["tool"], "write_file");
    let r = call(
        &e,
        "POST",
        &format!("/api/approvals/{}", a["id"].as_str().unwrap()),
        Some(json!({"approve": true})),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        call(
            &e,
            "POST",
            &format!("/api/approvals/{}", a["id"].as_str().unwrap()),
            Some(json!({"approve": true}))
        )
        .await
        .status,
        404
    );
    let r = stream.await.unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("text/event-stream")
    );
    let evs = sse_events(&r.body);
    let names: Vec<&str> = evs.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first(), Some(&"session"));
    assert!(names.contains(&"text"));
    assert!(names.contains(&"approval"), "{names:?}");
    assert_eq!(names.last(), Some(&"done"));
    assert!(evs.last().unwrap().1["text"]
        .as_str()
        .unwrap()
        .contains("err=false"));
    assert_eq!(
        std::fs::read_to_string(e.dir.path().join("work/out.txt")).unwrap(),
        "hi"
    );
    // Turn finished: session is no longer running.
    assert_eq!(
        call(&e, "GET", &format!("/api/sessions/{id}"), None)
            .await
            .json()["running"],
        false
    );

    // Denial: the tool reports an error and the file is not rewritten.
    std::fs::remove_file(e.dir.path().join("work/out.txt")).unwrap();
    let addr = e.addr;
    let sid = id.clone();
    let stream = tokio::spawn(async move {
        raw(
            addr,
            "POST",
            &format!("/api/sessions/{sid}/turns"),
            &[AUTH],
            Some(r#"{"text":"tool again","stream":true}"#),
        )
        .await
    });
    let mut aid = None;
    for _ in 0..100 {
        let l = call(&e, "GET", "/api/approvals", None).await.json();
        if let Some(a) = l.as_array().and_then(|a| a.first()) {
            aid = Some(a["id"].as_str().unwrap().to_string());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    call(
        &e,
        "POST",
        &format!("/api/approvals/{}", aid.unwrap()),
        Some(json!({"approve": false})),
    )
    .await;
    let evs = sse_events(&stream.await.unwrap().body);
    assert!(evs.last().unwrap().1["text"]
        .as_str()
        .unwrap()
        .contains("err=true"));
    assert!(!e.dir.path().join("work/out.txt").exists());
}

#[tokio::test]
async fn cancel_running_turn_and_busy_conflict() {
    let e = env().await;
    let id = call(&e, "POST", "/api/sessions", Some(json!({})))
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        call(&e, "POST", &format!("/api/sessions/{id}/cancel"), None)
            .await
            .json()["cancelled"],
        false
    );
    let addr = e.addr;
    let sid = id.clone();
    let turn = tokio::spawn(async move {
        raw(
            addr,
            "POST",
            &format!("/api/sessions/{sid}/turns"),
            &[AUTH],
            Some(r#"{"text":"wait"}"#),
        )
        .await
    });
    for _ in 0..100 {
        if call(&e, "GET", &format!("/api/sessions/{id}"), None)
            .await
            .json()["running"]
            == true
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    let r = call(
        &e,
        "POST",
        &format!("/api/sessions/{id}/turns"),
        Some(json!({"text": "second"})),
    )
    .await;
    assert_eq!(r.status, 409);
    assert_eq!(
        call(&e, "DELETE", &format!("/api/sessions/{id}"), None)
            .await
            .status,
        409
    );
    assert_eq!(
        call(&e, "POST", &format!("/api/sessions/{id}/cancel"), None)
            .await
            .json()["cancelled"],
        true
    );
    let r = turn.await.unwrap();
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn link_cookie_exchange_csrf_and_logout() {
    let e = env().await;
    let r = call(&e, "POST", "/api/auth/link", Some(json!({"ttl_secs": 60}))).await;
    assert_eq!(r.status, 200);
    let link = r.json()["token"].as_str().unwrap().to_string();
    // A link token is not a bearer credential.
    let r = raw(
        e.addr,
        "GET",
        "/api/sessions",
        &[("Authorization", &format!("Bearer {link}"))],
        None,
    )
    .await;
    assert_eq!(r.status, 401);
    // Exchanging it on `/` sets a *different* session cookie and redirects without the token.
    let r = raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await;
    assert_eq!(r.status, 302);
    assert_eq!(r.header("location").as_deref(), Some("/"));
    let sc = r.header("set-cookie").unwrap();
    assert!(sc.contains("HttpOnly") && sc.contains("SameSite=Strict"));
    let cookie = sc.split(';').next().unwrap().to_string();
    assert!(!cookie.contains(&link));
    let ck = ("Cookie", cookie.as_str());
    let r = raw(e.addr, "GET", "/api/sessions", &[ck], None).await;
    assert_eq!(r.status, 200);
    // Cookie-authenticated mutations need a same-origin Origin header.
    let r = raw(e.addr, "POST", "/api/sessions", &[ck], Some("{}")).await;
    assert_eq!(r.status, 403);
    let origin = format!("http://{}", e.addr);
    let r = raw(
        e.addr,
        "POST",
        "/api/sessions",
        &[ck, ("Origin", &origin)],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 201);
    // A cookie session cannot mint all-session revocation; logout ends just this cookie.
    let r = raw(
        e.addr,
        "POST",
        "/api/auth/logout",
        &[ck, ("Origin", &origin)],
        Some(r#"{"all":true}"#),
    )
    .await;
    assert_eq!(r.status, 403);
    let r = raw(
        e.addr,
        "POST",
        "/api/auth/logout",
        &[ck, ("Origin", &origin)],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.header("set-cookie").unwrap().contains("Max-Age=0"));
    assert_eq!(
        raw(e.addr, "GET", "/api/sessions", &[ck], None)
            .await
            .status,
        401
    );
    // The master token ends everything, including fresh links.
    let link2 = call(&e, "POST", "/api/auth/link", Some(json!({})))
        .await
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        call(&e, "POST", "/api/auth/logout", Some(json!({"all": true})))
            .await
            .status,
        200
    );
    let r = raw(
        e.addr,
        "GET",
        &format!("/api/sessions?token={link2}"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn memory_cron_agents_and_event_stream() {
    let e = env().await;
    e.gw.engine
        .memory()
        .add("fact", "widgets are blue", vec!["w".into()], None)
        .unwrap();
    let r = call(&e, "GET", "/api/memory", None).await;
    assert_eq!(r.json()[0]["text"], "widgets are blue");
    let r = call(&e, "GET", "/api/cron", None).await.json();
    assert!(r["jobs"].as_array().unwrap().is_empty());
    assert!(call(&e, "GET", "/api/agents", None).await.json().is_array());

    // /api/events replays pending approvals then streams new ones.
    let broker = e.gw.broker.clone();
    let ap = approvals::HttpApprover(broker.clone());
    let pending = tokio::spawn(async move {
        crate::tools::Approver::approve(&ap, "edit_file", &json!({}), "r").await
    });
    for _ in 0..100 {
        if !broker.list().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let addr = e.addr;
    let ev = tokio::spawn(async move {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(
            format!(
                "GET /api/events HTTP/1.1\r\nHost: {addr}\r\n{}: {}\r\n\r\n",
                AUTH.0, AUTH.1
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut acc = vec![];
        let mut buf = [0u8; 2048];
        while !String::from_utf8_lossy(&acc).contains("approval_resolved") {
            let n = s.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&acc).into_owned()
    });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let id = broker.list()[0]["id"].as_str().unwrap().to_string();
    assert!(broker.resolve(&id, false, false));
    let body = tokio::time::timeout(std::time::Duration::from_secs(5), ev)
        .await
        .unwrap()
        .unwrap();
    assert!(body.contains("event: approval\n"), "{body}");
    assert!(body.contains("event: approval_resolved"));
    assert!(!pending.await.unwrap());
}

#[test]
fn loopback_detection() {
    assert!(is_loopback_addr("127.0.0.1:7878"));
    assert!(is_loopback_addr("[::1]:80"));
    assert!(is_loopback_addr("localhost:1"));
    assert!(!is_loopback_addr("0.0.0.0:7878"));
    assert!(!is_loopback_addr("192.168.1.2:80"));
}
