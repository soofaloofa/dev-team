//! Durable inbound spool: a message the platform already accepted but that arrived while the
//! gateway was shutting down is recorded here, and on the next start the user is told, in the
//! same conversation, that it was never processed (with the text quoted so a resend is one tap).
//!
//! The spool is notice-only: it never re-runs a message as a turn, because replaying would make it
//! a second intake path into the model that skips every admission check of the live path.
//! Entries are written only at the refusal point, deduped on the platform message id, capped by
//! count and by age, and each entry is removed only after its notice was sent (at-least-once).
use super::ChatRef;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const SPOOL_MAX_ENTRIES: usize = 200;
pub const SPOOL_MAX_AGE_SECS: i64 = 7 * 24 * 3600;
pub const SPOOL_TEXT_CAP: usize = 2000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Unix seconds when refused.
    pub ts: i64,
    pub chat: ChatRef,
    pub sender: String,
    /// Platform message id; empty when the platform gave none (never deduped then).
    #[serde(default)]
    pub msg_id: String,
    pub text: String,
    #[serde(default)]
    pub truncated: bool,
}

pub struct Spool {
    file: PathBuf,
    lock: Mutex<()>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Spool {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self {
            file: file.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    fn load_at(&self, at: i64) -> Vec<Entry> {
        let Ok(s) = std::fs::read_to_string(&self.file) else {
            return vec![];
        };
        let mut v: Vec<Entry> = s
            .lines()
            .filter_map(|l| serde_json::from_str::<Entry>(l).ok())
            .filter(|e| at - e.ts <= SPOOL_MAX_AGE_SECS)
            .collect();
        if v.len() > SPOOL_MAX_ENTRIES {
            v.drain(..v.len() - SPOOL_MAX_ENTRIES);
        }
        v
    }

    fn store(&self, v: &[Entry]) -> anyhow::Result<()> {
        let mut s = String::new();
        for e in v {
            s.push_str(&serde_json::to_string(e)?);
            s.push('\n');
        }
        crate::store::atomic_write(&self.file, s.as_bytes())
    }

    /// Record a refused message. Returns false when it was a duplicate (same platform id).
    pub fn append(&self, chat: &ChatRef, sender: &str, msg_id: &str, text: &str) -> bool {
        let _g = self.lock.lock().unwrap();
        let mut v = self.load_at(now());
        if !msg_id.is_empty()
            && v.iter().any(|e| {
                e.msg_id == msg_id
                    && e.chat.transport == chat.transport
                    && e.chat.channel == chat.channel
            })
        {
            return false;
        }
        let truncated = text.chars().count() > SPOOL_TEXT_CAP;
        v.push(Entry {
            ts: now(),
            chat: chat.clone(),
            sender: sender.to_string(),
            msg_id: msg_id.to_string(),
            text: text.chars().take(SPOOL_TEXT_CAP).collect(),
            truncated,
        });
        if v.len() > SPOOL_MAX_ENTRIES {
            v.drain(..v.len() - SPOOL_MAX_ENTRIES);
        }
        self.store(&v).is_ok()
    }

    /// Oldest entry, left in place until [`Spool::remove_first`].
    pub fn peek_next(&self) -> Option<Entry> {
        let _g = self.lock.lock().unwrap();
        self.load_at(now()).into_iter().next()
    }

    pub fn remove_first(&self) {
        let _g = self.lock.lock().unwrap();
        let mut v = self.load_at(now());
        if !v.is_empty() {
            v.remove(0);
            let _ = self.store(&v);
        }
    }

    pub fn len(&self) -> usize {
        let _g = self.lock.lock().unwrap();
        self.load_at(now()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The notice sent back into the conversation.
pub fn notice_text(e: &Entry) -> String {
    let quote: String = e
        .text
        .lines()
        .map(|l| format!("> {}", l.replace('\r', "")))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "I was restarting when this message arrived, so it was never processed. Please send it again if you still need it:\n{quote}{}",
        if e.truncated { "\n> [truncated]" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_dedupes_caps_and_removes_in_order() {
        let d = tempfile::tempdir().unwrap();
        let s = Spool::new(d.path().join("spool.jsonl"));
        let c = ChatRef::new("slack", "D1", None);
        assert!(s.append(&c, "U1", "1.0", "first"));
        assert!(
            !s.append(&c, "U1", "1.0", "first again"),
            "same id is a dup"
        );
        assert!(s.append(&c, "U1", "", "no id"));
        assert!(
            s.append(&c, "U1", "", "no id"),
            "identity-less entries never dedupe"
        );
        assert_eq!(s.len(), 3);
        assert_eq!(s.peek_next().unwrap().text, "first");
        assert_eq!(s.len(), 3, "peek does not remove");
        s.remove_first();
        assert_eq!(s.peek_next().unwrap().text, "no id");
    }

    #[test]
    fn text_is_capped_visibly_and_old_entries_age_out() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("spool.jsonl");
        let s = Spool::new(&p);
        let c = ChatRef::new("telegram", "7", None);
        s.append(&c, "u", "1", &"x".repeat(5000));
        let e = s.peek_next().unwrap();
        assert!(e.truncated && e.text.chars().count() == SPOOL_TEXT_CAP);
        assert!(notice_text(&e).ends_with("> [truncated]"));
        // An entry past the age horizon is ignored on read.
        let old = Entry {
            ts: now() - SPOOL_MAX_AGE_SECS - 10,
            chat: c.clone(),
            sender: "u".into(),
            msg_id: "0".into(),
            text: "ancient".into(),
            truncated: false,
        };
        std::fs::write(&p, format!("{}\n", serde_json::to_string(&old).unwrap())).unwrap();
        assert!(s.peek_next().is_none());
    }

    #[test]
    fn count_cap_keeps_newest_and_survives_garbage_lines() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.jsonl");
        let s = Spool::new(&p);
        let c = ChatRef::new("slack", "D1", None);
        for i in 0..(SPOOL_MAX_ENTRIES + 5) {
            s.append(&c, "u", &format!("{i}"), &format!("m{i}"));
        }
        assert_eq!(s.len(), SPOOL_MAX_ENTRIES);
        assert_eq!(s.peek_next().unwrap().text, "m5");
        let mut raw = std::fs::read_to_string(&p).unwrap();
        raw.push_str("not json\n");
        std::fs::write(&p, raw).unwrap();
        assert_eq!(s.len(), SPOOL_MAX_ENTRIES);
    }

    #[test]
    fn notice_quotes_every_line() {
        let e = Entry {
            ts: 0,
            chat: ChatRef::new("slack", "D", None),
            sender: "u".into(),
            msg_id: "1".into(),
            text: "line one\nline two".into(),
            truncated: false,
        };
        let n = notice_text(&e);
        assert!(n.contains("> line one\n> line two"));
    }
}
