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
        } else if last.starts_with("maxcost") {
            return Ok(TurnResult {
                text: "(stopped at $1.00, over max_cost_usd $0.50)".into(),
                new_messages: vec![Message::assistant_text("capped")],
                stop_reason: Some("max_cost".into()),
                ..Default::default()
            });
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
    *gw.dash.ext.home.lock().unwrap() = Some(d.path().join("home"));
    std::fs::create_dir_all(d.path().join("home")).unwrap();
    gw.dash.set_paths(dash_api::DashPaths {
        knowledge_db: d.path().join("kb.db"),
        heartbeat: d.path().join("HEARTBEAT.md"),
        notify: d.path().join("notify.json"),
    });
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
    fn headers_all(&self, name: &str) -> Vec<String> {
        self.headers
            .lines()
            .filter_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
            })
            .collect()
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
    assert_eq!(r.status, 403);
    let r = raw(
        e.addr,
        "GET",
        "/api/sessions",
        &[("Authorization", "Bearer wrong")],
        None,
    )
    .await;
    assert_eq!(r.status, 403);
    // Master token in the query string is not accepted.
    let r = raw(
        e.addr,
        "GET",
        "/api/sessions?token=test-master-token",
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, 403);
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
async fn max_cost_stop_renders_as_text_in_the_sse_done_frame() {
    let e = env().await;
    let id = call(&e, "POST", "/api/sessions", Some(json!({})))
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = raw(
        e.addr,
        "POST",
        &format!("/api/sessions/{id}/turns"),
        &[AUTH, ("Accept", "text/event-stream")],
        Some(r#"{"text":"maxcost please"}"#),
    )
    .await;
    let evs = sse_events(&r.body);
    let (name, done) = evs.last().unwrap();
    assert_eq!(name, "done");
    assert!(done["text"].as_str().unwrap().contains("max_cost_usd"));
    assert_eq!(done["stop_reason"], "max_cost");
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
    assert_eq!(r.status, 403);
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
        403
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
    assert_eq!(r.status, 403);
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

// ------------------------------------------------------------------------------------------
// refresh cookies, probes, peer pinning

/// `name=value` pairs of every Set-Cookie header, by cookie name.
fn cookies_of(r: &Resp) -> std::collections::HashMap<String, (String, String)> {
    r.headers_all("set-cookie")
        .into_iter()
        .map(|c| {
            let first = c.split(';').next().unwrap().to_string();
            let (n, v) = first.split_once('=').unwrap();
            (n.to_string(), (v.to_string(), c.clone()))
        })
        .collect()
}

async fn fresh_link(e: &Env, body: Value) -> String {
    call(e, "POST", "/api/auth/link", Some(body)).await.json()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn link_exchange_issues_path_restricted_refresh_cookie() {
    let e = env().await;
    let link = fresh_link(&e, json!({})).await;
    let r = raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await;
    assert_eq!(r.status, 302);
    let c = cookies_of(&r);
    assert!(c["dt_session"].1.contains("Path=/;"));
    let rc = &c["dt_refresh"].1;
    assert!(
        rc.contains("HttpOnly") && rc.contains("Path=/api/auth") && rc.contains("SameSite=Strict"),
        "{rc}"
    );
    assert!(!c["dt_refresh"].0.is_empty() && c["dt_refresh"].0 != c["dt_session"].0);
    // A refresh token never authenticates an ordinary request.
    let ck = format!("dt_session={}", c["dt_refresh"].0);
    assert_eq!(
        raw(e.addr, "GET", "/api/sessions", &[("Cookie", &ck)], None)
            .await
            .status,
        403
    );
}

#[tokio::test]
async fn no_refresh_link_gets_an_access_cookie_only() {
    let e = env().await;
    let r = call(
        &e,
        "POST",
        "/api/auth/link",
        Some(json!({"no_refresh": true})),
    )
    .await;
    assert_eq!(r.json()["no_refresh"], true);
    let link = r.json()["token"].as_str().unwrap().to_string();
    let r = raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await;
    let c = cookies_of(&r);
    assert!(!c["dt_session"].0.is_empty());
    assert!(
        c["dt_refresh"].0.is_empty() && c["dt_refresh"].1.contains("Max-Age=0"),
        "refresh is only cleared"
    );
}

#[tokio::test]
async fn refresh_rotates_grace_replays_head_and_revokes_chain_on_reuse() {
    let e = env().await;
    let link = fresh_link(&e, json!({})).await;
    let c0 = cookies_of(&raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await);
    let (s0, r0) = (c0["dt_session"].0.clone(), c0["dt_refresh"].0.clone());
    let origin = format!("http://{}", e.addr);
    let refresh = |rt: String| {
        let origin = origin.clone();
        let addr = e.addr;
        async move {
            raw(
                addr,
                "POST",
                "/api/auth/refresh",
                &[("Cookie", &format!("dt_refresh={rt}")), ("Origin", &origin)],
                None,
            )
            .await
        }
    };
    // No Origin: refused before anything rotates.
    let r = raw(
        e.addr,
        "POST",
        "/api/auth/refresh",
        &[("Cookie", &format!("dt_refresh={r0}"))],
        None,
    )
    .await;
    assert_eq!(r.status, 403);
    // Rotation 1: r0 -> r1.
    let r = refresh(r0.clone()).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let c1 = cookies_of(&r);
    let (s1, r1) = (c1["dt_session"].0.clone(), c1["dt_refresh"].0.clone());
    assert!(s1 != s0 && r1 != r0);
    let ck = format!("dt_session={s1}");
    assert_eq!(
        raw(e.addr, "GET", "/api/sessions", &[("Cookie", &ck)], None)
            .await
            .status,
        200
    );
    // Duplicate fire of the consumed head from the same address: the SAME live pair comes back.
    let r = refresh(r0.clone()).await;
    assert_eq!(r.status, 200);
    let c1b = cookies_of(&r);
    assert_eq!(c1b["dt_refresh"].0, r1);
    assert_eq!(c1b["dt_session"].0, s1);
    // Rotation 2: r1 -> r2, which makes r0 an OLD consumed jti (not the head any more).
    let r = refresh(r1.clone()).await;
    assert_eq!(r.status, 200);
    let c2 = cookies_of(&r);
    let (s2, r2) = (c2["dt_session"].0.clone(), c2["dt_refresh"].0.clone());
    // Replaying r0 is reuse: 401, chain revoked, everything minted on it dies.
    let r = refresh(r0).await;
    assert_eq!(r.status, 401);
    assert_eq!(r.json()["error"]["code"], "refresh_reused");
    assert_eq!(
        refresh(r2).await.status,
        401,
        "live refresh token is dead too"
    );
    for s in [s1, s2] {
        let ck = format!("dt_session={s}");
        assert_eq!(
            raw(e.addr, "GET", "/api/sessions", &[("Cookie", &ck)], None)
                .await
                .status,
            403
        );
    }
}

#[tokio::test]
async fn me_reports_session_and_refreshability() {
    let e = env().await;
    let link = fresh_link(&e, json!({})).await;
    let c = cookies_of(&raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await);
    let both = format!(
        "dt_session={}; dt_refresh={}",
        c["dt_session"].0, c["dt_refresh"].0
    );
    let r = raw(e.addr, "GET", "/api/auth/me", &[("Cookie", &both)], None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["authenticated"], true);
    assert_eq!(r.json()["kind"], "session");
    assert_eq!(r.json()["refreshable"], true);
    // Cold start: only the refresh cookie (the access cookie expired).
    let only = format!("dt_refresh={}", c["dt_refresh"].0);
    let r = raw(e.addr, "GET", "/api/auth/me", &[("Cookie", &only)], None).await;
    assert_eq!(r.json()["authenticated"], false);
    assert_eq!(r.json()["refreshable"], true);
    let r = raw(e.addr, "GET", "/api/auth/me", &[], None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["refreshable"], false);
}

#[tokio::test]
async fn logout_ends_the_refresh_chain_too() {
    let e = env().await;
    let link = fresh_link(&e, json!({})).await;
    let c = cookies_of(&raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await);
    let origin = format!("http://{}", e.addr);
    let both = format!(
        "dt_session={}; dt_refresh={}",
        c["dt_session"].0, c["dt_refresh"].0
    );
    let r = raw(
        e.addr,
        "POST",
        "/api/auth/logout",
        &[("Cookie", &both), ("Origin", &origin)],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers_all("set-cookie").len(), 2, "both cookies cleared");
    let rc = format!("dt_refresh={}", c["dt_refresh"].0);
    let r = raw(
        e.addr,
        "POST",
        "/api/auth/refresh",
        &[("Cookie", &rc), ("Origin", &origin)],
        None,
    )
    .await;
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn refresh_is_rate_limited_per_address() {
    let e = env().await;
    let origin = format!("http://{}", e.addr);
    for _ in 0..auth::REFRESH_RATE_LIMIT {
        let r = raw(
            e.addr,
            "POST",
            "/api/auth/refresh",
            &[("Origin", &origin)],
            None,
        )
        .await;
        assert_eq!(r.status, 401);
    }
    let r = raw(
        e.addr,
        "POST",
        "/api/auth/refresh",
        &[("Origin", &origin)],
        None,
    )
    .await;
    assert_eq!(r.status, 429);
    assert!(r.header("retry-after").is_some());
}

#[tokio::test]
async fn mobile_link_needs_a_cookie_session_and_yields_a_working_link() {
    let e = env().await;
    let origin = format!("http://{}", e.addr);
    // Master bearer and anonymous callers are refused.
    assert_eq!(
        call(&e, "POST", "/api/auth/mobile-link", None).await.status,
        403
    );
    assert_eq!(
        raw(e.addr, "POST", "/api/auth/mobile-link", &[], None)
            .await
            .status,
        403
    );
    let link = fresh_link(&e, json!({})).await;
    let c = cookies_of(&raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await);
    let ck = format!("dt_session={}", c["dt_session"].0);
    let r = raw(
        e.addr,
        "POST",
        "/api/auth/mobile-link",
        &[("Cookie", &ck), ("Origin", &origin)],
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.header("cache-control").as_deref(), Some("no-store"));
    let url = r.json()["url"].as_str().unwrap().to_string();
    assert!(url.starts_with(&format!("http://{}/?token=dt1.link.", e.addr)));
    // The mobile device exchanges it for its own cookies and its own refresh chain.
    let path = url.split(&e.addr.to_string()).nth(1).unwrap().to_string();
    let r = raw(e.addr, "GET", &path, &[], None).await;
    assert_eq!(r.status, 302);
    let c2 = cookies_of(&r);
    assert!(c2["dt_session"].0 != c["dt_session"].0 && !c2["dt_refresh"].0.is_empty());
}

#[tokio::test]
async fn probes_and_readiness() {
    let e = env().await;
    let r = raw(e.addr, "GET", "/api/live", &[], None).await;
    assert_eq!((r.status, r.json()["ok"].clone()), (200, json!(true)));
    let r = raw(e.addr, "GET", "/api/ready", &[], None).await;
    assert_eq!((r.status, r.json()["ready"].clone()), (200, json!(true)));
    e.gw.shutting_down
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let r = raw(e.addr, "GET", "/api/ready", &[], None).await;
    assert_eq!(r.status, 503);
    assert_eq!(r.json()["shutting_down"], true);
    // Liveness stays up while shutting down.
    assert_eq!(raw(e.addr, "GET", "/api/live", &[], None).await.status, 200);
}

#[tokio::test]
async fn session_cookie_is_pinned_to_the_exchanging_address() {
    let e = env().await;
    e.gw.trust_proxy
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let link = fresh_link(&e, json!({})).await;
    let r = raw(
        e.addr,
        "GET",
        &format!("/?token={link}"),
        &[("X-Forwarded-For", "10.1.1.1")],
        None,
    )
    .await;
    let c = cookies_of(&r);
    let ck = format!("dt_session={}", c["dt_session"].0);
    let same = raw(
        e.addr,
        "GET",
        "/api/sessions",
        &[("Cookie", &ck), ("X-Forwarded-For", "10.1.1.1")],
        None,
    )
    .await;
    assert_eq!(same.status, 200);
    let other = raw(
        e.addr,
        "GET",
        "/api/sessions",
        &[("Cookie", &ck), ("X-Forwarded-For", "10.9.9.9")],
        None,
    )
    .await;
    assert_eq!(other.status, 403);
    assert_eq!(other.json()["error"]["code"], "peer_mismatch");
    // Without trust_proxy the header is ignored: the TCP peer (127.0.0.1) is what counts.
    e.gw.trust_proxy
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let r = raw(
        e.addr,
        "GET",
        "/api/sessions",
        &[("Cookie", &ck), ("X-Forwarded-For", "10.1.1.1")],
        None,
    )
    .await;
    assert_eq!(
        r.status, 403,
        "pinned to 10.1.1.1, but the real peer is loopback"
    );
    // The master bearer is never pinned.
    assert_eq!(call(&e, "GET", "/api/sessions", None).await.status, 200);
}

#[tokio::test]
async fn revocation_file_changes_by_another_process_take_effect() {
    let e = env().await;
    let link = fresh_link(&e, json!({})).await;
    let c = cookies_of(&raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await);
    let ck = format!("dt_session={}", c["dt_session"].0);
    assert_eq!(
        raw(e.addr, "GET", "/api/sessions", &[("Cookie", &ck)], None)
            .await
            .status,
        200
    );
    // `dev-team logout --link` from a second process: a separate Auth over the same files.
    let other = Auth::load(&e.dir.path().join("auth"), Some("test-master-token".into())).unwrap();
    let fam = other.family_of(&link).unwrap();
    other.revoke_family(&fam);
    assert_eq!(
        raw(e.addr, "GET", "/api/sessions", &[("Cookie", &ck)], None)
            .await
            .status,
        403
    );
}

// ------------------------------------------------------------------------------------------
// dashboard API

#[tokio::test]
async fn new_routes_require_credentials() {
    let e = env().await;
    for (m, p) in [
        ("GET", "/api/crons"),
        ("POST", "/api/crons"),
        ("GET", "/api/lessons"),
        ("GET", "/api/knowledge/search?q=x"),
        ("GET", "/api/heartbeat/tasks"),
        ("GET", "/api/file-grep?pattern=x"),
        ("GET", "/api/sessions/search?q=x"),
        ("POST", "/api/runs"),
        ("GET", "/api/notify"),
        ("GET", "/api/usage"),
        ("GET", "/api/status"),
        ("GET", "/api/summary"),
        ("GET", "/api/config"),
    ] {
        assert_eq!(raw(e.addr, m, p, &[], None).await.status, 403, "{m} {p}");
    }
}

#[tokio::test]
async fn cron_crud_run_history_and_validation() {
    let e = env().await;
    let r = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "whenever", "prompt": "x"})),
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["code"], "invalid_cron");
    let r = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "every 30m"})),
    )
    .await;
    assert_eq!(r.status, 400, "needs a prompt");
    let r = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "every 30m", "prompt": "hello", "timeout_secs": "soon"})),
    )
    .await;
    assert_eq!(r.json()["code"], "invalid_timeout_secs");
    let r = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "every 30m", "prompt": "hello"})),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let id = r.json()["id"].as_str().unwrap().to_string();
    assert!(r.json()["next_run"].is_string());
    // Never-firing cron expressions save with a warning.
    let r = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "0 0 31 2 *", "prompt": "never"})),
    )
    .await;
    assert_eq!(r.status, 201);
    assert_eq!(r.json()["never_runs"], true);
    assert!(r.json()["warnings"][0]
        .as_str()
        .unwrap()
        .contains("never run"));
    let list = call(&e, "GET", "/api/crons", None).await.json();
    assert_eq!(list["jobs"].as_array().unwrap().len(), 2);

    // PATCH: schedule validated, `enabled` ignored with a warning, empty body refused.
    let r = call(
        &e,
        "PATCH",
        &format!("/api/crons/{id}"),
        Some(json!({"schedule": "bogus"})),
    )
    .await;
    assert_eq!(r.json()["code"], "invalid_cron");
    let r = call(&e, "PATCH", &format!("/api/crons/{id}"), Some(json!({}))).await;
    assert_eq!(r.status, 400);
    let r = call(
        &e,
        "PATCH",
        &format!("/api/crons/{id}"),
        Some(json!({"schedule": "every 2h", "enabled": false})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["job"]["schedule"], "every 2h");
    assert_eq!(r.json()["job"]["enabled"], true);
    assert!(r.json()["warnings"][0]
        .as_str()
        .unwrap()
        .contains("enabled"));
    assert_eq!(
        call(&e, "PATCH", "/api/crons/nope", Some(json!({"prompt": "x"})))
            .await
            .status,
        404
    );

    // enable / disable
    let r = call(
        &e,
        "POST",
        &format!("/api/crons/{id}/enable"),
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(r.json()["enabled"], false);
    assert_eq!(
        call(&e, "GET", &format!("/api/crons/{id}"), None)
            .await
            .json()["enabled"],
        false
    );

    // run (waiting) goes through the engine and lands in history
    let r = call(&e, "POST", &format!("/api/crons/{id}/run?wait=1"), None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["ok"], true);
    assert!(
        r.json()["output"].as_str().unwrap().contains("echo: hello"),
        "{}",
        r.body
    );
    let h = call(&e, "GET", &format!("/api/crons/{id}/history"), None)
        .await
        .json();
    assert_eq!(h["history"].as_array().unwrap().len(), 1);
    assert_eq!(
        call(
            &e,
            "GET",
            "/api/crons/{id}/history?limit=x"
                .replace("{id}", &id)
                .as_str(),
            None
        )
        .await
        .json()["code"],
        "invalid_pagination"
    );
    assert_eq!(
        call(&e, "POST", "/api/crons/nope/run", None).await.status,
        404
    );

    // async run answers 202 immediately
    let r = call(&e, "POST", &format!("/api/crons/{id}/run"), None).await;
    assert_eq!(r.status, 202);

    assert_eq!(
        call(&e, "DELETE", &format!("/api/crons/{id}"), None)
            .await
            .status,
        200
    );
    assert_eq!(
        call(&e, "DELETE", &format!("/api/crons/{id}"), None)
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn shell_command_jobs_need_the_master_token() {
    let e = env().await;
    let link = fresh_link(&e, json!({})).await;
    let c = cookies_of(&raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await);
    let ck = format!("dt_session={}", c["dt_session"].0);
    let origin = format!("http://{}", e.addr);
    let body = json!({"schedule": "every 1h", "command": "echo hi"}).to_string();
    let r = raw(
        e.addr,
        "POST",
        "/api/crons",
        &[("Cookie", &ck), ("Origin", &origin)],
        Some(&body),
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json()["code"], "owner_only");
    let r = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "every 1h", "command": "echo hi"})),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    // cwd must stay inside the gateway's root
    let r = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "every 1h", "prompt": "x", "cwd": "/"})),
    )
    .await;
    assert_eq!(r.status, 400);
}

