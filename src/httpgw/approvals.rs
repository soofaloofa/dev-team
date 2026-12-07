//! Approval broker: tool calls that need a human wait here until a client answers through
//! `POST /api/approvals/{id}`. Unanswered requests are denied after a timeout.
use crate::tools::Approver;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

struct Pending {
    tool: String,
    input: Value,
    reason: String,
    created: chrono::DateTime<chrono::Utc>,
    tx: Option<oneshot::Sender<bool>>,
}

pub struct ApprovalBroker {
    pending: Mutex<HashMap<String, Pending>>,
    /// Tools approved with "always" (never bash) for the gateway's lifetime.
    always: Mutex<HashSet<String>>,
    events: broadcast::Sender<Value>,
    timeout: Duration,
}

impl ApprovalBroker {
    pub fn new(timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(HashMap::new()),
            always: Mutex::new(HashSet::new()),
            events: broadcast::channel(256).0,
            timeout,
        })
    }

    /// Push an event (e.g. a finished background run) to every `GET /api/events` subscriber.
    pub fn publish(&self, ev: Value) {
        let _ = self.events.send(ev);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    pub fn list(&self) -> Vec<Value> {
        let mut v: Vec<(chrono::DateTime<chrono::Utc>, Value)> = self
            .pending
            .lock()
            .unwrap()
            .iter()
            .map(|(id, p)| (p.created, view(id, p)))
            .collect();
        v.sort_by_key(|(t, _)| *t);
        v.into_iter().map(|(_, j)| j).collect()
    }

    /// Resolve a pending approval. Returns false when the id is unknown or already answered.
    pub fn resolve(&self, id: &str, approve: bool, always: bool) -> bool {
        let p = self.pending.lock().unwrap().remove(id);
        let Some(mut p) = p else { return false };
        if approve && always && p.tool != "bash" && p.tool != "shell" {
            self.always.lock().unwrap().insert(p.tool.clone());
        }
        if let Some(tx) = p.tx.take() {
            // The waiting turn is gone (cancelled): nothing consumed the answer, so report it as
            // stale instead of a false success.
            if tx.send(approve).is_err() {
                let _ = self.events.send(
                    json!({"type": "approval_resolved", "id": id, "approved": false, "stale": true}),
                );
                return false;
            }
        }
        let _ = self
            .events
            .send(json!({"type": "approval_resolved", "id": id, "approved": approve}));
        true
    }
}

fn view(id: &str, p: &Pending) -> Value {
    json!({"id": id, "tool": p.tool, "input": p.input, "reason": p.reason, "created": p.created.to_rfc3339()})
}

pub struct HttpApprover(pub Arc<ApprovalBroker>);

#[async_trait]
impl Approver for HttpApprover {
    async fn approve(&self, tool: &str, input: &Value, reason: &str) -> bool {
        let b = &self.0;
        if b.always.lock().unwrap().contains(tool) {
            return true;
        }
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        let p = Pending {
            tool: tool.into(),
            input: input.clone(),
            reason: reason.into(),
            created: chrono::Utc::now(),
            tx: Some(tx),
        };
        let mut ev = view(&id, &p);
        ev["type"] = json!("approval");
        b.pending.lock().unwrap().insert(id.clone(), p);
        let _ = b.events.send(ev);
        // If the turn is cancelled while waiting, this future is dropped: clear the entry so it
        // does not linger in the list and the pending count.
        struct Guard<'a>(&'a ApprovalBroker, &'a str, bool);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if !self.2 && self.0.pending.lock().unwrap().remove(self.1).is_some() {
                    let _ = self.0.events.send(json!({"type": "approval_resolved", "id": self.1, "approved": false, "cancelled": true}));
                }
            }
        }
        let mut guard = Guard(b, &id, false);
        let out = tokio::time::timeout(b.timeout, rx).await;
        guard.2 = true;
        match out {
            Ok(Ok(v)) => v,
            _ => {
                // Timed out (or broker dropped): deny and clear.
                if b.pending.lock().unwrap().remove(&id).is_some() {
                    let _ = b
                        .events
                        .send(json!({"type": "approval_resolved", "id": id, "approved": false, "timeout": true}));
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn approve_deny_timeout_and_always() {
        let b = ApprovalBroker::new(Duration::from_millis(150));
        let ap = Arc::new(HttpApprover(b.clone()));
        let mut rx = b.subscribe();

        let a2 = ap.clone();
        let h = tokio::spawn(async move {
            a2.approve("write_file", &json!({"path": "x"}), "needs ok")
                .await
        });
        let ev = rx.recv().await.unwrap();
        assert_eq!(ev["type"], "approval");
        assert_eq!(ev["tool"], "write_file");
        let id = ev["id"].as_str().unwrap().to_string();
        assert_eq!(b.list().len(), 1);
        assert!(b.resolve(&id, true, true));
        assert!(h.await.unwrap());
        assert!(!b.resolve(&id, true, false), "second answer is rejected");
        // "always" short-circuits the next call without a prompt.
        assert!(ap.approve("write_file", &json!({}), "").await);
        assert!(b.list().is_empty());

        // bash is never "always".
        let a3 = ap.clone();
        let h =
            tokio::spawn(async move { a3.approve("bash", &json!({"command": "ls"}), "").await });
        let id = loop {
            let ev = rx.recv().await.unwrap();
            if ev["type"] == "approval" {
                break ev["id"].as_str().unwrap().to_string();
            }
        };
        b.resolve(&id, true, true);
        assert!(h.await.unwrap());
        assert!(!ap.0.always.lock().unwrap().contains("bash"));

        // A cancelled turn drops the waiting future: its approval leaves the list and a late
        // answer is reported stale.
        let a4 = ap.clone();
        let h = tokio::spawn(async move { a4.approve("other_tool", &json!({}), "").await });
        let id = loop {
            let ev = rx.recv().await.unwrap();
            if ev["type"] == "approval" {
                break ev["id"].as_str().unwrap().to_string();
            }
        };
        assert_eq!(b.list().len(), 1);
        h.abort();
        let _ = h.await;
        assert!(b.list().is_empty(), "cancelled turn clears its approval");
        assert!(!b.resolve(&id, true, false));

        // Unanswered requests are denied after the timeout.
        assert!(!ap.approve("edit", &json!({}), "").await);
        assert!(b.list().is_empty());
    }
}
