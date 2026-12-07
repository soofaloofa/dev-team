use super::session::Session;
use super::settings::Settings;
use super::ws::fake::{self, FakeBrowser};
use super::*;
use serde_json::json;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Page {
    url: String,
    redirect_to: Option<String>,
    active_secret: bool,
    secret_check: Option<Value>,
    focus_error: Option<&'static str>,
    ref_error: Option<&'static str>,
    targets: u32,
}

fn png() -> String {
    use base64::Engine as _;
    let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    b.extend_from_slice(&640u32.to_be_bytes());
    b.extend_from_slice(&480u32.to_be_bytes());
    base64::engine::general_purpose::STANDARD.encode(b)
}

async fn fx() -> (FakeBrowser, Arc<Mutex<Page>>) {
    let page = Arc::new(Mutex::new(Page {
        url: "about:blank".into(),
        ..Default::default()
    }));
    let p = page.clone();
    let b = fake::start(Arc::new(move |m, params, _s| {
        let mut pg = p.lock().unwrap();
        let ok = |v: Value| Ok((v, vec![]));
        match m {
            "Target.createTarget" => {
                pg.targets += 1;
                ok(json!({"targetId": format!("T{}", pg.targets)}))
            }
            "Target.attachToTarget" => ok(json!({"sessionId": format!("S{}", pg.targets)})),
            "Target.getTargetInfo" => ok(json!({"targetInfo": {"url": pg.url, "title": "Fake"}})),
            "Page.navigate" => {
                let u = params["url"].as_str().unwrap().to_string();
                pg.url = pg.redirect_to.clone().filter(|_| u != "about:blank").unwrap_or(u);
                Ok((
                    json!({"loaderId": "L1", "frameId": "F"}),
                    vec![("Page.loadEventFired".into(), json!({"timestamp": 1}))],
                ))
            }
            "Page.captureScreenshot" => ok(json!({"data": png()})),
            "Page.getLayoutMetrics" => ok(json!({"cssContentSize": {"width": 800, "height": 3000}})),
            "Runtime.evaluate" => {
                let e = params["expression"].as_str().unwrap_or("");
                let v = if e.contains("/*dt:info*/") {
                    json!({"url": pg.url, "title": "Fake <title>\u{1}"})
                } else if e.contains("/*dt:snapshot*/") {
                    json!({"url": pg.url, "title": "T", "outline": "- link \"Home\" [ref=e0] href=\"https://example.com/\"\n- textbox \"Email\" [ref=e1]", "refs": 2, "omitted": 0})
                } else if e.contains("/*dt:read*/") {
                    json!({"url": pg.url, "title": "T", "text": "hello page", "total": 10})
                } else if e.contains("/*dt:refbox*/") {
                    match pg.ref_error {
                        Some(er) => json!({"error": er}),
                        None => json!({"x": 10.0, "y": 20.0, "tag": "a", "secret": false}),
                    }
                } else if e.contains("/*dt:focus*/") {
                    match pg.focus_error {
                        Some(er) => json!({"error": er}),
                        None => json!({"ok": true}),
                    }
                } else if e.contains("/*dt:active*/") {
                    json!({"secret": pg.active_secret, "tag": "input", "editable": true})
                } else if e.contains("/*dt:secret*/") {
                    pg.secret_check.clone().unwrap_or(json!({"passwordBoxes": 0, "secretValues": 0, "unreadableFrames": 0}))
                } else if e.contains("/*dt:hastext*/") {
                    json!(false)
                } else if e.contains("/*dt:scroll*/") {
                    json!({"x": 0, "y": 600})
                } else {
                    Value::Null
                };
                ok(json!({"result": {"type": "object", "value": v}}))
            }
            _ => ok(json!({})),
        }
    }))
    .await;
    (b, page)
}

fn settings() -> Settings {
    Settings {
        local_origins: vec!["localhost:5173".into()],
        ..Settings::default()
    }
}

struct Env {
    b: FakeBrowser,
    page: Arc<Mutex<Page>>,
    s: Arc<Session>,
    dir: tempfile::TempDir,
}

async fn env_with(set: Settings) -> Env {
    let (b, page) = fx().await;
    let dir = tempfile::tempdir().unwrap();
    let s = Session::for_test(&b.ws_url(), dir.path(), set);
    Env { b, page, s, dir }
}
async fn env() -> Env {
    env_with(settings()).await
}
async fn run(e: &Env, v: Value) -> Result<String, String> {
    e.s.run(&v).await
}

