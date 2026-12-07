//! The `send_message` agent tool: proactively post a message to a chat from an agent turn
//! (unattended work reporting to Slack or Telegram). Owner-only by construction: channel members
//! never hold it (it is on `channel::BLOCKED_TOOLS`), the approval gate asks before each call, and
//! the delivery router only reaches the owner DM or an `observe` channel, falling back to the
//! owner DM (audited) for anything else.
//!
//! Targets: `channel_type` is `slack`, `telegram` or `messaging` (the owner DM on the first enabled
//! transport); `target_id` is the Slack channel / Telegram chat id, and
//! `topic:<chat>:<topic>` addresses a Telegram forum topic.
use crate::delivery::{Post, Route, Router};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

const MAX_TEXT: usize = 4000;

pub fn tool_spec() -> crate::types::ToolSpec {
    crate::types::ToolSpec {
        name: "send_message".into(),
        description: "Send a message to a chat (Slack or Telegram) outside the current conversation. \
            channel_type: slack | telegram | messaging (owner DM). target_id: channel or chat id; \
            `topic:<chat>:<topic>` for a Telegram forum topic. Reaches only the owner DM or a configured \
            observe channel; anything else falls back to the owner DM."
            .into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "text": {"type": "string"},
                "channel_type": {"type": "string", "enum": ["slack", "telegram", "messaging"]},
                "target_id": {"type": "string"},
                "thread": {"type": "string"},
                "title": {"type": "string"}
            },
            "required": ["text"]
        }),
    }
}

/// Parse the tool arguments into a route.
pub fn route_of(args: &Value) -> Result<Route> {
    let ct = args
        .get("channel_type")
        .and_then(Value::as_str)
        .unwrap_or("messaging")
        .trim()
        .to_ascii_lowercase();
    let target = args
        .get("target_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let thread = args
        .get("thread")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match ct.as_str() {
        "messaging" | "dm" | "owner" => Ok(Route::Messaging),
        "slack" | "telegram" => {
            let (channel, thread) = match target {
                Some(t) if t.starts_with("topic:") => {
                    if ct != "telegram" {
                        bail!("topic targets are Telegram only");
                    }
                    let mut p = t["topic:".len()..].splitn(2, ':');
                    match (p.next(), p.next()) {
                        (Some(c), Some(topic))
                            if !c.is_empty()
                                && topic.chars().all(|x| x.is_ascii_digit())
                                && !topic.is_empty() =>
                        {
                            (Some(c.to_string()), Some(topic.to_string()))
                        }
                        _ => bail!("topic target must look like topic:<chat>:<topic id>"),
                    }
                }
                Some(t) => (Some(t.to_string()), thread.map(String::from)),
                None => (None, None),
            };
            if let Some(c) = &channel {
                // Reuse the route parser's id validation.
                Route::parse(&format!("{ct}:{c}"))?;
            }
            Ok(Route::Chat {
                transport: ct,
                channel,
                thread,
            })
        }
        o => Err(anyhow!(
            "unknown channel_type '{o}' (slack | telegram | messaging)"
        )),
    }
}

pub async fn send_message_with(router: &Router, args: &Value) -> Result<String> {
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow!("missing required argument 'text'"))?;
    if text.chars().count() > MAX_TEXT {
        bail!("message is longer than {MAX_TEXT} characters");
    }
    let route = route_of(args)?;
    let post = Post {
        source: "agent".into(),
        // The inbox note needs a title.
        title: args
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("Message from the agent")
            .to_string(),
        body: text.to_string(),
        ..Default::default()
    };
    let d = router.post(&route, &post).await?;
    Ok(match (&d.chat, d.fell_back) {
        (Some(c), true) => {
            format!("sent to the owner DM ({c}); the requested target is not allowed")
        }
        (Some(c), false) => format!("sent to {c}"),
        (None, _) => "no chat is configured; saved to the notification inbox only".into(),
    })
}

