//! The wider ops against a scripted fake browser: dialogs, console, hover/drag, fill,
//! select_option, upload, waits, the gated `cdp` op, screenshot options, the change report and
//! per-session isolation.
use super::session::Session;
use super::settings::Settings;
use super::ws::fake::{self, FakeBrowser};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Script {
    /// `/*dt:name*/` -> queued answers; the last one repeats.
    answers: HashMap<String, Vec<Value>>,
    /// Events to emit (method, params) after the next call of a method.
    events: HashMap<String, Vec<(String, Value)>>,
    targets: u32,
    url: String,
}

struct Env {
    b: FakeBrowser,
    sc: Arc<Mutex<Script>>,
    s: Arc<Session>,
    dir: tempfile::TempDir,
}

fn png() -> String {
    use base64::Engine as _;
    let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    b.extend_from_slice(&640u32.to_be_bytes());
    b.extend_from_slice(&480u32.to_be_bytes());
    base64::engine::general_purpose::STANDARD.encode(b)
}

async fn env_with(set: Settings) -> Env {
    let sc = Arc::new(Mutex::new(Script {
        url: "https://example.com/".into(),
        ..Default::default()
    }));
    let p = sc.clone();
    let b = fake::start(Arc::new(move |m, params, _s| {
        let mut sc = p.lock().unwrap();
        let evs = sc.events.remove(m).unwrap_or_default();
        let ok = |v: Value| Ok((v, evs.clone()));
        match m {
            "Target.createBrowserContext" => ok(json!({"browserContextId": "CTX1"})),
            "Target.createTarget" => {
                sc.targets += 1;
                ok(json!({"targetId": format!("T{}", sc.targets)}))
            }
            "Target.attachToTarget" => ok(json!({"sessionId": format!("S{}", sc.targets)})),
            "Page.navigate" => Ok((
                json!({"loaderId": "L1"}),
                vec![("Page.loadEventFired".into(), json!({"timestamp": 1}))],
            )),
            "Page.captureScreenshot" => ok(json!({"data": png()})),
            "Page.getLayoutMetrics" => ok(json!({
                "cssContentSize": {"width": 800, "height": 3000},
                "cssVisualViewport": {"pageX": 0, "pageY": 100, "clientWidth": 1000, "clientHeight": 500}
            })),
            "Runtime.evaluate" => {
                let e = params["expression"].as_str().unwrap_or("");
                let tag = e
                    .split("/*dt:")
                    .nth(1)
                    .and_then(|r| r.split("*/").next())
                    .unwrap_or("")
                    .to_string();
                if let Some(q) = sc.answers.get_mut(&tag) {
                    let v = if q.len() > 1 { q.remove(0) } else { q[0].clone() };
                    return ok(json!({"result": {"type": "object", "value": v, "objectId": "OBJ1"}}));
                }
                let v = match tag.as_str() {
                    "info" => json!({"url": sc.url, "title": "T"}),
                    "active" => json!({"secret": false, "tag": "input", "editable": true}),
                    "secret" => json!({"passwordBoxes": 0, "secretValues": 0, "unreadableFrames": 0}),
                    "refbox" => json!({"x": 10.0, "y": 20.0, "tag": "a", "secret": false}),
                    "focus" => json!({"ok": true}),
                    _ => Value::Null,
                };
                ok(json!({"result": {"type": "object", "value": v, "objectId": "OBJ1"}}))
            }
            _ => ok(json!({})),
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let s = Session::for_test(&b.ws_url(), dir.path(), set);
    Env { b, sc, s, dir }
}

fn settings() -> Settings {
    Settings::default()
}

async fn env() -> Env {
    env_with(settings()).await
}

async fn run(e: &Env, v: Value) -> Result<String, String> {
    e.s.run(&v).await
}

fn answer(e: &Env, tag: &str, v: Vec<Value>) {
    e.sc.lock().unwrap().answers.insert(tag.into(), v);
}

fn on_event(e: &Env, after: &str, method: &str, params: Value) {
    e.sc.lock()
        .unwrap()
        .events
        .entry(after.into())
        .or_default()
        .push((method.into(), params));
}

async fn nav(e: &Env) {
    run(e, json!({"op": "navigate", "url": "https://example.com/"}))
        .await
        .unwrap();
}

#[tokio::test]
async fn hover_moves_the_mouse_without_pressing() {
    let e = env().await;
    nav(&e).await;
    let r = run(&e, json!({"op": "hover", "ref": "e0"})).await.unwrap();
    assert!(r.starts_with("Hovered ref e0"), "{r}");
    let kinds: Vec<String> =
        e.b.calls_of("Input.dispatchMouseEvent")
            .iter()
            .map(|c| c["type"].as_str().unwrap().to_string())
            .collect();
    assert_eq!(kinds, ["mouseMoved"]);
    let r = run(&e, json!({"op": "hover"})).await.unwrap_err();
    assert!(r.starts_with("bad_args:"), "{r}");
}

#[tokio::test]
async fn drag_presses_steps_and_releases_between_two_points() {
    let e = env().await;
    nav(&e).await;
    let r = run(
        &e,
        json!({"op": "drag", "x": 10, "y": 10, "to_x": 90, "to_y": 50}),
    )
    .await
    .unwrap();
    assert!(r.starts_with("Dragged (10, 10) to (90, 50)"), "{r}");
    let m = e.b.calls_of("Input.dispatchMouseEvent");
    assert_eq!(m.first().unwrap()["type"], "mouseMoved");
    assert_eq!(m[1]["type"], "mousePressed");
    assert_eq!(m.last().unwrap()["type"], "mouseReleased");
    assert_eq!(
        (
            m.last().unwrap()["x"].clone(),
            m.last().unwrap()["y"].clone()
        ),
        (json!(90.0), json!(50.0))
    );
    // Moves in between carry the held button.
    assert!(m[2..m.len() - 1]
        .iter()
        .all(|c| c["type"] == "mouseMoved" && c["buttons"] == 1));
    // `args` nesting is accepted too, and the to-point is required.
    let r = run(&e, json!({"op": "drag", "args": {"x": 1, "y": 2}}))
        .await
        .unwrap_err();
    assert!(r.starts_with("bad_args:"), "{r}");
}

#[tokio::test]
async fn fill_sends_one_key_per_character_then_fires_events() {
    let e = env().await;
    nav(&e).await;
    let r = run(&e, json!({"op": "fill", "ref": "e1", "text": "héy"}))
        .await
        .unwrap();
    assert!(r.starts_with("Filled 3 characters into e1"), "{r}");
    let keys = e.b.calls_of("Input.dispatchKeyEvent");
    // Backspace (clear) down/up, then 3 chars down/up.
    assert_eq!(keys.len(), 2 + 6);
    let typed: Vec<&str> = keys
        .iter()
        .filter(|k| k["type"] == "keyDown" && k["text"].is_string())
        .map(|k| k["text"].as_str().unwrap())
        .collect();
    assert_eq!(typed, ["h", "é", "y"]);
    // No insertText shortcut was used.
    assert!(e.b.calls_of("Input.insertText").is_empty());
    // Refused where `type` is.
    e.sc.lock().unwrap().answers.insert(
        "active".into(),
        vec![json!({"secret": true, "tag": "input", "editable": true})],
    );
    let r = run(&e, json!({"op": "fill", "ref": "e1", "text": "x"}))
        .await
        .unwrap_err();
    assert!(r.starts_with("password_field:"), "{r}");
    let r = run(
        &e,
        json!({"op": "fill", "ref": "e1", "text": "x".repeat(1001)}),
    )
    .await
    .unwrap_err();
    assert!(r.starts_with("bad_args:"), "{r}");
}

#[tokio::test]
async fn select_option_reports_choice_and_errors() {
    let e = env().await;
    nav(&e).await;
    answer(&e, "select", vec![json!({"selected": ["Blue"]})]);
    let r = run(
        &e,
        json!({"op": "select_option", "ref": "e2", "values": ["b"]}),
    )
    .await
    .unwrap();
    assert_eq!(r, "Selected Blue in e2");
    answer(
        &e,
        "select",
        vec![json!({"error": "no_such_option", "option": "zz"})],
    );
    let r = run(
        &e,
        json!({"op": "select_option", "ref": "e2", "value": "zz"}),
    )
    .await
    .unwrap_err();
    assert!(r.starts_with("no_such_option:") && r.contains("zz"), "{r}");
    answer(&e, "select", vec![json!({"error": "not_a_select"})]);
    assert!(run(
        &e,
        json!({"op": "select_option", "ref": "e2", "values": ["a"]})
    )
    .await
    .unwrap_err()
    .starts_with("not_a_select:"));
    assert!(run(&e, json!({"op": "select_option", "ref": "e2"}))
        .await
        .unwrap_err()
        .starts_with("bad_args:"));
}

#[tokio::test]
async fn upload_sets_files_on_the_node_and_refuses_bad_paths() {
    let e = env().await;
    nav(&e).await;
    let f = e.dir.path().join("a.txt");
    std::fs::write(&f, "hello").unwrap();
    answer(
        &e,
        "filecheck",
        vec![json!({"multiple": false, "directory": false})],
    );
    let r = run(
        &e,
        json!({"op": "upload", "ref": "e3", "path": f.to_string_lossy()}),
    )
    .await
    .unwrap();
    assert!(r.starts_with("Uploaded 1 file(s) into e3: a.txt"), "{r}");
    let set = e.b.calls_of("DOM.setFileInputFiles");
    assert_eq!(set[0]["objectId"], "OBJ1");
    assert_eq!(set[0]["files"][0], f.to_string_lossy().as_ref());
    // Relative paths, missing files and a folder into a plain field are refused.
    for (path, code) in [
        (json!("rel.txt"), "bad_args:"),
        (
            json!(e.dir.path().join("nope").to_string_lossy()),
            "not_found:",
        ),
        (json!(e.dir.path().to_string_lossy()), "not_a_folder_field:"),
    ] {
        let r = run(&e, json!({"op": "upload", "ref": "e3", "path": path}))
            .await
            .unwrap_err();
        assert!(r.starts_with(code), "{path}: {r}");
    }
    // Two files into a single-file field.
    let g = e.dir.path().join("b.txt");
    std::fs::write(&g, "x").unwrap();
    let r = run(
        &e,
        json!({"op": "upload", "ref": "e3", "path": [f.to_string_lossy(), g.to_string_lossy()]}),
    )
    .await
    .unwrap_err();
    assert!(r.starts_with("not_multiple:"), "{r}");
    // A glob into a multiple field; a symlink is skipped.
    answer(
        &e,
        "filecheck",
        vec![json!({"multiple": true, "directory": false})],
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(&f, e.dir.path().join("link.txt")).unwrap();
    let r = run(
        &e,
        json!({"op": "upload", "ref": "e3", "path": e.dir.path().join("*.txt").to_string_lossy()}),
    )
    .await
    .unwrap();
    assert!(r.contains("Uploaded 2 file(s)"), "{r}");
    // Not a file field.
    answer(&e, "filecheck", vec![json!({"error": "not_file_input"})]);
    assert!(run(
        &e,
        json!({"op": "upload", "ref": "e3", "path": f.to_string_lossy()})
    )
    .await
    .unwrap_err()
    .starts_with("not_file_input:"));
}

#[tokio::test]
async fn upload_refuses_protected_locations() {
    let e = env().await;
    nav(&e).await;
    answer(
        &e,
        "filecheck",
        vec![json!({"multiple": false, "directory": false})],
    );
    if let Some(h) = dirs::home_dir() {
        let p = h.join(".ssh/id_rsa");
        let r = run(
            &e,
            json!({"op": "upload", "ref": "e3", "path": p.to_string_lossy()}),
        )
        .await
        .unwrap_err();
        assert!(r.starts_with("protected_path:"), "{r}");
    }
}

#[tokio::test]
async fn a_dialog_blocks_other_ops_until_answered() {
    let e = env().await;
    nav(&e).await;
    on_event(
        &e,
        "Input.dispatchMouseEvent",
        "Page.javascriptDialogOpening",
        json!({"type": "confirm", "message": "Delete it?", "url": "https://example.com/"}),
    );
    let r = run(&e, json!({"op": "click", "ref": "e0"})).await.unwrap();
    assert!(
        r.contains("confirm dialog opened") && r.contains("Delete it?"),
        "{r}"
    );
    let r = run(&e, json!({"op": "snapshot"})).await.unwrap_err();
    assert!(
        r.starts_with("dialog_open:") && r.contains("Delete it?"),
        "{r}"
    );
    let r = run(&e, json!({"op": "dialog"})).await.unwrap();
    assert!(
        r.contains("Open confirm dialog") && r.contains("Delete it?"),
        "{r}"
    );
    let r = run(
        &e,
        json!({"op": "dialog", "action": "accept", "text": "yes"}),
    )
    .await
    .unwrap();
    assert!(r.starts_with("Accepted the confirm dialog"), "{r}");
    let h = e.b.calls_of("Page.handleJavaScriptDialog");
    assert_eq!(h[0], json!({"accept": true, "promptText": "yes"}));
    run(&e, json!({"op": "snapshot"})).await.unwrap();
    assert_eq!(
        run(&e, json!({"op": "dialog"})).await.unwrap(),
        "No JavaScript dialog is open"
    );
    // Dismiss path and an unknown action.
    on_event(
        &e,
        "Input.dispatchMouseEvent",
        "Page.javascriptDialogOpening",
        json!({"type": "alert", "message": "hi"}),
    );
    run(&e, json!({"op": "click", "ref": "e0"})).await.unwrap();
    assert!(run(&e, json!({"op": "dialog", "action": "maybe"}))
        .await
        .unwrap_err()
        .starts_with("bad_args:"));
    run(&e, json!({"op": "dialog", "action": "dismiss"}))
        .await
        .unwrap();
    assert_eq!(
        e.b.calls_of("Page.handleJavaScriptDialog")[1],
        json!({"accept": false})
    );
}

#[tokio::test]
async fn console_returns_recent_lines_redacted_and_bounded() {
    let e = env().await;
    nav(&e).await;
    assert_eq!(
        run(&e, json!({"op": "console"})).await.unwrap(),
        "The console is empty"
    );
    on_event(
        &e,
        "Runtime.evaluate",
        "Runtime.consoleAPICalled",
        json!({"type": "warning", "args": [{"type": "string", "value": "slow"}, {"type": "number", "value": 3.0}]}),
    );
    on_event(
        &e,
        "Runtime.evaluate",
        "Runtime.exceptionThrown",
        json!({"exceptionDetails": {"text": "Uncaught", "exception": {"description": "TypeError: x is undefined"}}}),
    );
    run(&e, json!({"op": "read"})).await.unwrap();
    // Events race the reply by a hair: give the listener a moment.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let r = run(&e, json!({"op": "console", "limit": 5})).await.unwrap();
    assert!(
        r.contains("[warning] slow 3") && r.contains("[exception] TypeError: x is undefined"),
        "{r}"
    );
    assert!(
        r.find("slow").unwrap() < r.find("TypeError").unwrap(),
        "oldest first: {r}"
    );
    let one = run(&e, json!({"op": "console", "limit": 1})).await.unwrap();
    assert!(one.contains("TypeError") && !one.contains("slow"), "{one}");
}

#[test]
fn cdp_refusals() {
    use super::session::ops_for_tests::cdp_refusal;
    for m in [
        "Target.createTarget",
        "Fetch.enable",
        "Browser.close",
        "Network.getAllCookies",
        "Page.navigate",
    ] {
        assert!(cdp_refusal(m).is_some(), "{m}");
    }
    assert!(cdp_refusal("Page.getLayoutMetrics").is_none());
    assert!(cdp_refusal("DOM.getDocument").is_none());
}

#[tokio::test]
async fn cdp_op_runs_one_command_on_the_current_tab() {
    let e = env().await;
    nav(&e).await;
    let r = run(&e, json!({"op": "cdp", "method": "Page.getLayoutMetrics"}))
        .await
        .unwrap();
    assert!(r.contains("cssContentSize"), "{r}");
    for (v, code) in [
        (
            json!({"op": "cdp", "method": "Target.closeTarget"}),
            "cdp_refused:",
        ),
        (
            json!({"op": "cdp", "method": "DOM.x", "params": {"sessionId": "S9"}}),
            "cdp_refused:",
        ),
        (
            json!({"op": "cdp", "method": "DOM.x", "params": {"targetId": "TZ"}}),
            "cdp_refused:",
        ),
        (json!({"op": "cdp"}), "bad_args:"),
        (
            json!({"op": "cdp", "method": "DOM.x", "params": [1]}),
            "bad_args:",
        ),
    ] {
        let r = run(&e, v.clone()).await.unwrap_err();
        assert!(r.starts_with(code), "{v}: {r}");
    }
}

#[tokio::test]
async fn the_tool_asks_for_cdp_every_time_and_only_for_cdp() {
    use crate::tools::builtin::ExtraTool;
    let e = env().await;
    let t = super::BrowserTool {
        session: e.s.clone(),
    };
    assert!(t.always_ask(&json!({"op": "cdp", "method": "X.y"})));
    assert!(t.always_ask(&json!({"args": {"op": "cdp"}})));
    assert!(!t.always_ask(&json!({"op": "click"})));
    // The schema lists the new ops.
    let spec = t.spec();
    let ops: Vec<&str> = spec.input_schema["properties"]["op"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for o in [
        "drag",
        "hover",
        "fill",
        "select_option",
        "upload",
        "dialog",
        "console",
        "cdp",
        "wait_for_element",
        "wait_for_network_idle",
    ] {
        assert!(ops.contains(&o), "{o}");
    }
}

#[tokio::test]
async fn wait_for_variants() {
    let e = env().await;
    nav(&e).await;
    // text gone: first present, then gone.
    answer(&e, "hastext", vec![json!(true), json!(false)]);
    let r = run(&e, json!({"op": "wait_for", "textGone": "Loading"}))
        .await
        .unwrap();
    assert_eq!(r, "`Loading` is gone");
    // load: loading then complete.
    answer(
        &e,
        "loadstate",
        vec![
            json!({"ready": "loading", "n": 1}),
            json!({"ready": "complete", "n": 1}),
        ],
    );
    assert_eq!(
        run(&e, json!({"op": "wait_for", "load": true}))
            .await
            .unwrap(),
        "The page finished loading"
    );
    assert!(run(&e, json!({"op": "wait_for", "time": 0.05}))
        .await
        .unwrap()
        .starts_with("Waited"));
    assert!(run(&e, json!({"op": "wait_for"}))
        .await
        .unwrap_err()
        .starts_with("bad_args:"));
    // timeout path.
    answer(&e, "hastext", vec![json!(false)]);
    let r = run(
        &e,
        json!({"op": "wait_for", "text": "Never", "timeout_ms": 250}),
    )
    .await
    .unwrap_err();
    assert!(r.starts_with("timeout:"), "{r}");
    // element appears.
    answer(&e, "elementwait", vec![json!(false), json!(true)]);
    let r = run(
        &e,
        json!({"op": "wait_for_element", "selector": "#ok", "visible": true}),
    )
    .await
    .unwrap();
    assert_eq!(r, "`#ok` is visible");
    assert!(run(&e, json!({"op": "wait_for_element"}))
        .await
        .unwrap_err()
        .starts_with("bad_args:"));
    answer(&e, "elementwait", vec![json!(false)]);
    let r = run(
        &e,
        json!({"op": "wait_for_element", "selector": ".x", "timeout": 0.3}),
    )
    .await
    .unwrap_err();
    assert!(r.starts_with("timeout:"), "{r}");
}

#[tokio::test]
async fn wait_for_network_idle_needs_a_quiet_complete_page() {
    let e = env().await;
    nav(&e).await;
    answer(
        &e,
        "loadstate",
        vec![
            json!({"ready": "complete", "n": 1}),
            json!({"ready": "complete", "n": 4}),
            json!({"ready": "complete", "n": 4}),
        ],
    );
    let r = run(
        &e,
        json!({"op": "wait_for_network_idle", "idle_ms": 100, "timeout": 5}),
    )
    .await
    .unwrap();
    assert!(r.starts_with("The network is idle"), "{r}");
    // A page that keeps requesting never goes idle.
    let counter = Arc::new(Mutex::new(0u64));
    let mut seq = vec![];
    for i in 0..200 {
        seq.push(json!({"ready": "complete", "n": i}));
    }
    answer(&e, "loadstate", seq);
    drop(counter);
    let r = run(
        &e,
        json!({"op": "wait_for_network_idle", "idle_ms": 1000, "timeout": 0.4}),
    )
    .await
    .unwrap_err();
    assert!(r.starts_with("timeout:"), "{r}");
}

#[tokio::test]
async fn screenshot_options_clip_scale_and_inline() {
    let e = env().await;
    nav(&e).await;
    // Region: magnified 4x (small box), offset by the scroll position.
    let r = run(&e, json!({"op": "screenshot", "region": [10, 20, 100, 50]}))
        .await
        .unwrap();
    assert!(
        r.contains("Screenshot saved to") && r.contains("IMG"),
        "{r}"
    );
    let c = e.b.calls_of("Page.captureScreenshot");
    let clip = &c[0]["clip"];
    assert_eq!(
        (clip["x"].clone(), clip["y"].clone()),
        (json!(10.0), json!(120.0))
    );
    assert_eq!(clip["scale"], 4.0);
    // Region with max_dim: 100px box fitted to 200px -> 2x.
    run(
        &e,
        json!({"op": "screenshot", "region": [0, 0, 100, 50], "max_dim": 200}),
    )
    .await
    .unwrap();
    assert_eq!(
        e.b.calls_of("Page.captureScreenshot")[1]["clip"]["scale"],
        2.0
    );
    // Element: clip from its box in page coordinates.
    answer(
        &e,
        "refrect",
        vec![json!({"x": 5.0, "y": 600.0, "w": 200.0, "h": 100.0})],
    );
    run(&e, json!({"op": "screenshot", "ref": "e4"}))
        .await
        .unwrap();
    let clip = e.b.calls_of("Page.captureScreenshot")[2]["clip"].clone();
    assert_eq!(
        (clip["x"].clone(), clip["y"].clone(), clip["width"].clone()),
        (json!(5.0), json!(600.0), json!(200.0))
    );
    // max_dim reduces the visible viewport (1000x500 -> longest 1000 to 500 = 0.5).
    run(&e, json!({"op": "screenshot", "max_dim": 500}))
        .await
        .unwrap();
    assert_eq!(
        e.b.calls_of("Page.captureScreenshot")[3]["clip"]["scale"],
        0.5
    );
    // Full page honours max_dim too (3000 -> 1500).
    run(
        &e,
        json!({"op": "screenshot", "full": true, "max_dim": 1500}),
    )
    .await
    .unwrap();
    assert_eq!(
        e.b.calls_of("Page.captureScreenshot")[4]["clip"]["scale"],
        0.5
    );
    // inline:false keeps the picture out of the result but still saves it.
    let r = run(&e, json!({"op": "screenshot", "inline": false}))
        .await
        .unwrap();
    assert!(
        r.contains("Screenshot saved to") && !r.contains('\u{1f}'),
        "{r:?}"
    );
}

#[tokio::test]
async fn bad_screenshot_options_warn_instead_of_failing() {
    let e = env().await;
    nav(&e).await;
    let r = run(
        &e,
        json!({"op": "screenshot", "max_dim": 10, "region": [1, 2, 0, 5], "ref": "nope", "full": "yes"}),
    )
    .await
    .unwrap();
    for w in [
        "`max_dim` ignored",
        "`region` ignored",
        "`ref` ignored",
        "`full` ignored",
    ] {
        assert!(r.contains(w), "{w}: {r}");
    }
    assert!(e.b.calls_of("Page.captureScreenshot")[0]
        .get("clip")
        .is_none());
    // More than one of full/ref/region: all are dropped with one warning.
    let r = run(
        &e,
        json!({"op": "screenshot", "full": true, "region": [0, 0, 10, 10]}),
    )
    .await
    .unwrap();
    assert!(r.contains("`full`, `region` ignored: give only one"), "{r}");
    assert!(e.b.calls_of("Page.captureScreenshot")[1]
        .get("clip")
        .is_none());
}

fn census(over: Value) -> Value {
    let mut base = json!({"url": "https://shop.example/cart?s=1", "title": "Cart",
        "controls": ["button|Pay", "textbox|Coupon"], "dialogs": [], "alerts": [], "invalid": [], "truncated": false});
    for (k, v) in over.as_object().unwrap() {
        base[k] = v.clone();
    }
    base
}

#[tokio::test]
async fn report_changes_is_off_by_default_and_on_by_setting() {
    // Off: no glance, no `changes`.
    let e = env().await;
    nav(&e).await;
    let r = run(&e, json!({"op": "click", "ref": "e0"})).await.unwrap();
    assert!(!r.contains("changes:"), "{r}");

    let e = env_with(Settings {
        report_changes: true,
        ..settings()
    })
    .await;
    nav(&e).await;
    answer(
        &e,
        "glance",
        vec![
            census(json!({})),
            census(json!({"title": "Paid", "alerts": ["Thanks"]})),
        ],
    );
    let r = run(&e, json!({"op": "click", "ref": "e0"})).await.unwrap();
    let line = r
        .lines()
        .find(|l| l.starts_with("changes: "))
        .unwrap_or_else(|| panic!("{r}"));
    let v: Value = serde_json::from_str(&line["changes: ".len()..]).unwrap();
    assert_eq!(v, json!({"title": "Paid", "alerts": ["Thanks"]}));
    // No change.
    answer(&e, "glance", vec![census(json!({}))]);
    let r = run(&e, json!({"op": "type", "ref": "e1", "text": "SAVE10"}))
        .await
        .unwrap();
    assert!(r.contains(r#"changes: {"no_change_seen":true}"#), "{r}");
    // select_option carries it; hover does not.
    answer(&e, "select", vec![json!({"selected": ["A"]})]);
    assert!(run(
        &e,
        json!({"op": "select_option", "ref": "e2", "values": ["a"]})
    )
    .await
    .unwrap()
    .contains("changes:"));
    assert!(!run(&e, json!({"op": "hover", "ref": "e0"}))
        .await
        .unwrap()
        .contains("changes:"));
    // A refused action carries nothing.
    answer(&e, "refbox", vec![json!({"error": "stale_ref"})]);
    assert!(!run(&e, json!({"op": "click", "ref": "e9"}))
        .await
        .unwrap_err()
        .contains("changes:"));
}

#[tokio::test]
async fn report_changes_for_a_dialog_and_an_unreadable_page() {
    let e = env_with(Settings {
        report_changes: true,
        ..settings()
    })
    .await;
    nav(&e).await;
    answer(&e, "glance", vec![census(json!({}))]);
    on_event(
        &e,
        "Input.dispatchMouseEvent",
        "Page.javascriptDialogOpening",
        json!({"type": "confirm", "message": "Sure?"}),
    );
    let r = run(&e, json!({"op": "click", "ref": "e0"})).await.unwrap();
    assert!(
        r.contains("js_dialog") && r.contains("Sure?") && r.contains("call `dialog`"),
        "{r}"
    );
    run(&e, json!({"op": "dialog", "action": "dismiss"}))
        .await
        .unwrap();
    // A page the glance cannot read leaves the result with a warning.
    answer(&e, "glance", vec![Value::Null]);
    let r = run(&e, json!({"op": "click", "ref": "e0"})).await.unwrap();
    assert!(r.contains("warning: the page could not be read"), "{r}");
}

#[tokio::test]
async fn per_session_isolation_uses_a_private_context_and_disposes_it() {
    let e = env_with(Settings {
        per_session: true,
        ..settings()
    })
    .await;
    nav(&e).await;
    assert_eq!(e.b.calls_of("Target.createBrowserContext").len(), 1);
    let t = &e.b.calls_of("Target.createTarget")[0];
    assert_eq!(t["browserContextId"], "CTX1");
    assert_eq!(t["newWindow"], true);
    // A second tab reuses the same context.
    run(&e, json!({"op": "tabs", "action": "new"}))
        .await
        .unwrap();
    assert_eq!(e.b.calls_of("Target.createBrowserContext").len(), 1);
    assert_eq!(
        e.b.calls_of("Target.createTarget")[1]["browserContextId"],
        "CTX1"
    );
    e.s.close().await;
    assert_eq!(
        e.b.calls_of("Target.disposeBrowserContext")[0]["browserContextId"],
        "CTX1"
    );
    // Shared (default) makes no context.
    let e = env().await;
    nav(&e).await;
    assert!(e.b.calls_of("Target.createBrowserContext").is_empty());
    assert!(e.b.calls_of("Target.createTarget")[0]
        .get("browserContextId")
        .is_none());
}

#[tokio::test]
async fn credential_cookies_are_seeded_only_for_opted_in_domains() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("c.json");
    std::fs::write(
        &f,
        json!([
            {"name": "sid", "value": "1", "domain": ".example.com", "expires": 99999},
            {"name": "x", "value": "2", "domain": "evil.org"},
            {"name": "u", "value": "3", "url": "https://app.example.com/"},
            {"name": "bad"}
        ])
        .to_string(),
    )
    .unwrap();
    let on = Settings {
        per_session: true,
        credentials_enabled: true,
        credential_domains: vec!["example.com".into()],
        credentials_file: Some(f.clone()),
        ..settings()
    };
    let e = env_with(on.clone()).await;
    nav(&e).await;
    let set = e.b.calls_of("Storage.setCookies");
    assert_eq!(set.len(), 1);
    assert_eq!(set[0]["browserContextId"], "CTX1");
    let names: Vec<&str> = set[0]["cookies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["sid", "u"]);
    // Session cookies only: the expiry is dropped.
    assert!(set[0]["cookies"][0].get("expires").is_none());
    // Not enabled, or no domains: nothing is seeded.
    for off in [
        Settings {
            credentials_enabled: false,
            ..on.clone()
        },
        Settings {
            credential_domains: vec![],
            ..on
        },
    ] {
        let e = env_with(off).await;
        nav(&e).await;
        assert!(e.b.calls_of("Storage.setCookies").is_empty());
    }
}

#[tokio::test]
async fn function_keys_and_press_on_an_element() {
    let e = env().await;
    nav(&e).await;
    let r = run(&e, json!({"op": "press_key", "key": "F5"}))
        .await
        .unwrap();
    assert_eq!(r, "Pressed F5");
    let k = e.b.calls_of("Input.dispatchKeyEvent");
    assert_eq!(k[0]["windowsVirtualKeyCode"], 116);
    assert_eq!(k[0]["code"], "F5");
    for key in ["F1", "F12", "Insert", "ContextMenu"] {
        run(&e, json!({"op": "press_key", "key": key}))
            .await
            .unwrap();
    }
    assert!(run(&e, json!({"op": "press_key", "key": "F13"}))
        .await
        .unwrap_err()
        .starts_with("bad_key:"));
    // With a ref the element is focused first (no clear).
    run(&e, json!({"op": "press_key", "key": "Enter", "ref": "e1"}))
        .await
        .unwrap();
    assert!(
        e.b.methods()
            .iter()
            .filter(|m| *m == "Runtime.evaluate")
            .count()
            > 0
    );
}

#[tokio::test]
async fn right_click_uses_the_requested_button() {
    let e = env().await;
    nav(&e).await;
    run(&e, json!({"op": "click", "ref": "e0", "button": "right"}))
        .await
        .unwrap();
    assert_eq!(
        e.b.calls_of("Input.dispatchMouseEvent")[1]["button"],
        "right"
    );
    assert!(
        run(&e, json!({"op": "click", "ref": "e0", "button": "back"}))
            .await
            .unwrap_err()
            .starts_with("bad_args:")
    );
}

#[tokio::test]
async fn cdp_asks_even_in_auto_mode_and_is_never_approved_over_mcp() {
    use crate::tools::builtin::{AutoDeny, LocalTools};
    use crate::tools::gate::{Gate, Mode};
    use crate::tools::{Approver, ToolHost};
    let e = env().await;
    let cwd = e.dir.path().to_path_buf();
    let t: Arc<dyn crate::tools::builtin::ExtraTool> = Arc::new(super::BrowserTool {
        session: e.s.clone(),
    });
    let host = LocalTools::new(
        cwd.clone(),
        Arc::new(Gate::new(Mode::Auto, &cwd)),
        Arc::new(AutoDeny),
        vec![t.clone()],
    );
    let o = host
        .execute(
            "browser",
            json!({"op": "cdp", "method": "Page.getLayoutMetrics"}),
        )
        .await;
    assert!(
        o.is_error && o.content.contains("Not approved"),
        "{}",
        o.content
    );
    // Everything else runs without a prompt in auto mode.
    let o = host
        .execute(
            "browser",
            json!({"op": "navigate", "url": "https://example.com/"}),
        )
        .await;
    assert!(!o.is_error, "{}", o.content);
    // The MCP-side approver (hook already decided) still refuses the raw cdp op.
    let a = crate::mcp::HookApproved;
    assert!(!a.approve("browser", &json!({"op": "cdp"}), "").await);
    assert!(a.approve("browser", &json!({"op": "click"}), "").await);
}
