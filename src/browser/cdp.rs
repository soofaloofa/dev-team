//! Chrome DevTools Protocol connection: id-correlated commands and a broadcast of events over one
//! websocket (flattened sessions: every page command carries its `sessionId`).
use super::ws::{self, Msg, WsWriter};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};

#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

type Pending = Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>;

pub struct Cdp {
    writer: Arc<tokio::sync::Mutex<WsWriter>>,
    next: AtomicU64,
    pending: Arc<Pending>,
    events: broadcast::Sender<Event>,
    closed: Arc<AtomicBool>,
    pub timeout: Duration,
    /// Where this connection points (used to share one connection per endpoint).
    pub endpoint: String,
}

impl Cdp {
    /// Connect to a browser endpoint: `ws://...` directly, or `http://host:port` via
    /// `/json/version`.
    pub async fn connect(endpoint: &str) -> Result<Arc<Cdp>> {
        let ws_url = resolve_ws_url(endpoint).await?;
        let (mut reader, writer) = ws::connect(&ws_url).await?;
        let (events, _) = broadcast::channel(512);
        let pending: Arc<Pending> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let cdp = Arc::new(Cdp {
            writer: writer.clone(),
            next: AtomicU64::new(1),
            pending: pending.clone(),
            events: events.clone(),
            closed: closed.clone(),
            timeout: Duration::from_secs(30),
            endpoint: endpoint.to_string(),
        });
        tokio::spawn(async move {
            while let Ok(Msg::Text(t)) = reader.recv(&writer).await {
                dispatch(&t, &pending, &events);
            }
            closed.store(true, Ordering::SeqCst);
            for (_, tx) in pending.lock().unwrap().drain() {
                let _ = tx.send(Err("browser connection closed".into()));
            }
        });
        Ok(cdp)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub async fn call(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        if self.is_closed() {
            bail!("browser connection closed");
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        if let Err(e) = self.writer.lock().await.send_text(&msg.to_string()).await {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(m))) => Err(anyhow!("{method}: {m}")),
            Ok(Err(_)) => bail!("{method}: browser connection closed"),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                bail!("{method}: timed out after {}s", self.timeout.as_secs())
            }
        }
    }

    pub async fn close(&self) {
        self.writer.lock().await.close().await;
    }
}

fn dispatch(text: &str, pending: &Pending, events: &broadcast::Sender<Event>) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        if let Some(tx) = pending.lock().unwrap().remove(&id) {
            let r = match v.get("error") {
                Some(e) => Err(e
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("protocol error")
                    .to_string()),
                None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.send(r);
        }
    } else if let Some(m) = v.get("method").and_then(Value::as_str) {
        let _ = events.send(Event {
            method: m.to_string(),
            params: v.get("params").cloned().unwrap_or(Value::Null),
            session_id: v.get("sessionId").and_then(Value::as_str).map(String::from),
        });
    }
}

/// `ws://` endpoints pass through; `http://host:port` asks `/json/version` for the browser socket.
pub async fn resolve_ws_url(endpoint: &str) -> Result<String> {
    let e = endpoint.trim();
    if e.starts_with("ws://") {
        return Ok(e.to_string());
    }
    let rest = e
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("browser endpoint must be ws:// or http:// (got `{e}`)"))?;
    let hp = rest.split('/').next().unwrap_or(rest);
    let body = ws::http_get(hp, "/json/version").await?;
    let v: Value = serde_json::from_str(&body)?;
    v["webSocketDebuggerUrl"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| anyhow!("{hp}/json/version has no webSocketDebuggerUrl"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::ws::fake;

    #[tokio::test]
    async fn call_event_error_and_http_discovery() {
        let b = fake::start(Arc::new(|m, p, _| match m {
            "Fail.now" => Err("nope".into()),
            "Emit.me" => Ok((
                json!({"ok": p["v"]}),
                vec![("Page.loadEventFired".into(), json!({"t": 1}))],
            )),
            _ => Ok((json!({}), vec![])),
        }))
        .await;
        let cdp = Cdp::connect(&format!("http://{}", b.addr)).await.unwrap();
        let mut rx = cdp.subscribe();
        let r = cdp
            .call("Emit.me", json!({"v": 7}), Some("S1"))
            .await
            .unwrap();
        assert_eq!(r["ok"], 7);
        let ev = rx.recv().await.unwrap();
        assert_eq!(ev.method, "Page.loadEventFired");
        assert_eq!(ev.session_id.as_deref(), Some("S1"));
        let e = cdp.call("Fail.now", json!({}), None).await.unwrap_err();
        assert!(e.to_string().contains("nope"));
        // Concurrent calls correlate by id.
        let (a, c) = tokio::join!(
            cdp.call("A.x", json!({}), None),
            cdp.call("B.y", json!({}), None)
        );
        assert!(a.is_ok() && c.is_ok());
    }

    #[tokio::test]
    async fn bad_endpoint_schemes() {
        assert!(Cdp::connect("wss://x").await.is_err());
        assert!(Cdp::connect("ws://127.0.0.1:1/x").await.is_err());
    }
}