#[tokio::test]
async fn navigate_then_snapshot_and_read() {
    let e = env().await;
    let r = run(
        &e,
        json!({"op": "navigate", "url": "https://example.com/a"}),
    )
    .await
    .unwrap();
    assert!(r.contains("Navigated to https://example.com/a"), "{r}");
    // Control characters from the page never reach the model.
    assert!(!r.contains('\u{1}'));
    assert_eq!(
        e.b.calls_of("Page.navigate")[0]["url"],
        "https://example.com/a"
    );
    // Tab was created lazily, only once, and Page.enable ran on its session.
    assert_eq!(e.b.calls_of("Target.createTarget").len(), 1);
    assert_eq!(e.b.calls_of("Page.enable").len(), 1);
    let s = run(&e, json!({"op": "snapshot"})).await.unwrap();
    assert!(
        s.contains("URL: https://example.com/a") && s.contains("[ref=e1]"),
        "{s}"
    );
    let t = run(&e, json!({"op": "read"})).await.unwrap();
    assert!(t.contains("hello page"));
}

#[tokio::test]
async fn refused_url_is_never_requested() {
    let e = env().await;
    for u in [
        "http://127.0.0.1:8080/",
        "http://169.254.169.254/latest",
        "file:///etc/passwd",
        "http://localhost:9999/",
        "http://2130706433/",
    ] {
        let r = run(&e, json!({"op": "navigate", "url": u}))
            .await
            .unwrap_err();
        assert!(r.starts_with("url_blocked:"), "{u}: {r}");
    }
    assert!(e.b.calls_of("Page.navigate").is_empty());
    assert!(e.b.calls_of("Target.createTarget").is_empty());
}

#[tokio::test]
async fn listed_local_origin_is_browsable() {
    let e = env().await;
    run(
        &e,
        json!({"op": "navigate", "url": "http://localhost:5173/app"}),
    )
    .await
    .unwrap();
    assert_eq!(
        e.b.calls_of("Page.navigate")[0]["url"],
        "http://localhost:5173/app"
    );
    // The gateway's own port is refused even when someone lists it.
    let e2 = env_with(Settings {
        local_origins: vec!["localhost:7878".into()],
        ..Settings::default()
    })
    .await;
    let r = run(
        &e2,
        json!({"op": "navigate", "url": "http://localhost:7878/"}),
    )
    .await
    .unwrap_err();
    assert!(r.starts_with("url_blocked:"));
}

#[tokio::test]
async fn redirect_to_private_address_is_caught_on_landing() {
    let e = env().await;
    e.page.lock().unwrap().redirect_to =
        Some("http://169.254.169.254/latest/meta-data?token=abc123".into());
    let r = run(&e, json!({"op": "navigate", "url": "https://example.com/"}))
        .await
        .unwrap_err();
    assert!(
        r.starts_with("url_blocked:") && r.contains("about:blank"),
        "{r}"
    );
    // Host only: the path and query (which may carry a token) are not echoed.
    assert!(!r.contains("abc123") && !r.contains("meta-data"), "{r}");
    let navs = e.b.calls_of("Page.navigate");
    assert_eq!(navs.last().unwrap()["url"], "about:blank");
    // Reading ops re-judge the page too: a script-driven redirect is caught before it is read.
    e.page.lock().unwrap().redirect_to = None;
    e.page.lock().unwrap().url = "http://10.0.0.1/admin".into();
    let r = run(&e, json!({"op": "snapshot"})).await.unwrap_err();
    assert!(r.starts_with("url_blocked:"));
}