#[tokio::test]
async fn lessons_list_paginates_and_validates() {
    let e = env().await;
    for i in 1..=5 {
        let r = call(
            &e,
            "POST",
            "/api/lessons",
            Some(json!({"text": format!("lesson number {i} about widgets")})),
        )
        .await;
        assert_eq!(r.status, 201, "{}", r.body);
    }
    assert_eq!(
        call(&e, "POST", "/api/lessons", Some(json!({"text": "  "})))
            .await
            .status,
        400
    );
    let all = call(&e, "GET", "/api/lessons", None).await.json();
    assert_eq!(all["total"], 5);
    assert_eq!(all["limit"], 50);
    assert_eq!(
        all["lessons"][0]["text"], "lesson number 5 about widgets",
        "newest first"
    );
    let page = call(&e, "GET", "/api/lessons?limit=2&offset=1", None)
        .await
        .json();
    assert_eq!(page["returned"], 2);
    assert_eq!(page["lessons"][0]["text"], "lesson number 4 about widgets");
    assert_eq!(page["omitted"], 2);
    // clamped, not refused
    let big = call(&e, "GET", "/api/lessons?limit=99999&offset=-4", None)
        .await
        .json();
    assert_eq!(big["limit"], 500);
    assert_eq!(big["offset"], 0);
    for q in ["limit=abc", "offset=1.5", "limit=1e3"] {
        let r = call(&e, "GET", &format!("/api/lessons?{q}"), None).await;
        assert_eq!(r.status, 400, "{q}");
        assert_eq!(r.json()["code"], "invalid_pagination");
    }
    let id = all["lessons"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        call(&e, "DELETE", &format!("/api/lessons/{id}"), None)
            .await
            .status,
        200
    );
    assert_eq!(
        call(&e, "DELETE", &format!("/api/lessons/{id}"), None)
            .await
            .status,
        404
    );
    assert_eq!(
        call(&e, "GET", "/api/lessons", None).await.json()["total"],
        4
    );
}

#[tokio::test]
async fn knowledge_sources_items_and_search() {
    let e = env().await;
    let lib = crate::knowledge::Library::open_at(&e.dir.path().join("kb.db")).unwrap();
    lib.add_text(
        "Zoo notes",
        "The zebra enclosure opens at nine. Giraffes eat acacia leaves.",
    )
    .await
    .unwrap();
    drop(lib);
    let r = call(&e, "GET", "/api/knowledge/sources", None).await.json();
    assert_eq!(r["sources"].as_array().unwrap().len(), 1);
    assert_eq!(r["sources"][0]["title"], "Zoo notes");
    let sid = r["sources"][0]["id"].as_i64().unwrap();
    let r = call(
        &e,
        "GET",
        &format!("/api/knowledge/items?source={sid}"),
        None,
    )
    .await
    .json();
    assert_eq!(r["items"][0], "Zoo notes");
    assert_eq!(
        call(&e, "GET", "/api/knowledge/items?source=999", None)
            .await
            .status,
        404
    );
    assert_eq!(
        call(&e, "GET", "/api/knowledge/items", None).await.status,
        400
    );
    let r = call(&e, "GET", "/api/knowledge/search?q=zebra", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let hits = r.json()["hits"].as_array().unwrap().clone();
    assert!(!hits.is_empty());
    assert!(hits[0]["text"].as_str().unwrap().contains("zebra"));
    assert_eq!(
        call(&e, "GET", "/api/knowledge/search", None).await.status,
        400
    );
}

#[tokio::test]
async fn heartbeat_tasks_list_and_add() {
    let e = env().await;
    assert_eq!(
        call(&e, "GET", "/api/heartbeat/tasks", None).await.json()["tasks"],
        json!([])
    );
    let r = call(
        &e,
        "POST",
        "/api/heartbeat/tasks",
        Some(json!({"text": "check the pipeline", "deliver": "silent"})),
    )
    .await;
    assert_eq!(r.status, 201);
    call(
        &e,
        "POST",
        "/api/heartbeat/tasks",
        Some(json!({"text": "summarize PRs"})),
    )
    .await;
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/heartbeat/tasks",
            Some(json!({"text": " "}))
        )
        .await
        .status,
        400
    );
    let t = call(&e, "GET", "/api/heartbeat/tasks", None).await.json();
    let tasks = t["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0]["text"], "check the pipeline");
    assert_eq!(tasks[0]["deliver"], "silent");
    assert!(tasks[1]["deliver"].is_null());
}