pub async fn send_message(args: &Value) -> Result<String> {
    send_message_with(&Router::real(), args).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::ChatSender;
    use crate::messaging::{ChatRef, MessagingConfig};
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    struct Rec(Mutex<Vec<(ChatRef, String)>>);
    #[async_trait]
    impl ChatSender for Rec {
        async fn send(&self, to: &ChatRef, text: &str) -> Result<()> {
            self.0.lock().unwrap().push((to.clone(), text.to_string()));
            Ok(())
        }
    }

    fn router(dir: &std::path::Path) -> (Router, Arc<Rec>) {
        let rec = Arc::new(Rec(Mutex::new(vec![])));
        let mut m = MessagingConfig::default();
        m.slack.policy.enabled = true;
        m.slack.policy.allow = vec!["U00000001".into()];
        m.slack.policy.observe = vec!["C00000042".into()];
        m.telegram.policy.enabled = true;
        m.telegram.policy.allow = vec!["777".into()];
        let r = Router {
            notifier: crate::notify::Notifier::new(dir.join("inbox.json")),
            chat: rec.clone(),
            mcfg: m,
            default_deliver: "inbox".into(),
            sel: None,
        };
        (r, rec)
    }

    #[test]
    fn routes_parse_and_validate() {
        assert_eq!(route_of(&json!({"text": "x"})).unwrap(), Route::Messaging);
        assert_eq!(
            route_of(&json!({"channel_type": "slack", "target_id": "C00000042", "thread": "1.2"}))
                .unwrap(),
            Route::Chat {
                transport: "slack".into(),
                channel: Some("C00000042".into()),
                thread: Some("1.2".into())
            }
        );
        assert_eq!(
            route_of(&json!({"channel_type": "telegram", "target_id": "topic:-100123:42"}))
                .unwrap(),
            Route::Chat {
                transport: "telegram".into(),
                channel: Some("-100123".into()),
                thread: Some("42".into())
            }
        );
        assert!(route_of(&json!({"channel_type": "slack", "target_id": "topic:1:2"})).is_err());
        assert!(route_of(&json!({"channel_type": "telegram", "target_id": "topic:x"})).is_err());
        assert!(route_of(&json!({"channel_type": "slack", "target_id": "not-a-channel"})).is_err());
        assert!(route_of(&json!({"channel_type": "irc"})).is_err());
    }

    #[tokio::test]
    async fn sends_to_allowed_targets_and_falls_back_to_the_owner() {
        let d = tempfile::tempdir().unwrap();
        let (r, rec) = router(d.path());
        let out = send_message_with(
            &r,
            &json!({"text": "build is green", "channel_type": "slack", "target_id": "C00000042"}),
        )
        .await
        .unwrap();
        assert!(out.starts_with("sent to slack:C00000042"), "{out}");
        // A channel that is not the owner DM or an observe channel never gets the message.
        let out = send_message_with(
            &r,
            &json!({"text": "hi", "channel_type": "slack", "target_id": "C99999999"}),
        )
        .await
        .unwrap();
        assert!(out.contains("owner DM"), "{out}");
        let sent = rec.0.lock().unwrap().clone();
        assert_eq!(sent[0].0.channel, "C00000042");
        assert_eq!(sent[1].0.channel, "U00000001");
        // Redacted on the way out.
        send_message_with(&r, &json!({"text": "key AKIAIOSFODNN7EXAMPLE leaked"}))
            .await
            .unwrap();
        assert!(!rec
            .0
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(send_message_with(&r, &json!({"text": " "})).await.is_err());
        assert!(send_message_with(&r, &json!({"text": "x".repeat(5000)}))
            .await
            .is_err());
    }

    #[test]
    fn is_withheld_from_channel_members() {
        assert!(crate::channel::BLOCKED_TOOLS.contains(&"send_message"));
        assert_eq!(tool_spec().name, "send_message");
    }
}