#[tokio::test]
async fn click_by_ref_and_coordinates() {
    let e = env().await;
    run(&e, json!({"op": "navigate", "url": "https://example.com/"}))
        .await
        .unwrap();
    run(&e, json!({"op": "click", "ref": "e0"})).await.unwrap();
    let m = e.b.calls_of("Input.dispatchMouseEvent");
    let kinds: Vec<_> = m
        .iter()
        .map(|c| c["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["mouseMoved", "mousePressed", "mouseReleased"]);
    assert_eq!(m[1]["x"], 10.0);
    assert_eq!(m[1]["y"], 20.0);
    assert_eq!(m[1]["clickCount"], 1);
    run(&e, json!({"op": "click", "x": 5, "y": 6, "clicks": 2}))
        .await
        .unwrap();
    // A double click is two press/release pairs with a rising count.
    let m = e.b.calls_of("Input.dispatchMouseEvent");
    assert_eq!(m[4]["clickCount"], 1);
    assert_eq!(m[6]["clickCount"], 2);
    assert_eq!(m.len(), 8);
    e.page.lock().unwrap().ref_error = Some("stale_ref");
    let r = run(&e, json!({"op": "click", "ref": "e9"}))
        .await
        .unwrap_err();
    assert!(r.starts_with("stale_ref:"));
    let r = run(&e, json!({"op": "click"})).await.unwrap_err();
    assert!(r.starts_with("bad_args:"));
}

#[tokio::test]
async fn click_that_lands_on_a_refused_page_is_reset() {
    let e = env().await;
    run(&e, json!({"op": "navigate", "url": "https://example.com/"}))
        .await
        .unwrap();
    e.page.lock().unwrap().url = "http://192.168.0.1/".into();
    let r = run(&e, json!({"op": "click", "ref": "e0"}))
        .await
        .unwrap_err();
    assert!(r.starts_with("url_blocked:"), "{r}");
}

#[tokio::test]
async fn typing_never_enters_a_password_field() {
    let e = env().await;
    run(
        &e,
        json!({"op": "navigate", "url": "https://example.com/login"}),
    )
    .await
    .unwrap();
    // By ref: the focus script refuses a secret field.
    e.page.lock().unwrap().focus_error = Some("password_field");
    let r = run(&e, json!({"op": "type", "ref": "e1", "text": "hunter2"}))
        .await
        .unwrap_err();
    assert!(r.starts_with("password_field:"), "{r}");
    assert!(e.b.calls_of("Input.insertText").is_empty());
    // By focus: whatever holds focus is judged again, so a click that moved focus cannot smuggle.
    e.page.lock().unwrap().focus_error = None;
    e.page.lock().unwrap().active_secret = true;
    let r = run(&e, json!({"op": "type", "text": "hunter2"}))
        .await
        .unwrap_err();
    assert!(r.starts_with("password_field:"));
    let r = run(&e, json!({"op": "press_key", "key": "a"}))
        .await
        .unwrap_err();
    assert!(r.starts_with("password_field:"));
    assert!(e.b.calls_of("Input.insertText").is_empty());
    // Ordinary field: text inserted, Enter submitted on request.
    e.page.lock().unwrap().active_secret = false;
    let r = run(
        &e,
        json!({"op": "type", "ref": "e1", "text": "me@example.com", "submit": true}),
    )
    .await
    .unwrap();
    assert!(r.contains("14 characters") && r.contains("Enter"), "{r}");
    assert_eq!(
        e.b.calls_of("Input.insertText")[0]["text"],
        "me@example.com"
    );
    let keys = e.b.calls_of("Input.dispatchKeyEvent");
    assert_eq!(keys[0]["key"], "Enter");
    assert_eq!(keys[0]["text"], "\r");
    assert_eq!(keys[1]["type"], "keyUp");
}

#[tokio::test]
async fn press_key_rules() {
    let e = env().await;
    run(&e, json!({"op": "navigate", "url": "https://example.com/"}))
        .await
        .unwrap();
    run(&e, json!({"op": "press_key", "key": "Tab"}))
        .await
        .unwrap();
    assert_eq!(
        e.b.calls_of("Input.dispatchKeyEvent")[0]["type"],
        "rawKeyDown"
    );
    assert!(run(&e, json!({"op": "press_key", "key": "F13"}))
        .await
        .unwrap_err()
        .starts_with("bad_key:"));
    assert!(run(
        &e,
        json!({"op": "press_key", "key": "a", "modifiers": ["Control"]})
    )
    .await
    .is_err());
    // A navigation key in a secret field is fine; a chord is not.
    e.page.lock().unwrap().active_secret = true;
    run(&e, json!({"op": "press_key", "key": "Tab"}))
        .await
        .unwrap();
    let r = run(
        &e,
        json!({"op": "press_key", "key": "a", "modifiers": ["Meta"]}),
    )
    .await
    .unwrap_err();
    assert!(r.starts_with("password_field:"));
}

#[tokio::test]
async fn screenshot_saves_file_and_returns_image_marker() {
    let e = env().await;
    run(&e, json!({"op": "navigate", "url": "https://example.com/"}))
        .await
        .unwrap();
    let r = run(&e, json!({"op": "screenshot"})).await.unwrap();
    assert!(r.contains("640x480"), "{r}");
    let (text, imgs) = crate::computer_use::split_images(&r);
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0].0, "png");
    assert!(!imgs[0].1.is_empty());
    let path = e.s.last_shot().await.expect("saved path");
    assert!(path.starts_with(e.dir.path()) && text.contains(&path.display().to_string()));
    assert!(std::fs::metadata(&path).unwrap().len() >= 24);
    // The backend turns the marker into a Converse image block.
    let blk = crate::backend::bedrock::block_to_json(&crate::types::Block::ToolResult {
        tool_use_id: "t".into(),
        content: r.clone(),
        is_error: false,
    })
    .unwrap();
    assert_eq!(blk["toolResult"]["content"][1]["image"]["format"], "png");
    // Full page asks for a clip bounded to the layout.
    run(&e, json!({"op": "screenshot", "full_page": true}))
        .await
        .unwrap();
    let cap = e.b.calls_of("Page.captureScreenshot");
    assert_eq!(cap[1]["clip"]["height"], 3000.0);
    assert_eq!(cap[1]["captureBeyondViewport"], true);
}