#[tokio::test]
async fn file_routes_are_contained_to_the_working_directory() {
    let e = env().await;
    let work = e.gw.cwd.clone();
    std::fs::create_dir_all(work.join("src/deep")).unwrap();
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n// TODO: ship\n").unwrap();
    std::fs::write(
        work.join("src/deep/lib.rs"),
        "pub fn f() {} // TODO later\n",
    )
    .unwrap();
    std::fs::write(work.join("README.md"), "readme\n").unwrap();
    std::fs::write(work.join(".env"), "TODO=secret\n").unwrap();
    let r = call(&e, "GET", "/api/file-search?q=main", None)
        .await
        .json();
    assert_eq!(r["results"][0]["path"], "src/main.rs");
    let r = call(&e, "GET", "/api/path-complete?prefix=sr", None)
        .await
        .json();
    assert_eq!(r["results"][0]["path"], "src");
    assert_eq!(r["results"][0]["kind"], "dir");
    let r = call(&e, "GET", "/api/path-complete?prefix=src/ma", None)
        .await
        .json();
    assert_eq!(r["results"][0]["path"], "src/main.rs");
    assert_eq!(
        call(&e, "GET", "/api/path-complete?prefix=../", None)
            .await
            .status,
        403
    );
    assert_eq!(
        call(&e, "GET", "/api/path-complete?prefix=/etc/", None)
            .await
            .status,
        403
    );
    let r = call(&e, "GET", "/api/file-grep?pattern=TODO", None)
        .await
        .json();
    let paths: Vec<String> = r["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        paths,
        vec!["src/deep/lib.rs", "src/main.rs"],
        "the .env file is never searched"
    );
    let r = call(
        &e,
        "GET",
        "/api/file-grep?pattern=todo&ignore_case=1&path=src/deep",
        None,
    )
    .await
    .json();
    assert_eq!(r["matches"].as_array().unwrap().len(), 1);
    assert_eq!(
        call(&e, "GET", "/api/file-grep?pattern=x&path=..", None)
            .await
            .status,
        403
    );
    assert_eq!(
        call(&e, "GET", "/api/file-grep?pattern=(", None)
            .await
            .json()["code"],
        "invalid_pattern"
    );
    assert_eq!(call(&e, "GET", "/api/file-grep", None).await.status, 400);
    // A session's cwd scopes the search.
    let s = call(
        &e,
        "POST",
        "/api/sessions",
        Some(json!({"cwd": work.join("src/deep").to_string_lossy()})),
    )
    .await
    .json();
    let sid = s["id"].as_str().unwrap();
    let r = call(
        &e,
        "GET",
        &format!("/api/file-grep?pattern=TODO&session={sid}"),
        None,
    )
    .await
    .json();
    assert_eq!(r["matches"].as_array().unwrap().len(), 1);
    assert_eq!(
        call(&e, "GET", "/api/file-grep?pattern=x&session=nope", None)
            .await
            .status,
        404
    );
}

async fn new_session(e: &Env) -> String {
    call(e, "POST", "/api/sessions", Some(json!({})))
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn session_search_and_transcript_pages() {
    let e = env().await;
    let sid = new_session(&e).await;
    for t in ["first zebra question", "second", "third"] {
        let r = call(
            &e,
            "POST",
            &format!("/api/sessions/{sid}/turns"),
            Some(json!({"text": t})),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let r = call(&e, "GET", "/api/sessions/search?q=zebra", None)
        .await
        .json();
    assert_eq!(r["results"][0]["id"], sid.as_str());
    assert!(r["results"][0]["snippet"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("zebra"));
    assert_eq!(
        call(&e, "GET", "/api/sessions/search", None).await.status,
        400
    );
    // 6 messages (3 user + 3 assistant): pages walk backwards from the end.
    let p1 = call(
        &e,
        "GET",
        &format!("/api/sessions/{sid}/messages?limit=4"),
        None,
    )
    .await
    .json();
    assert_eq!(p1["total"], 6);
    assert_eq!(
        (p1["start"].clone(), p1["end"].clone()),
        (json!(2), json!(6))
    );
    assert_eq!(p1["has_more"], true);
    assert_eq!(p1["messages"][0]["index"], 2);
    let p2 = call(
        &e,
        "GET",
        &format!("/api/sessions/{sid}/messages?limit=4&before=2"),
        None,
    )
    .await
    .json();
    assert_eq!(p2["messages"].as_array().unwrap().len(), 2);
    assert_eq!(p2["has_more"], false);
    assert_eq!(
        call(
            &e,
            "GET",
            &format!("/api/sessions/{sid}/messages?limit=zz"),
            None
        )
        .await
        .json()["code"],
        "invalid_pagination"
    );
    assert_eq!(
        call(&e, "GET", "/api/sessions/nope/messages", None)
            .await
            .status,
        404
    );
    // The literal route wins over `/api/sessions/{id}`.
    assert_eq!(
        call(&e, "GET", "/api/sessions/search?q=second", None)
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn steer_and_queue_reach_a_running_turn_only() {
    let e = env().await;
    let sid = new_session(&e).await;
    for p in ["steer", "queue"] {
        let r = call(
            &e,
            "POST",
            &format!("/api/sessions/{sid}/{p}"),
            Some(json!({"text": "hey"})),
        )
        .await;
        assert_eq!(r.status, 409, "{p} while idle");
        assert_eq!(r.json()["code"], "idle");
    }
    assert_eq!(
        call(
            &e,
            "POST",
            &format!("/api/sessions/{sid}/steer"),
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
            "/api/sessions/nope/steer",
            Some(json!({"text": "x"}))
        )
        .await
        .status,
        404
    );
    // Start a turn that blocks until cancelled.
    let (addr, sid2) = (e.addr, sid.clone());
    let turn = tokio::spawn(async move {
        raw(
            addr,
            "POST",
            &format!("/api/sessions/{sid2}/turns"),
            &[AUTH],
            Some(r#"{"text":"wait"}"#),
        )
        .await
    });
    for _ in 0..200 {
        if crate::lifecycle::global().is_live(&sid) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let r = call(
        &e,
        "POST",
        &format!("/api/sessions/{sid}/steer"),
        Some(json!({"text": "change course"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["outcome"], "steered");
    let r = call(
        &e,
        "POST",
        &format!("/api/sessions/{sid}/queue"),
        Some(json!({"text": "afterwards"})),
    )
    .await;
    assert_eq!(r.json()["outcome"], "queued");
    assert_eq!(r.json()["position"], 0);
    call(&e, "POST", &format!("/api/sessions/{sid}/cancel"), None).await;
    turn.await.unwrap();
}

#[tokio::test]
async fn side_questions_leave_the_transcript_alone() {
    let e = env().await;
    let sid = new_session(&e).await;
    call(
        &e,
        "POST",
        &format!("/api/sessions/{sid}/turns"),
        Some(json!({"text": "hello"})),
    )
    .await;
    let before = call(&e, "GET", &format!("/api/sessions/{sid}"), None)
        .await
        .json()["total"]
        .clone();
    assert_eq!(
        call(&e, "GET", &format!("/api/sessions/{sid}/side"), None)
            .await
            .json()["open"],
        false
    );
    let r = call(
        &e,
        "POST",
        &format!("/api/sessions/{sid}/side"),
        Some(json!({"question": "what did I just say?"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.json()["answer"].as_str().is_some());
    let st = call(&e, "GET", &format!("/api/sessions/{sid}/side"), None)
        .await
        .json();
    assert_eq!(
        (st["open"].clone(), st["asks"].clone(), st["busy"].clone()),
        (json!(true), json!(1), json!(false))
    );
    assert_eq!(
        call(&e, "GET", &format!("/api/sessions/{sid}"), None)
            .await
            .json()["total"],
        before
    );
    // SSE variant streams a frame then done.
    let r = raw(
        e.addr,
        "POST",
        &format!("/api/sessions/{sid}/side"),
        &[AUTH, ("Accept", "text/event-stream")],
        Some(r#"{"question":"again"}"#),
    )
    .await;
    let names: Vec<String> = sse_events(&r.body).into_iter().map(|(n, _)| n).collect();
    assert!(
        names.contains(&"side_result".to_string())
            && names.last().map(|s| s.as_str()) == Some("done"),
        "{names:?}"
    );
    assert_eq!(
        call(
            &e,
            "POST",
            &format!("/api/sessions/{sid}/side"),
            Some(json!({"question": ""}))
        )
        .await
        .json()["code"],
        "invalid_question"
    );
    assert_eq!(
        call(&e, "POST", &format!("/api/sessions/{sid}/side/stop"), None)
            .await
            .json()["stopped"],
        false
    );
    assert_eq!(
        call(&e, "POST", &format!("/api/sessions/{sid}/side/close"), None)
            .await
            .json()["closed"],
        true
    );
    assert_eq!(
        call(&e, "POST", &format!("/api/sessions/{sid}/side/close"), None)
            .await
            .json()["closed"],
        false
    );
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/sessions/nope/side",
            Some(json!({"question": "x"}))
        )
        .await
        .status,
        404
    );
}

#[tokio::test]
async fn runs_spawn_list_status_and_completion_event() {
    let e = env().await;
    let mut events = e.gw.broker.subscribe();
    assert_eq!(
        call(&e, "POST", "/api/runs", Some(json!({}))).await.status,
        400
    );
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/runs",
            Some(json!({"task": "x", "agent": "no-such-agent"}))
        )
        .await
        .json()["code"],
        "unknown_agent"
    );
    let r = call(
        &e,
        "POST",
        "/api/runs",
        Some(json!({"task": "summarize the repo"})),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    let id = r.json()["id"].as_str().unwrap().to_string();
    let done = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let ev = events.recv().await.unwrap();
            if ev["type"] == "run_done" && ev["id"] == id.as_str() {
                return ev;
            }
        }
    })
    .await
    .expect("run_done event");
    assert_eq!(done["state"], "done");
    assert!(done["result"]
        .as_str()
        .unwrap()
        .contains("echo: summarize the repo"));
    let r = call(&e, "GET", &format!("/api/runs/{id}"), None)
        .await
        .json();
    assert_eq!(r["state"], "done");
    assert!(call(&e, "GET", "/api/runs", None)
        .await
        .json()
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["id"] == id.as_str()));
    assert_eq!(
        call(&e, "GET", "/api/runs/run-nope", None).await.status,
        404
    );
    // A finished run cannot be steered.
    let r = call(
        &e,
        "POST",
        &format!("/api/runs/{id}/steer"),
        Some(json!({"text": "more"})),
    )
    .await;
    assert_eq!(r.status, 409);
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/runs/run-nope/steer",
            Some(json!({"text": "x"}))
        )
        .await
        .status,
        404
    );
}

#[tokio::test]
async fn notify_usage_status_and_config() {
    let e = env().await;
    let n = crate::notify::Notifier::new(e.dir.path().join("notify.json"));
    n.emit(crate::notify::NewNote {
        source: "test".into(),
        title: "hello".into(),
        body: "body".into(),
        ..Default::default()
    })
    .unwrap();
    let r = call(&e, "GET", "/api/notify", None).await.json();
    assert_eq!(r["unread"], 1);
    let ts = r["notes"][0]["ts"].as_str().unwrap().to_string();
    assert_eq!(
        call(&e, "POST", "/api/notify/ack", Some(json!({"id": ts})))
            .await
            .json()["changed"],
        1
    );
    assert_eq!(
        call(&e, "GET", "/api/notify?unread=1", None).await.json()["notes"],
        json!([])
    );

    let sid = new_session(&e).await;
    call(
        &e,
        "POST",
        &format!("/api/sessions/{sid}/turns"),
        Some(json!({"text": "hi"})),
    )
    .await;
    let u = call(&e, "GET", "/api/usage?by=model", None).await;
    assert_eq!(u.status, 200, "{}", u.body);
    assert!(u.json()["total"]["turns"].is_number());
    assert_eq!(
        call(&e, "GET", "/api/usage?by=bogus", None).await.status,
        400
    );
    assert_eq!(
        call(&e, "GET", "/api/usage?days=x", None).await.json()["code"],
        "invalid_pagination"
    );

    let s = call(&e, "GET", "/api/status", None).await.json();
    assert_eq!(s["version"], env!("CARGO_PKG_VERSION"));
    assert!(s["sessions"]["total"].as_u64().unwrap() >= 1);
    let c = call(&e, "GET", "/api/config", None).await.json();
    assert!(c["backend"].is_string());
    assert!(
        c["mcp_servers"].is_array(),
        "server entries are reduced to names"
    );
}

// ---------------------------------------------------------------------------------------------
// dash_ext routes, JSON body contract and the origin / denial behaviour

use crate::delivery::{ChatSender, Router as DeliveryRouter};
use crate::messaging::ChatRef;

async fn raw_bin(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String, Vec<u8>) {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    let mut out = vec![];
    s.read_to_end(&mut out).await.unwrap();
    let at = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let h = String::from_utf8_lossy(&out[..at]).into_owned();
    let status = h.split(' ').nth(1).unwrap().parse().unwrap();
    (status, h, out[at + 4..].to_vec())
}

#[tokio::test]
async fn json_bodies_must_be_objects() {
    let e = env().await;
    let j = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "every 1h", "prompt": "x"})),
    )
    .await
    .json();
    let id = j["id"].as_str().unwrap().to_string();
    for (m, p) in [
        ("POST", format!("/api/crons/{id}/enable")),
        ("POST", format!("/api/crons/{id}/ack")),
        ("PATCH", format!("/api/crons/{id}")),
        ("POST", "/api/cron-folders".to_string()),
        ("POST", "/api/send-message".to_string()),
        ("PUT", "/api/memory/preferences".to_string()),
    ] {
        for body in ["[1]", "\"s\"", "7", "null"] {
            let r = raw(e.addr, m, &p, &[AUTH], Some(body)).await;
            assert_eq!(r.status, 400, "{m} {p} {body}");
            assert_eq!(r.json()["code"], "body_not_object", "{m} {p} {body}");
            assert_eq!(r.json()["error"]["code"], "body_not_object");
        }
        let r = raw(e.addr, m, &p, &[AUTH], Some("{nope")).await;
        assert_eq!(r.status, 400, "{m} {p}");
        assert_eq!(r.json()["code"], "invalid_json", "{m} {p}");
    }
    // An absent body keeps the defaults for enable and ack.
    let r = raw(
        e.addr,
        "POST",
        &format!("/api/crons/{id}/enable"),
        &[AUTH],
        None,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["enabled"], true);
    let r = raw(
        e.addr,
        "POST",
        &format!("/api/crons/{id}/ack"),
        &[AUTH],
        None,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["acked"], true);
}

#[tokio::test]
async fn cron_ack_toggles_and_reports_missing_jobs() {
    let e = env().await;
    let id = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "every 1h", "prompt": "x"})),
    )
    .await
    .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        call(&e, "GET", &format!("/api/crons/{id}"), None)
            .await
            .json()["acked"],
        false
    );
    let r = call(
        &e,
        "POST",
        &format!("/api/crons/{id}/ack"),
        Some(json!({"acked": true})),
    )
    .await;
    assert_eq!(r.json()["ok"], true);
    assert_eq!(
        call(&e, "GET", &format!("/api/crons/{id}"), None)
            .await
            .json()["acked"],
        true
    );
    call(
        &e,
        "POST",
        &format!("/api/crons/{id}/ack"),
        Some(json!({"acked": false})),
    )
    .await;
    assert_eq!(
        call(&e, "GET", &format!("/api/crons/{id}"), None)
            .await
            .json()["acked"],
        false
    );
    let r = call(
        &e,
        "POST",
        &format!("/api/crons/{id}/ack"),
        Some(json!({"acked": "yes"})),
    )
    .await;
    assert_eq!(r.status, 400);
    let r = call(&e, "POST", "/api/crons/nosuch/ack", Some(json!({}))).await;
    assert_eq!(
        (r.status, r.json()["ok"].clone(), r.json()["code"].clone()),
        (200, json!(false), json!("job_not_found"))
    );
}

#[tokio::test]
async fn cron_folders_crud_and_job_filing() {
    let e = env().await;
    let f = call(
        &e,
        "POST",
        "/api/cron-folders",
        Some(json!({"name": "  Nightly   jobs "})),
    )
    .await;
    assert_eq!(f.status, 201);
    let fj = f.json();
    assert_eq!(fj["name"], "Nightly jobs");
    let fid = fj["id"].as_str().unwrap().to_string();
    assert_eq!(fj["order"], 0);
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/cron-folders",
            Some(json!({"name": "nightly JOBS"}))
        )
        .await
        .status,
        409
    );
    assert_eq!(
        call(&e, "POST", "/api/cron-folders", Some(json!({"name": ""})))
            .await
            .status,
        400
    );
    assert_eq!(
        call(&e, "POST", "/api/cron-folders", Some(json!({})))
            .await
            .json()["code"],
        "invalid_name"
    );
    let second = call(
        &e,
        "POST",
        "/api/cron-folders",
        Some(json!({"name": "Other"})),
    )
    .await
    .json();
    assert_eq!(second["order"], 1);
    let list = call(&e, "GET", "/api/cron-folders", None).await.json();
    assert_eq!(list["folders"].as_array().unwrap().len(), 2);

    // Filing: on create, and on patch; unknown folders are refused; empty un-files.
    let bad = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "every 1h", "prompt": "x", "folder_id": "zzzz"})),
    )
    .await;
    assert_eq!(
        (bad.status, bad.json()["code"].clone()),
        (400, json!("unknown_folder"))
    );
    let job = call(
        &e,
        "POST",
        "/api/crons",
        Some(json!({"schedule": "every 1h", "prompt": "x", "folder_id": fid})),
    )
    .await
    .json();
    assert_eq!(job["folder_id"], fid.as_str());
    let jid = job["id"].as_str().unwrap().to_string();
    let p = call(
        &e,
        "PATCH",
        &format!("/api/crons/{jid}"),
        Some(json!({"folder_id": ""})),
    )
    .await;
    assert_eq!(p.status, 200);
    assert!(p.json()["job"].get("folder_id").is_none());
    call(
        &e,
        "PATCH",
        &format!("/api/crons/{jid}"),
        Some(json!({"folder_id": fid})),
    )
    .await;
    assert_eq!(
        call(
            &e,
            "PATCH",
            &format!("/api/crons/{jid}"),
            Some(json!({"folder_id": "nope"}))
        )
        .await
        .status,
        400
    );

    let r = call(
        &e,
        "PATCH",
        &format!("/api/cron-folders/{fid}"),
        Some(json!({"name": "Renamed"})),
    )
    .await;
    assert_eq!(
        (r.status, r.json()["name"].clone()),
        (200, json!("Renamed"))
    );
    assert_eq!(
        call(
            &e,
            "PATCH",
            "/api/cron-folders/missing",
            Some(json!({"name": "x"}))
        )
        .await
        .status,
        404
    );
    assert_eq!(
        call(
            &e,
            "PATCH",
            &format!("/api/cron-folders/{fid}"),
            Some(json!({"name": "other"}))
        )
        .await
        .status,
        409
    );

    // Deleting a folder un-files its jobs and never deletes them.
    let d = call(&e, "DELETE", &format!("/api/cron-folders/{fid}"), None).await;
    assert_eq!(
        (d.status, d.json()["jobs_unfiled"].clone()),
        (200, json!(1))
    );
    let got = call(&e, "GET", &format!("/api/crons/{jid}"), None).await;
    assert_eq!(got.status, 200);
    assert!(got.json().get("folder_id").is_none());
    assert_eq!(
        call(&e, "DELETE", &format!("/api/cron-folders/{fid}"), None)
            .await
            .status,
        404
    );
    // The folder file persists under the home.
    assert!(e.dir.path().join("home/cron_folders.json").exists());
}

#[tokio::test]
async fn memory_layer_documents_and_settings() {
    let e = env().await;
    let g = call(&e, "GET", "/api/memory/preferences", None)
        .await
        .json();
    assert_eq!(
        (g["content"].clone(), g["exists"].clone()),
        (json!(""), json!(false))
    );
    let r = call(
        &e,
        "PUT",
        "/api/memory/preferences",
        Some(json!({"content": "# Preferences\n- tabs\n"})),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        call(&e, "GET", "/api/memory/preferences", None)
            .await
            .json()["content"],
        "# Preferences\n- tabs\n"
    );
    call(
        &e,
        "PUT",
        "/api/memory/projects",
        Some(json!({"content": "alpha"})),
    )
    .await;
    assert_eq!(
        call(&e, "GET", "/api/memory/projects", None).await.json()["content"],
        "alpha"
    );
    assert_eq!(
        call(
            &e,
            "PUT",
            "/api/memory/projects",
            Some(json!({"content": 5}))
        )
        .await
        .json()["code"],
        "invalid_content"
    );
    let big = "x".repeat(600 * 1024);
    assert_eq!(
        call(
            &e,
            "PUT",
            "/api/memory/projects",
            Some(json!({"content": big}))
        )
        .await
        .status,
        413
    );

    // History: one file per date.
    let r = call(
        &e,
        "PUT",
        "/api/memory/history",
        Some(json!({"date": "2026-01-02", "content": "- 09:00 did a thing\n"})),
    )
    .await;
    assert_eq!(r.status, 200);
    let h = call(&e, "GET", "/api/memory/history", None).await.json();
    assert_eq!(h["days"][0]["date"], "2026-01-02");
    assert_eq!(h["days"][0]["entries"], 1);
    let d = call(&e, "GET", "/api/memory/history?date=2026-01-02", None)
        .await
        .json();
    assert!(d["content"].as_str().unwrap().contains("did a thing"));
    assert_eq!(
        call(&e, "GET", "/api/memory/history?date=2030-01-01", None)
            .await
            .status,
        404
    );
    assert_eq!(
        call(&e, "GET", "/api/memory/history?date=junk", None)
            .await
            .json()["code"],
        "invalid_date"
    );
    assert_eq!(
        call(
            &e,
            "PUT",
            "/api/memory/history",
            Some(json!({"date": "../../x", "content": "a"}))
        )
        .await
        .status,
        400
    );

    // Settings: clamped, persisted in config.toml, validated.
    let s = call(&e, "GET", "/api/memory/settings", None).await.json();
    assert_eq!(s["history_idle_hours"], 3.0);
    let r = call(
        &e,
        "PUT",
        "/api/memory/settings",
        Some(json!({"history_idle_hours": 100, "history_max_days": 30})),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["history_idle_hours"], 24.0);
    assert_eq!(r.json()["history_max_days"], 30);
    let toml = std::fs::read_to_string(e.dir.path().join("home/config.toml")).unwrap();
    assert!(
        toml.contains("[memory]") && toml.contains("history_max_days = 30"),
        "{toml}"
    );
    assert_eq!(
        call(&e, "GET", "/api/memory/settings", None).await.json()["history_max_days"],
        30
    );
    assert_eq!(
        call(
            &e,
            "PUT",
            "/api/memory/settings",
            Some(json!({"history_idle_hours": "x"}))
        )
        .await
        .status,
        400
    );
    assert_eq!(
        call(
            &e,
            "PUT",
            "/api/memory/settings",
            Some(json!({"history_max_days": -1}))
        )
        .await
        .status,
        400
    );
    assert_eq!(
        call(&e, "PUT", "/api/memory/settings", Some(json!({})))
            .await
            .status,
        400
    );
}