#[tokio::test]
async fn screenshot_refused_when_secrets_may_be_in_frame() {
    let e = env().await;
    run(
        &e,
        json!({"op": "navigate", "url": "https://example.com/login"}),
    )
    .await
    .unwrap();
    for (check, code) in [
        (
            json!({"passwordBoxes": 1, "secretValues": 0, "unreadableFrames": 0}),
            "secret_field_on_page",
        ),
        (
            json!({"passwordBoxes": 0, "secretValues": 2, "unreadableFrames": 0}),
            "secret_value_on_page",
        ),
        (
            json!({"passwordBoxes": 0, "secretValues": 0, "unreadableFrames": 1}),
            "unreadable_frame_on_page",
        ),
    ] {
        e.page.lock().unwrap().secret_check = Some(check);
        let r = run(&e, json!({"op": "screenshot"})).await.unwrap_err();
        assert!(r.starts_with(code), "{r}");
    }
    assert!(e.b.calls_of("Page.captureScreenshot").is_empty());
    assert_eq!(std::fs::read_dir(e.dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn tabs_new_list_switch_close_and_limit() {
    let e = env_with(Settings {
        max_tabs: 2,
        ..settings()
    })
    .await;
    // A refused URL never creates a tab.
    let r = run(
        &e,
        json!({"op": "tabs", "action": "new", "url": "http://127.0.0.1/"}),
    )
    .await
    .unwrap_err();
    assert!(r.starts_with("url_blocked:"));
    assert!(e.b.calls_of("Target.createTarget").is_empty());
    run(
        &e,
        json!({"op": "tabs", "action": "new", "url": "https://example.com/"}),
    )
    .await
    .unwrap();
    run(&e, json!({"op": "tabs", "action": "new"}))
        .await
        .unwrap();
    let r = run(&e, json!({"op": "tabs", "action": "new"}))
        .await
        .unwrap_err();
    assert!(r.starts_with("tab_limit:"));
    let l = run(&e, json!({"op": "tabs"})).await.unwrap();
    let rows: Vec<Value> = serde_json::from_str(&l).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["active"], true);
    run(&e, json!({"op": "tabs", "action": "switch", "index": 0}))
        .await
        .unwrap();
    assert_eq!(e.b.calls_of("Target.activateTarget")[0]["targetId"], "T1");
    run(&e, json!({"op": "tabs", "action": "close", "index": 1}))
        .await
        .unwrap();
    assert_eq!(e.b.calls_of("Target.closeTarget")[0]["targetId"], "T2");
    assert!(
        run(&e, json!({"op": "tabs", "action": "switch", "index": 5}))
            .await
            .unwrap_err()
            .starts_with("bad_tab:")
    );
    // Only our own tabs are ever listed or closed: Target.getTargets is never used.
    assert!(e.b.calls_of("Target.getTargets").is_empty());
    e.s.close().await;
    assert_eq!(e.b.calls_of("Target.closeTarget").len(), 2);
}

#[tokio::test]
async fn run_budget_and_bad_ops() {
    let e = env_with(Settings {
        max_ops: 2,
        ..settings()
    })
    .await;
    assert!(run(&e, json!({"op": "nope"}))
        .await
        .unwrap_err()
        .starts_with("bad_op:"));
    assert!(run(&e, json!({}))
        .await
        .unwrap_err()
        .starts_with("bad_args:"));
    assert!(run(&e, json!({"op": "navigate"}))
        .await
        .unwrap_err()
        .starts_with("bad_url:"));
    let r = run(&e, json!({"op": "snapshot"})).await.unwrap_err();
    assert!(r.starts_with("run_budget:"), "{r}");
}

#[tokio::test]
async fn back_navigates_history_through_the_gate() {
    let e = env().await;
    // The fake answers getNavigationHistory with a fixed list via a second fake.
    let b = fake::start(Arc::new(|m, _p, _s| match m {
        "Target.createTarget" => Ok((json!({"targetId": "T1"}), vec![])),
        "Target.attachToTarget" => Ok((json!({"sessionId": "S1"}), vec![])),
        "Page.getNavigationHistory" => Ok((
            json!({"currentIndex": 1, "entries": [{"id": 7, "url": "http://10.0.0.1/"}, {"id": 8, "url": "https://example.com/"}]}),
            vec![],
        )),
        _ => Ok((json!({}), vec![])),
    }))
    .await;
    let s = Session::for_test(&b.ws_url(), e.dir.path(), settings());
    let r = s.run(&json!({"op": "back"})).await.unwrap_err();
    assert!(r.starts_with("url_blocked:"), "{r}");
    assert!(b.calls_of("Page.navigateToHistoryEntry").is_empty());
}

#[tokio::test]
async fn tool_wraps_session_and_reports_errors() {
    let e = env().await;
    let t = BrowserTool {
        session: e.s.clone(),
    };
    assert_eq!(t.spec().name, "browser");
    let ok = t
        .call(json!({"op": "navigate", "url": "https://example.com/"}))
        .await;
    assert!(!ok.is_error);
    let bad = t
        .call(json!({"op": "navigate", "url": "http://127.0.0.1/"}))
        .await;
    assert!(bad.is_error && bad.content.starts_with("url_blocked:"));
    assert!(!t.read_only() && !t.requires_approval());
}

#[tokio::test]
async fn unreachable_browser_reports_unavailable() {
    let d = tempfile::tempdir().unwrap();
    let s = Session::for_test("ws://127.0.0.1:1/x", d.path(), settings());
    let r = s.run(&json!({"op": "snapshot"})).await.unwrap_err();
    assert!(r.starts_with("browser_unavailable:"), "{r}");
}

#[test]
fn enabled_follows_settings() {
    let off = Settings {
        enabled: Some(false),
        cdp_url: Some("ws://x".into()),
        ..Settings::default()
    };
    assert!(!enabled(&off));
    let on = Settings {
        enabled: Some(true),
        ..Settings::default()
    };
    assert!(enabled(&on));
    let cdp = Settings {
        cdp_url: Some("http://127.0.0.1:9222".into()),
        ..Settings::default()
    };
    assert!(enabled(&cdp));
    let none = Settings {
        chrome: Some("/no/such/chrome".into()),
        ..Settings::default()
    };
    assert!(!enabled(&none));
}

#[test]
fn spec_is_valid_and_lists_every_op() {
    let s = spec();
    let ops: Vec<&str> = s.input_schema["properties"]["op"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for o in [
        "navigate",
        "snapshot",
        "click",
        "type",
        "screenshot",
        "tabs",
    ] {
        assert!(ops.contains(&o), "{o}");
    }
    assert_eq!(s.input_schema["required"], json!(["op"]));
}

#[tokio::test]
async fn paused_requests_to_private_addresses_are_failed_before_sending() {
    let e = env().await;
    let b = fake::start(Arc::new(|m, _p, _s| match m {
        "Target.createTarget" => Ok((json!({"targetId": "T1"}), vec![])),
        "Target.attachToTarget" => Ok((json!({"sessionId": "S1"}), vec![])),
        "Fetch.enable" => Ok((
            json!({}),
            vec![
                (
                    "Fetch.requestPaused".into(),
                    json!({"requestId": "bad", "request": {"url": "http://169.254.169.254/latest"}}),
                ),
                (
                    "Fetch.requestPaused".into(),
                    json!({"requestId": "good", "request": {"url": "https://example.com/x.png"}}),
                ),
            ],
        )),
        _ => Ok((json!({}), vec![])),
    }))
    .await;
    let s = Session::for_test(&b.ws_url(), e.dir.path(), settings());
    let _ = s.run(&json!({"op": "tabs", "action": "list"})).await;
    let _ = s.run(&json!({"op": "tabs", "action": "new"})).await;
    for _ in 0..50 {
        if !b.calls_of("Fetch.failRequest").is_empty()
            && !b.calls_of("Fetch.continueRequest").is_empty()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let f = b.calls_of("Fetch.failRequest");
    assert_eq!(f.len(), 1, "{:?}", b.methods());
    assert_eq!(f[0]["requestId"], "bad");
    let c = b.calls_of("Fetch.continueRequest");
    assert_eq!(c.len(), 1);
    assert_eq!(c[0]["requestId"], "good");
}