#[tokio::test]
async fn portability_export_preview_import_round_trip() {
    let e = env().await;
    let home = e.dir.path().join("home");
    std::fs::create_dir_all(home.join("data")).unwrap();
    std::fs::write(home.join("data/a.txt"), "original").unwrap();
    std::fs::write(home.join("gateway.token"), "SECRET").unwrap();
    let (st, h, tgz) = raw_bin(e.addr, "GET", "/api/portability/export", &[AUTH], b"").await;
    assert_eq!(st, 200, "{h}");
    assert!(h.to_ascii_lowercase().contains("application/gzip"));
    assert!(h.contains("attachment; filename=\"dev-team-export-"));
    assert_eq!(&tgz[..2], &[0x1f, 0x8b]);
    let f = e.dir.path().join("x.tar.gz");
    std::fs::write(&f, &tgz).unwrap();
    let names = String::from_utf8(
        std::process::Command::new("tar")
            .arg("-tzf")
            .arg(&f)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(names.contains("data/a.txt"), "{names}");
    assert!(
        !names.contains("gateway.token"),
        "credentials never leave: {names}"
    );
    assert!(!names.contains(".portability-"), "{names}");
    // The scratch file is gone.
    assert!(std::fs::read_dir(&home)
        .unwrap()
        .flatten()
        .all(|d| !d.file_name().to_string_lossy().starts_with(".portability-")));

    std::fs::write(home.join("data/a.txt"), "changed").unwrap();
    let (st, _, body) = raw_bin(e.addr, "POST", "/api/portability/preview", &[AUTH], &tgz).await;
    assert_eq!(st, 200);
    let p: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(p["ok"], true);
    assert!(p["would_overwrite"].as_u64().unwrap() >= 1);
    assert!(p["listed"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().ends_with("data/a.txt")));
    // Preview changes nothing.
    assert_eq!(
        std::fs::read_to_string(home.join("data/a.txt")).unwrap(),
        "changed"
    );

    let (st, _, body) = raw_bin(e.addr, "POST", "/api/portability/import", &[AUTH], &tgz).await;
    assert_eq!(st, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["code"],
        "confirmation_required"
    );
    let (st, h, body) = raw_bin(
        e.addr,
        "POST",
        "/api/portability/import?confirm=1",
        &[AUTH],
        &tgz,
    )
    .await;
    assert_eq!(st, 200, "{h} {}", String::from_utf8_lossy(&body));
    assert_eq!(
        std::fs::read_to_string(home.join("data/a.txt")).unwrap(),
        "original"
    );
    // A safety snapshot of the pre-import state was taken first.
    assert!(!crate::gwctl::list_snapshots(&home).is_empty());

    // Garbage and hostile archives are refused.
    let (st, _, body) = raw_bin(
        e.addr,
        "POST",
        "/api/portability/preview",
        &[AUTH],
        b"not a tarball",
    )
    .await;
    assert_eq!(st, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["code"],
        "invalid_archive"
    );
    let (st, _, _) = raw_bin(e.addr, "POST", "/api/portability/preview", &[AUTH], b"").await;
    assert_eq!(st, 400);
    let evil = e.dir.path().join("evil");
    std::fs::create_dir_all(&evil).unwrap();
    std::fs::write(evil.join("gateway_signing.key"), "k").unwrap();
    std::fs::write(evil.join("ok.txt"), "k").unwrap();
    let evil_tgz = e.dir.path().join("evil.tar.gz");
    assert!(std::process::Command::new("tar")
        .arg("-czf")
        .arg(&evil_tgz)
        .arg("-C")
        .arg(&evil)
        .arg(".")
        .status()
        .unwrap()
        .success());
    let bytes = std::fs::read(&evil_tgz).unwrap();
    let (_, _, body) = raw_bin(e.addr, "POST", "/api/portability/preview", &[AUTH], &bytes).await;
    let p: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(p["ok"], false);
    assert!(p["refused_paths"][0]
        .as_str()
        .unwrap()
        .contains("gateway_signing.key"));
    let (st, _, body) = raw_bin(
        e.addr,
        "POST",
        "/api/portability/import?confirm=1",
        &[AUTH],
        &bytes,
    )
    .await;
    assert_eq!(st, 422, "{}", String::from_utf8_lossy(&body));
    assert!(
        !home.join("ok.txt").exists(),
        "a refused archive extracts nothing"
    );
    // Unauthenticated callers get nothing.
    let (st, _, _) = raw_bin(e.addr, "GET", "/api/portability/export", &[], b"").await;
    assert_eq!(st, 403);
}

struct RecChat(std::sync::Mutex<Vec<(ChatRef, String)>>);
#[async_trait]
impl ChatSender for RecChat {
    async fn send(&self, to: &ChatRef, text: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().push((to.clone(), text.to_string()));
        Ok(())
    }
}

#[tokio::test]
async fn send_message_lands_in_the_inbox_and_optionally_the_owner_dm() {
    let e = env().await;
    let rec = Arc::new(RecChat(Default::default()));
    let mut mcfg = crate::messaging::MessagingConfig::default();
    mcfg.slack.policy.enabled = true;
    mcfg.slack.policy.allow = vec!["U1".into()];
    let notify = e.dir.path().join("notify-router.json");
    *e.gw.dash.ext.router.lock().unwrap() = Some(Arc::new(DeliveryRouter {
        notifier: crate::notify::Notifier::new(&notify),
        chat: rec.clone(),
        mcfg,
        default_deliver: "inbox".into(),
        sel: None,
    }));
    let r = call(
        &e,
        "POST",
        "/api/send-message",
        Some(json!({"text": "build is green", "title": "CI"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["delivered_to"], json!(["dashboard"]));
    assert!(rec.0.lock().unwrap().is_empty());
    let notes = crate::notify::Notifier::new(&notify).list(false).unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].title, "CI");
    let r = call(
        &e,
        "POST",
        "/api/send-message",
        Some(json!({"text": "ping", "session": "slack", "blocks": [{"type": "section"}]})),
    )
    .await;
    assert_eq!(r.json()["delivered_to"], json!(["dashboard", "slack:U1"]));
    assert_eq!(rec.0.lock().unwrap()[0].0.channel, "U1");
    assert!(rec.0.lock().unwrap()[0].1.contains("ping"));
    for bad in [json!({}), json!({"text": "  "}), json!({"text": 5})] {
        let r = call(&e, "POST", "/api/send-message", Some(bad)).await;
        assert_eq!(
            (r.status, r.json()["code"].clone()),
            (400, json!("invalid_text"))
        );
    }
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/send-message",
            Some(json!({"text": "x", "blocks": "no"}))
        )
        .await
        .json()["code"],
        "invalid_blocks"
    );
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/send-message",
            Some(json!({"text": "x".repeat(21_000)}))
        )
        .await
        .status,
        413
    );
}

#[tokio::test]
async fn system_metrics_are_live() {
    let e = env().await;
    let s = call(&e, "GET", "/api/system", None).await.json();
    assert_eq!(s["pid"], std::process::id());
    assert!(s["cpus"].as_u64().unwrap() >= 1);
    assert_eq!(s["version"], env!("CARGO_PKG_VERSION"));
    assert!(s["time"].is_string() && s["runs"]["active"].is_number());
    assert!(s["rss_mb"].is_number());
}

#[tokio::test]
async fn denials_are_403_with_x_auth_required_and_a_page_for_navigations() {
    let e = env().await;
    let r = raw(e.addr, "GET", "/api/status", &[], None).await;
    assert_eq!(r.status, 403);
    assert_eq!(r.header("X-Auth-Required").as_deref(), Some("true"));
    assert_eq!(r.json()["error"]["code"], "unauthorized");
    assert!(r.header("WWW-Authenticate").is_none());
    let r = raw(
        e.addr,
        "GET",
        "/api/status",
        &[("Accept", "text/html,application/xhtml+xml")],
        None,
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(r.header("X-Auth-Required").as_deref(), Some("true"));
    assert!(r.header("Content-Type").unwrap().starts_with("text/html"));
    assert!(r.body.contains("dev-team token"), "{}", r.body);
    // A fetch (Accept */*) and a mutating call get JSON even if they mention html later.
    let r = raw(
        e.addr,
        "POST",
        "/api/sessions",
        &[("Accept", "text/html")],
        Some("{}"),
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json()["error"]["code"], "unauthorized");
    // Credentialed calls are unaffected.
    assert_eq!(call(&e, "GET", "/api/status", None).await.status, 200);
}

#[tokio::test]
async fn configured_origins_and_cookie_path_prefix() {
    let e = env().await;
    let o = [
        ("Authorization", "Bearer test-master-token"),
        ("Origin", "https://dash.example.com"),
    ];
    assert_eq!(
        raw(e.addr, "GET", "/api/status", &o, None).await.status,
        403
    );
    e.gw.set_net(origin::Net::from_cfg(&origin::GatewayCfg {
        url: "https://dash.example.com/crew".into(),
        allowed_origins: vec!["https://alt.example.com".into()],
    }));
    assert_eq!(
        raw(e.addr, "GET", "/api/status", &o, None).await.status,
        200
    );
    let alt = [
        ("Authorization", "Bearer test-master-token"),
        ("Origin", "https://alt.example.com"),
    ];
    assert_eq!(
        raw(e.addr, "GET", "/api/status", &alt, None).await.status,
        200
    );
    let evil = [
        ("Authorization", "Bearer test-master-token"),
        ("Origin", "https://evil.example.com"),
    ];
    let r = raw(e.addr, "GET", "/api/status", &evil, None).await;
    assert_eq!(
        (r.status, r.json()["error"]["code"].clone()),
        (403, json!("bad_origin"))
    );
    // The refresh cookie is scoped to the proxy prefix.
    let link = fresh_link(&e, json!({})).await;
    let r = raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await;
    assert!(
        cookies_of(&r)["dt_refresh"]
            .1
            .contains("Path=/crew/api/auth"),
        "{:?}",
        cookies_of(&r)["dt_refresh"]
    );
    // An unusable URL falls back to the plain path.
    e.gw.set_net(origin::Net::from_cfg(&origin::GatewayCfg {
        url: "https://h/api/auth".into(),
        allowed_origins: vec![],
    }));
    let link = fresh_link(&e, json!({})).await;
    let r = raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await;
    assert!(cookies_of(&r)["dt_refresh"].1.contains("Path=/api/auth;"));
}

#[tokio::test]
async fn forwarded_proto_is_believed_from_a_loopback_peer() {
    let e = env().await;
    let link = fresh_link(&e, json!({})).await;
    let r = raw(
        e.addr,
        "GET",
        &format!("/?token={link}"),
        &[("X-Forwarded-Proto", "https")],
        None,
    )
    .await;
    assert!(
        cookies_of(&r)["dt_session"].1.contains("Secure"),
        "needs no trust flag from loopback"
    );
    let link = fresh_link(&e, json!({})).await;
    let r = raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await;
    assert!(!cookies_of(&r)["dt_session"].1.contains("Secure"));
    let link = fresh_link(&e, json!({})).await;
    let r = raw(
        e.addr,
        "GET",
        &format!("/?token={link}"),
        &[("X-Forwarded-Proto", "http")],
        None,
    )
    .await;
    assert!(!cookies_of(&r)["dt_session"].1.contains("Secure"));
}

#[tokio::test]
async fn token_auth_outcomes_are_audited() {
    let e = env().await;
    let outcomes = |e: &Env| -> Vec<String> {
        e.gw.sel
            .as_ref()
            .unwrap()
            .recent(200)
            .unwrap()
            .iter()
            .filter(|v| v.operation == "dashboard.token_auth")
            .map(|v| v.outcome.clone())
            .collect()
    };
    assert_eq!(raw(e.addr, "GET", "/", &[], None).await.status, 200);
    assert_eq!(
        raw(e.addr, "GET", "/?token=dt1.garbage", &[], None)
            .await
            .status,
        200
    );
    let o = outcomes(&e);
    assert!(o.contains(&"shell_unauth".to_string()), "{o:?}");
    assert!(
        o.contains(&"shell_unauth_invalid_token".to_string()),
        "{o:?}"
    );
    // A valid cookie authenticated; the ?token= beside it was ignored.
    let link = fresh_link(&e, json!({})).await;
    let r = raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await;
    let ck = format!("dt_session={}", cookies_of(&r)["dt_session"].0);
    let other = fresh_link(&e, json!({})).await;
    let r = raw(
        e.addr,
        "GET",
        &format!("/api/status?token={other}"),
        &[("Cookie", &ck)],
        None,
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(outcomes(&e).contains(&"query_token_rejected".to_string()));
    // A denied API call is recorded too.
    raw(e.addr, "GET", "/api/status", &[], None).await;
    assert!(outcomes(&e).contains(&"denied".to_string()));
}

#[tokio::test]
async fn internal_secret_route_class() {
    let e = env().await;
    let body = r#"{"text":"from a hook"}"#;
    let hdr = |s: &'static str| [("X-Internal-Secret", s)];
    // No secret configured: the header opens nothing.
    let r = raw(
        e.addr,
        "POST",
        "/api/send-message",
        &hdr("s3cret-internal"),
        Some(body),
    )
    .await;
    assert_eq!(
        (r.status, r.header("X-Auth-Required").as_deref()),
        (403, Some("true"))
    );
    e.gw.set_internal_secret(Some("s3cret-internal".into()));
    let notify = e.dir.path().join("n2.json");
    *e.gw.dash.ext.router.lock().unwrap() = Some(Arc::new(DeliveryRouter {
        notifier: crate::notify::Notifier::new(&notify),
        chat: Arc::new(RecChat(Default::default())),
        mcfg: Default::default(),
        default_deliver: "inbox".into(),
        sel: None,
    }));
    let r = raw(
        e.addr,
        "POST",
        "/api/send-message",
        &hdr("s3cret-internal"),
        Some(body),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = raw(
        e.addr,
        "POST",
        "/api/send-message",
        &hdr("wrong"),
        Some(body),
    )
    .await;
    assert_eq!(r.status, 403);
    // Only the internal route class: nothing else opens with the secret.
    let r = raw(
        e.addr,
        "GET",
        "/api/sessions",
        &hdr("s3cret-internal"),
        None,
    )
    .await;
    assert_eq!(r.status, 403);
    let r = raw(
        e.addr,
        "POST",
        "/api/crons",
        &hdr("s3cret-internal"),
        Some(r#"{"schedule":"every 1h","command":"id"}"#),
    )
    .await;
    assert_eq!(r.status, 403);
    // The call was audited as internal.
    let evs = e.gw.sel.as_ref().unwrap().recent(100).unwrap();
    assert!(evs
        .iter()
        .any(|v| v.operation == "messaging.send" && v.outcome == "allowed"));
}

#[tokio::test]
async fn summary_reports_cron_and_lesson_counts() {
    let e = env().await;
    let s = call(&e, "GET", "/api/summary", None).await.json();
    assert_eq!(s["cron"]["total"], 0);
    assert_eq!(s["lessons"]["total"], 0);
    call(
        &e,
        "POST",
        "/api/lessons",
        Some(json!({"text": "always run cargo test"})),
    )
    .await;
    let s = call(&e, "GET", "/api/summary", None).await.json();
    assert_eq!(s["lessons"]["total"], 1);
}

// ---------------------------------------------------------------------------------------------
// app API (crews, channels, work, system)

fn home_of(e: &Env) -> std::path::PathBuf {
    e.dir.path().join("home")
}

/// A request authenticated as a dashboard session (link token -> cookie), not the master token.
async fn session_call(e: &Env, method: &str, path: &str, body: Option<Value>) -> Resp {
    let link = fresh_link(e, json!({})).await;
    let c = cookies_of(&raw(e.addr, "GET", &format!("/?token={link}"), &[], None).await);
    let ck = format!("dt_session={}", c["dt_session"].0);
    let origin = format!("http://{}", e.addr);
    let b = body.map(|b| b.to_string());
    raw(
        e.addr,
        method,
        path,
        &[("Cookie", &ck), ("Origin", &origin)],
        b.as_deref(),
    )
    .await
}

async fn poll_until<F: Fn(&Value) -> bool>(e: &Env, path: &str, ok: F) -> Value {
    for _ in 0..100 {
        let v = call(e, "GET", path, None).await.json();
        if ok(&v) {
            return v;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("condition never held for {path}");
}

#[tokio::test]
async fn app_routes_all_require_auth() {
    let e = env().await;
    let mut n = 0;
    for (m, p, a) in route_access::ROUTES {
        let app = [
            "crews.",
            "channels.",
            "tasks.",
            "workflows.",
            "models.",
            "skills.",
            "mcp.",
            "doctor.",
            "logs.",
            "audit.",
            "config.registry",
            "config.write",
            "sessions.stats",
        ];
        if !app.iter().any(|x| a.action.starts_with(x)) {
            continue;
        }
        n += 1;
        let path = p.replace("{id}", "x").replace("{name}", "x");
        let r = raw(e.addr, m, &path, &[], Some("{}")).await;
        assert_eq!(r.status, 403, "{m} {p} must need a token");
    }
    assert!(n >= 35, "only {n} app routes found");
}

#[tokio::test]
async fn crews_crud_pause_and_validation() {
    let e = env().await;
    let r = call(&e, "GET", "/api/crews", None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["crews"], json!([]));
    assert_eq!(r.json()["conductor"], "dev-team-conductor");
    // create
    let r = call(
        &e,
        "POST",
        "/api/crews",
        Some(json!({"name": "coder", "description": "writes code", "triggers": "code,python", "model": "haiku", "session_color": "#112233"})),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["created"], true);
    let list = call(&e, "GET", "/api/crews", None).await.json();
    let row = &list["crews"][0];
    assert_eq!(row["name"], "coder");
    assert_eq!(row["model"], "haiku");
    assert_eq!(row["paused"], false);
    assert_eq!(row["thread_session"], Value::Null);
    assert_eq!(row["approval"], "ask");
    // update merges and an empty string clears
    let r = call(
        &e,
        "POST",
        "/api/crews",
        Some(json!({"name": "coder", "description": "writes great code", "model": ""})),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["created"], false);
    let one = call(&e, "GET", "/api/crews/coder", None).await.json();
    assert_eq!(one["description"], "writes great code");
    assert_eq!(one["triggers"], "code,python");
    assert_eq!(one["binding"]["crew"], "coder");
    assert_eq!(one["rules"], json!([]));
    assert!(one["binding"]["workspace"].is_string());
    // validation
    for bad in [
        json!({}),
        json!({"name": "bad name"}),
        json!({"name": "x", "backend": "gpt"}),
        json!({"name": "x", "agent": "no-such-agent"}),
        json!({"name": "x", "session_color": "red"}),
        json!({"name": 5}),
    ] {
        let r = call(&e, "POST", "/api/crews", Some(bad.clone())).await;
        assert_eq!(r.status, 400, "{bad}: {}", r.body);
        assert!(r.json()["error"]["code"].is_string());
    }
    assert_eq!(call(&e, "GET", "/api/crews/nope", None).await.status, 404);
    // pause / resume (the engine's pause check reads the settings through the test seam)
    let cfg = home_of(&e).join("config.toml");
    crate::crews::TEST_SETTINGS.with(|t| {
        *t.borrow_mut() = Some(crate::crews::CrewSettings::load_files(
            std::slice::from_ref(&cfg),
        ));
    });
    let r = call(&e, "POST", "/api/crews/coder/pause", None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["paused"], true);
    let list = call(&e, "GET", "/api/crews", None).await.json();
    assert_eq!(list["crews"][0]["paused"], true);
    assert_eq!(
        call(&e, "POST", "/api/crews/coder/resume", None)
            .await
            .json()["was_paused"],
        true
    );
    assert_eq!(
        call(&e, "POST", "/api/crews/nope/pause", None).await.status,
        404
    );
    assert_eq!(
        call(&e, "POST", "/api/crews/nope/resume", None)
            .await
            .status,
        404
    );
    // rules, briefing and member memory
    let r = call(
        &e,
        "POST",
        "/api/crews/coder/rules",
        Some(json!({"text": "always run the tests"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["rules"], json!(["always run the tests"]));
    let r = call(&e, "DELETE", "/api/crews/coder/rules/9", None).await;
    assert_eq!(r.status, 400);
    let r = call(&e, "DELETE", "/api/crews/coder/rules/1", None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["rules"], json!([]));
    let r = call(
        &e,
        "PUT",
        "/api/crews/coder/briefing",
        Some(json!({"text": "Owns the parser."})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let one = call(&e, "GET", "/api/crews/coder", None).await.json();
    assert_eq!(one["briefing"], "Owns the parser.");
    let r = call(
        &e,
        "POST",
        "/api/crews/coder/memory",
        Some(json!({"text": "prefers small PRs"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/crews/nope/rules",
            Some(json!({"text": "x"}))
        )
        .await
        .status,
        404
    );
    crate::crews::TEST_SETTINGS.with(|t| *t.borrow_mut() = None);
    // delete
    assert_eq!(
        call(&e, "DELETE", "/api/crews/coder", None).await.status,
        200
    );
    assert_eq!(
        call(&e, "DELETE", "/api/crews/coder", None).await.status,
        404
    );
    // audited with the route label
    let ev = e.gw.sel.as_ref().unwrap().recent(100).unwrap();
    assert!(ev
        .iter()
        .any(|v| v.operation == "crews.upsert" && v.outcome == "allowed"));
    assert!(ev.iter().any(|v| v.operation == "crews.delete"));
}

#[tokio::test]
async fn crew_message_runs_a_turn_and_queues_when_paused() {
    let e = env().await;
    let cfg = home_of(&e).join("config.toml");
    std::fs::write(
        &cfg,
        "[crews.coder]\ndescription = \"writes code\"\ntriggers = \"code\"\n",
    )
    .unwrap();
    crate::crews::TEST_SETTINGS.with(|t| {
        *t.borrow_mut() = Some(crate::crews::CrewSettings::load_files(
            std::slice::from_ref(&cfg),
        ));
    });
    let r = call(
        &e,
        "POST",
        "/api/crews/coder/message",
        Some(json!({"text": "hello crew"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let j = r.json();
    assert_eq!(j["text"], "echo: hello crew");
    let sid = j["session"].as_str().unwrap().to_string();
    let row = &call(&e, "GET", "/api/crews", None).await.json()["crews"][0];
    assert_eq!(row["thread_session"], sid.as_str());
    assert!(row["last_activity"].is_string());
    // the session list knows the crew and its cost fields
    let sess = call(&e, "GET", "/api/sessions", None).await.json();
    let s = sess
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == sid.as_str())
        .unwrap();
    assert_eq!(s["crew"], "coder");
    assert!(s.get("cost_usd").is_some() && s.get("model").is_some() && s["running"] == false);
    // stats
    let st = call(&e, "GET", &format!("/api/sessions/{sid}/stats"), None).await;
    assert_eq!(st.status, 200);
    assert_eq!(st.json()["session"], sid.as_str());
    assert_eq!(st.json()["crew"], "coder");
    assert!(st.json()["turns"].as_u64().unwrap() >= 1, "{}", st.body);
    assert_eq!(
        call(&e, "GET", "/api/sessions/nope/stats", None)
            .await
            .status,
        404
    );
    // paused: the message queues instead of running
    call(&e, "POST", "/api/crews/coder/pause", None).await;
    let r = call(
        &e,
        "POST",
        "/api/crews/coder/message",
        Some(json!({"text": "later"})),
    )
    .await;
    assert_eq!(r.status, 202);
    assert_eq!(r.json()["paused"], true);
    assert_eq!(r.json()["queued"], true);
    // bad input
    for (path, body, status) in [
        ("/api/crews/coder/message", json!({}), 400),
        ("/api/crews/coder/message", json!({"text": "  "}), 400),
        (
            "/api/crews/coder/message",
            json!({"text": "x", "mode": "yell"}),
            400,
        ),
        ("/api/crews/nope/message", json!({"text": "x"}), 404),
    ] {
        assert_eq!(
            call(&e, "POST", path, Some(body)).await.status,
            status,
            "{path}"
        );
    }
    crate::crews::TEST_SETTINGS.with(|t| *t.borrow_mut() = None);
}

#[tokio::test]
async fn conduct_starts_a_background_conductor_session() {
    let e = env().await;
    let r = call(&e, "POST", "/api/crews/conduct", Some(json!({}))).await;
    assert_eq!(r.status, 400);
    let r = call(
        &e,
        "POST",
        "/api/crews/conduct",
        Some(json!({"goal": "ship it"})),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    let sid = r.json()["session"].as_str().unwrap().to_string();
    let v = poll_until(&e, &format!("/api/sessions/{sid}"), |v| {
        v["running"] == false && v["total"].as_u64().unwrap_or(0) >= 2
    })
    .await;
    assert!(v["meta"]["title"]
        .as_str()
        .unwrap()
        .starts_with("conductor: ship it"));
    let t = call(&e, "GET", &format!("/api/crews/{sid}/timeline"), None).await;
    assert_eq!(t.status, 200);
    assert_eq!(t.json()["root"], sid.as_str());
    assert_eq!(t.json()["workers"], json!([]));
    let d = call(&e, "GET", &format!("/api/crews/{sid}"), None).await;
    assert_eq!(d.status, 200);
    assert_eq!(
        call(&e, "GET", "/api/crews/nope/timeline", None)
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn channels_create_post_show_close() {
    let e = env().await;
    let r = call(&e, "GET", "/api/channels", None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["channels"], json!([]));
    assert!(r.json()["presets"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "dev-review"));
    for (body, status) in [
        (json!({}), 400),
        (json!({"topic": "t"}), 400),
        (json!({"topic": "t", "preset": "nope"}), 400),
        (
            json!({"topic": "t", "members": [{"agent": "dev-team"}]}),
            400,
        ),
        (json!({"topic": "t", "members": [{"id": "bad id"}]}), 400),
        (
            json!({"topic": "t", "members": [{"id": "a", "listen": "shout"}]}),
            400,
        ),
        (
            json!({"topic": "t", "members": [{"id": "a"}], "orchestrator": "zed"}),
            400,
        ),
    ] {
        let r = call(&e, "POST", "/api/channels", Some(body.clone())).await;
        assert_eq!(r.status, status, "{body}: {}", r.body);
    }
    let r = call(
        &e,
        "POST",
        "/api/channels",
        Some(json!({"topic": "plan", "members": [{"id": "lead", "orchestrator": true, "role": "lead"}]})),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let id = r.json()["id"].as_str().unwrap().to_string();
    let list = call(&e, "GET", "/api/channels", None).await.json();
    assert_eq!(list["channels"][0]["topic"], "plan");
    assert_eq!(list["channels"][0]["members"][0]["id"], "lead");
    let r = call(
        &e,
        "POST",
        &format!("/api/channels/{id}/messages"),
        Some(json!({"text": "hello team"})),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(r.json()["message"]["kind"], "human");
    let v = poll_until(&e, &format!("/api/channels/{id}"), |v| {
        v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["sender"] == "lead")
    })
    .await;
    assert_eq!(v["members"][0]["id"], "lead");
    assert_eq!(
        v["message_count"].as_u64().unwrap() as usize,
        v["messages"].as_array().unwrap().len()
    );
    // since filter
    let first = v["messages"][0]["id"].as_str().unwrap();
    let later = call(
        &e,
        "GET",
        &format!("/api/channels/{id}?since={first}"),
        None,
    )
    .await
    .json();
    assert!(later["messages"].as_array().unwrap().len() < v["messages"].as_array().unwrap().len());
    // bad input
    assert_eq!(
        call(
            &e,
            "POST",
            &format!("/api/channels/{id}/messages"),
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
            "/api/channels/ch-nope/messages",
            Some(json!({"text": "x"}))
        )
        .await
        .status,
        404
    );
    assert_eq!(
        call(&e, "GET", "/api/channels/ch-nope", None).await.status,
        404
    );
    assert_eq!(
        call(&e, "DELETE", &format!("/api/channels/{id}"), None)
            .await
            .status,
        200
    );
    assert_eq!(
        call(&e, "GET", &format!("/api/channels/{id}"), None)
            .await
            .status,
        404
    );
    assert_eq!(
        call(&e, "DELETE", &format!("/api/channels/{id}"), None)
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn tasks_queue_list_show_cancel() {
    let e = env().await;
    assert_eq!(
        call(&e, "GET", "/api/tasks", None).await.json()["tasks"],
        json!([])
    );
    for (body, status) in [
        (json!({}), 400),
        (json!({"prompt": "x", "agent": "no-such"}), 400),
        (json!({"prompt": "x", "max_attempts": 99}), 400),
        (json!({"prompt": "x", "run_at": "whenever"}), 400),
        (json!({"prompt": "x", "cwd": "/"}), 400),
        (json!({"prompt": "x", "mode": "both"}), 400),
        (json!({"mode": "run"}), 400),
    ] {
        let r = call(&e, "POST", "/api/tasks", Some(body.clone())).await;
        assert_eq!(r.status, status, "{body}: {}", r.body);
    }
    let r = call(
        &e,
        "POST",
        "/api/tasks",
        Some(json!({"prompt": "write the changelog", "run_at": "2099-01-01 09:00"})),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let id = r.json()["id"].as_str().unwrap().to_string();
    let list = call(&e, "GET", "/api/tasks", None).await.json();
    assert_eq!(list["tasks"][0]["id"], id.as_str());
    assert_eq!(list["tasks"][0]["state"], "queued");
    assert_eq!(list["tasks"][0]["source"], "queue");
    assert_eq!(list["counts"]["queued"], 1);
    let filtered = call(&e, "GET", "/api/tasks?state=done", None).await.json();
    assert_eq!(filtered["tasks"], json!([]));
    let one = call(&e, "GET", &format!("/api/tasks/{id}"), None).await;
    assert_eq!(one.status, 200);
    assert_eq!(
        one.json()["record"]["params"]["prompt"],
        "write the changelog"
    );
    assert!(one.json()["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["kind"] == "accepted"));
    let c = call(&e, "POST", &format!("/api/tasks/{id}/cancel"), None).await;
    assert_eq!(c.status, 200);
    assert_eq!(c.json()["state"], "cancelled");
    assert_eq!(
        call(&e, "POST", &format!("/api/tasks/{id}/cancel"), None)
            .await
            .status,
        409
    );
    assert_eq!(
        call(&e, "GET", "/api/tasks/tq-nope", None).await.status,
        404
    );
    assert_eq!(
        call(&e, "POST", "/api/tasks/tq-nope/cancel", None)
            .await
            .status,
        404
    );
    assert_eq!(
        call(
            &e,
            "POST",
            &format!("/api/tasks/{id}/approval"),
            Some(json!({"step": 1, "approve": true}))
        )
        .await
        .status,
        404
    );
}

#[tokio::test]
async fn task_runs_start_in_the_background_and_validate_needs_master() {
    let e = env().await;
    let r = session_call(
        &e,
        "POST",
        "/api/tasks",
        Some(json!({"goal": "do it", "mode": "run", "validate": "true"})),
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json()["code"], "owner_only");
    let r = call(
        &e,
        "POST",
        "/api/tasks",
        Some(json!({"goal": "tidy the repo", "mode": "run", "title": "Tidy"})),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(r.json()["source"], "run");
    let id = r.json()["id"].as_str().unwrap().to_string();
    let v = poll_until(&e, &format!("/api/tasks/{id}"), |v| {
        v["state"].is_string() && v["source"] == "run"
    })
    .await;
    assert_eq!(v["title"], "Tidy");
    assert!(v["state_detail"]["spec"]["goal"] == "tidy the repo");
    // wait for the (mock) run to settle, then it shows in the unified list
    poll_until(&e, &format!("/api/tasks/{id}"), |v| {
        !matches!(v["state"].as_str(), Some("planning") | Some("running"))
    })
    .await;
    let list = call(&e, "GET", "/api/tasks?source=run", None).await.json();
    assert_eq!(list["tasks"][0]["id"], id.as_str());
    assert_eq!(
        call(
            &e,
            "POST",
            &format!("/api/tasks/{id}/approval"),
            Some(json!({"step": 1}))
        )
        .await
        .status,
        400
    );
}

#[tokio::test]
async fn workflows_list_run_show_cancel() {
    let e = env().await;
    let l = call(&e, "GET", "/api/workflows", None).await.json();
    let names: Vec<&str> = l["workflows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"ci-red-triage"), "{names:?}");
    let defs = home_of(&e).join("workflows").join("defs");
    std::fs::create_dir_all(&defs).unwrap();
    std::fs::write(
        defs.join("hello.json"),
        r#"{"name":"hello","description":"d","args":{"who":{"default":"w"}},
            "steps":[{"kind":"return","value":{"greeting":"hi {{args.who}}"}}]}"#,
    )
    .unwrap();
    assert_eq!(
        call(&e, "POST", "/api/workflows/nope/run", Some(json!({})))
            .await
            .status,
        404
    );
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/workflows/ci-red-triage/run",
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
            "/api/workflows/hello/run",
            Some(json!({"args": {"bogus": 1}}))
        )
        .await
        .status,
        400
    );
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/workflows/hello/run",
            Some(json!({"args": 5}))
        )
        .await
        .status,
        400
    );
    let r = call(
        &e,
        "POST",
        "/api/workflows/hello/run",
        Some(json!({"args": {"who": "Ada"}})),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    let rid = r.json()["run_id"].as_str().unwrap().to_string();
    let v = poll_until(&e, &format!("/api/workflows/runs/{rid}"), |v| {
        v["status"] == "finished"
    })
    .await;
    assert_eq!(v["result"]["greeting"], "hi Ada");
    assert!(v["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "run_finished"));
    let runs = call(&e, "GET", "/api/workflows/runs", None).await.json();
    assert_eq!(runs["runs"][0]["run_id"], rid.as_str());
    assert_eq!(runs["runs"][0]["name"], "hello");
    assert_eq!(
        call(
            &e,
            "POST",
            &format!("/api/workflows/runs/{rid}/cancel"),
            None
        )
        .await
        .status,
        409
    );
    assert_eq!(
        call(&e, "POST", "/api/workflows/runs/nope/cancel", None)
            .await
            .status,
        404
    );
    assert_eq!(
        call(&e, "GET", "/api/workflows/runs/nope", None)
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn models_and_agents_carry_registry_and_spec_details() {
    let e = env().await;
    let m = call(&e, "GET", "/api/models", None).await.json();
    let rows = m["models"].as_array().unwrap();
    assert!(!rows.is_empty());
    let h = rows
        .iter()
        .find(|r| {
            r["aliases"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == "haiku"))
        })
        .expect("haiku alias");
    assert!(h["window"].as_u64().unwrap() >= 100_000);
    assert!(h["pricing"]["input"].as_f64().unwrap() > 0.0);
    assert!(h["resolved_id"].as_str().unwrap().contains("anthropic"));
    assert!(m["default"].is_string() && m["region"].is_string());
    let a = call(&e, "GET", "/api/agents", None).await.json();
    assert!(a[0].get("approval_mode").is_some() && a[0].get("mcp_servers").is_some());
}

#[tokio::test]
async fn skills_list_read_and_edit_user_skills() {
    let e = env().await;
    let l = call(&e, "GET", "/api/skills", None).await.json();
    let b = l["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source"] == "builtin")
        .expect("a builtin skill");
    assert_eq!(b["editable"], false);
    let one = call(
        &e,
        "GET",
        &format!("/api/skills/{}", b["name"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(one.status, 200);
    assert!(one.json()["content"].as_str().unwrap().contains("---"));
    assert_eq!(call(&e, "GET", "/api/skills/nope", None).await.status, 404);
    let body = "---\nname: my-skill\ndescription: Does a thing\n---\nSteps here\n";
    let r = call(
        &e,
        "PUT",
        "/api/skills/my-skill",
        Some(json!({"content": body})),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let r = call(
        &e,
        "PUT",
        "/api/skills/my-skill",
        Some(json!({"content": format!("{body}more\n")})),
    )
    .await;
    assert_eq!(r.status, 200);
    let one = call(&e, "GET", "/api/skills/my-skill", None).await.json();
    assert_eq!(one["source"], "user");
    assert_eq!(one["editable"], true);
    assert_eq!(one["description"], "Does a thing");
    assert!(one["content"].as_str().unwrap().ends_with("more\n"));
    for (name, body) in [
        ("Bad Name", json!({"content": "x"})),
        ("../x", json!({"content": "x"})),
        ("ok", json!({})),
        ("ok", json!({"content": "  "})),
    ] {
        let r = call(
            &e,
            "PUT",
            &format!(
                "/api/skills/{}",
                name.replace(' ', "%20").replace("../", "..%2F")
            ),
            Some(body),
        )
        .await;
        assert!(
            r.status == 400 || r.status == 404,
            "{name}: {} {}",
            r.status,
            r.body
        );
    }
}

#[tokio::test]
async fn mcp_servers_add_enable_probe_remove() {
    let e = env().await;
    let l = call(&e, "GET", "/api/mcp/servers", None).await;
    assert_eq!(l.status, 200);
    assert!(l.json()["servers"].is_array());
    // a command server is the master token's call
    let body = json!({"name": "local", "command": "echo", "args": ["hi"]});
    let r = session_call(&e, "POST", "/api/mcp/servers", Some(body.clone())).await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json()["code"], "owner_only");
    for bad in [
        json!({}),
        json!({"name": "x"}),
        json!({"name": "x", "url": "ftp://h"}),
        json!({"name": "x", "command": "a", "url": "http://h"}),
        json!({"name": "bad name", "url": "http://h"}),
    ] {
        let r = call(&e, "POST", "/api/mcp/servers", Some(bad.clone())).await;
        assert_eq!(r.status, 400, "{bad}: {}", r.body);
    }
    let r = session_call(
        &e,
        "POST",
        "/api/mcp/servers",
        Some(json!({"name": "remote", "url": "http://127.0.0.1:9/mcp"})),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let again = call(
        &e,
        "POST",
        "/api/mcp/servers",
        Some(json!({"name": "remote", "url": "http://127.0.0.1:9/mcp"})),
    )
    .await;
    assert_eq!(again.status, 409);
    let file = std::fs::read_to_string(home_of(&e).join("mcp.json")).unwrap();
    assert!(file.contains("remote"));
    let r = call(
        &e,
        "POST",
        "/api/mcp/servers/remote/enabled",
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(std::fs::read_to_string(home_of(&e).join("mcp.json"))
        .unwrap()
        .contains("disabled"));
    assert_eq!(
        call(
            &e,
            "POST",
            "/api/mcp/servers/remote/enabled",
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
            "/api/mcp/servers/ghost/enabled",
            Some(json!({"enabled": true}))
        )
        .await
        .status,
        404
    );
    assert_eq!(
        call(&e, "POST", "/api/mcp/servers/ghost/probe", None)
            .await
            .status,
        404
    );
    assert_eq!(
        call(&e, "DELETE", "/api/mcp/servers/remote", None)
            .await
            .status,
        200
    );
    assert_eq!(
        call(&e, "DELETE", "/api/mcp/servers/remote", None)
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn doctor_logs_and_audit_read_their_sources() {
    let e = env().await;
    let d = call(&e, "GET", "/api/doctor", None).await;
    assert_eq!(d.status, 200);
    let j = d.json();
    let rows = j["rows"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["name"] == "home"));
    assert!(rows
        .iter()
        .all(|r| matches!(r["level"].as_str(), Some("ok" | "warn" | "fail"))));
    assert_eq!(
        j["summary"]["ok"].as_u64().unwrap()
            + j["summary"]["warn"].as_u64().unwrap()
            + j["summary"]["fail"].as_u64().unwrap(),
        rows.len() as u64
    );
    // logs
    let l = call(&e, "GET", "/api/logs", None).await.json();
    assert_eq!(l["exists"], false);
    std::fs::write(
        home_of(&e).join("gateway.log"),
        "2026-01-01T00:00:00Z  INFO started\n2026-01-01T00:00:01Z  WARN slow disk\n2026-01-01T00:00:02Z ERROR boom token=sk-ant-api03-abcdefghijklmnopqrstuvwxyz\n",
    )
    .unwrap();
    let l = call(&e, "GET", "/api/logs?lines=2", None).await.json();
    assert_eq!(l["lines"].as_array().unwrap().len(), 2);
    assert!(!l["lines"]
        .to_string()
        .contains("sk-ant-api03-abcdefghijklmnopqrstuvwxyz"));
    let l = call(&e, "GET", "/api/logs?level=error", None).await.json();
    assert_eq!(l["lines"].as_array().unwrap().len(), 1);
    assert_eq!(
        call(&e, "GET", "/api/logs?level=loud", None).await.status,
        400
    );
    assert_eq!(
        call(&e, "GET", "/api/logs?source=secrets", None)
            .await
            .status,
        400
    );
    // audit: earlier calls left rows; mutating ones carry their label
    call(&e, "POST", "/api/lessons", Some(json!({"text": "x"}))).await;
    let a = call(&e, "GET", "/api/audit?limit=10&verify=1", None)
        .await
        .json();
    assert_eq!(a["enabled"], true);
    assert!(!a["events"].as_array().unwrap().is_empty());
    assert!(a["verify"]["integrity"].is_string());
    let f = call(&e, "GET", "/api/audit?operation=lessons.create", None)
        .await
        .json();
    assert!(f["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|v| v["operation"] == "lessons.create"));
    assert_eq!(
        call(&e, "GET", "/api/audit?since=garbage", None)
            .await
            .status,
        400
    );
}

#[tokio::test]
async fn config_registry_lists_keys_and_set_validates_bounds_and_owner() {
    let e = env().await;
    let r = call(&e, "GET", "/api/config/registry", None).await;
    assert_eq!(r.status, 200);
    let j = r.json();
    let keys = j["keys"].as_array().unwrap();
    let mi = keys.iter().find(|k| k["key"] == "max_iterations").unwrap();
    assert_eq!(mi["type"], "integer");
    assert_eq!(mi["bounds"]["min"], 1.0);
    assert_eq!(mi["origin"], "default");
    let ap = keys.iter().find(|k| k["key"] == "approval_mode").unwrap();
    assert_eq!(ap["enum"], json!(["ask", "auto", "readonly"]));
    assert_eq!(ap["owner_only"], true);
    assert!(keys
        .iter()
        .all(|k| !k["key"].as_str().unwrap().starts_with("mcp_servers.")));
    // set
    let r = call(
        &e,
        "PUT",
        "/api/config",
        Some(json!({"key": "max_iterations", "value": 25})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["value"], 25);
    assert_eq!(r.json()["origin"], "user");
    assert!(std::fs::read_to_string(home_of(&e).join("config.toml"))
        .unwrap()
        .contains("max_iterations = 25"));
    let again = call(&e, "GET", "/api/config/registry", None).await.json();
    let mi = again["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["key"] == "max_iterations")
        .unwrap()
        .clone();
    assert_eq!(mi["value"], 25);
    assert_eq!(mi["origin"], "user");
    // bounds and type errors leave the file alone
    for (v, _) in [(json!(99999), ()), (json!("lots"), ()), (json!(0), ())] {
        let r = call(
            &e,
            "PUT",
            "/api/config",
            Some(json!({"key": "max_iterations", "value": v})),
        )
        .await;
        assert_eq!(r.status, 400, "{}", r.body);
        assert_eq!(r.json()["code"], "invalid_value");
    }
    assert_eq!(
        call(
            &e,
            "PUT",
            "/api/config",
            Some(json!({"key": "no.such.key", "value": 1}))
        )
        .await
        .status,
        400
    );
    assert_eq!(
        call(
            &e,
            "PUT",
            "/api/config",
            Some(json!({"key": "max_iterations"}))
        )
        .await
        .status,
        400
    );
    assert!(std::fs::read_to_string(home_of(&e).join("config.toml"))
        .unwrap()
        .contains("max_iterations = 25"));
    // local layer wins and null unsets
    let r = call(
        &e,
        "PUT",
        "/api/config",
        Some(json!({"key": "max_iterations", "value": 30, "local": true})),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["origin"], "local");
    let r = call(
        &e,
        "PUT",
        "/api/config",
        Some(json!({"key": "max_iterations", "value": null, "local": true})),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["value"], 25);
    // owner-only keys need the master token
    let r = session_call(
        &e,
        "PUT",
        "/api/config",
        Some(json!({"key": "approval_mode", "value": "auto"})),
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json()["code"], "owner_only");
    let r = session_call(
        &e,
        "PUT",
        "/api/config",
        Some(json!({"key": "max_iterations", "value": 31})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let ev = e.gw.sel.as_ref().unwrap().recent(200).unwrap();
    assert!(ev.iter().any(|v| v.operation == "config_set"));
}
