//! Member event log: one append-only log per agent ("member"), a thin adapter over the crew-log
//! store (`member` kind). The log is the record; every view is a fold of it.
//!
//! Vocabulary (see member-event-log spec): `member/config|binding|rules|reset|message`,
//! `activity/record`, `slot/opened|closed`, `patrol/started|stopped`, plus contributed
//! `<app>/<action>` types (stored as `app:<app>/<action>`, emitted by `app:<app>`).
//! Reads are pure: a member with no log is served an empty baseline and no log is created.
use super::crewlog::{now_ms, CrewLog, CrewLogError, Entry, Kind, NewEntry, Res};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

/// Built-in event types `append` accepts.
pub const BUILTIN: [&str; 10] = [
    "member/config",
    "member/binding",
    "member/rules",
    "member/reset",
    "member/message",
    "activity/record",
    "slot/opened",
    "slot/closed",
    "patrol/started",
    "patrol/stopped",
];
const RESERVED: [&str; 4] = ["member", "activity", "slot", "patrol"];
const ACTIVITY_RING: usize = 50;
/// A `last_active_ts` further ahead than this is clamped (a jumped clock must not latch).
const FUTURE_TS_SKEW_MS: u64 = 300_000;

/// A member event in its wire envelope. `seq` is the crew log's entry number, unshifted.
#[derive(Clone, Debug, PartialEq)]
pub struct MemberEvent {
    pub type_: String,
    pub seq: u64,
    pub time: u64,
    pub data: Value,
}

impl MemberEvent {
    pub fn to_value(&self) -> Value {
        json!({"type": self.type_, "seq": self.seq, "time": self.time, "data": self.data})
    }
    fn from_entry(e: &Entry) -> Self {
        // Stored `app:<name>/<action>` reads back as the protocol spelling `<name>/<action>`.
        let type_ = e.type_.strip_prefix("app:").unwrap_or(&e.type_).to_string();
        Self {
            type_,
            seq: e.seq,
            time: e.time,
            data: e.data.clone(),
        }
    }
}

/// Translate a wire type to (stored type, src), refusing anything outside the vocabulary.
fn to_stored(type_: &str) -> Res<(String, String)> {
    if BUILTIN.contains(&type_) {
        return Ok((type_.to_string(), "gateway".into()));
    }
    match type_.split_once('/') {
        Some((app, _)) if !app.is_empty() && !RESERVED.contains(&app) && !app.contains(':') => {
            Ok((format!("app:{type_}"), format!("app:{app}")))
        }
        _ => Err(CrewLogError::new(
            "bad_type",
            format!("{type_:?} is not a member event type"),
        )),
    }
}

#[derive(Clone, Debug)]
pub struct EventLog {
    root: PathBuf,
}

impl EventLog {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn default_location() -> Self {
        Self::new(super::crewlog::default_root())
    }
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn open_for_write(&self, slug: &str, name: Option<&str>) -> Res<CrewLog> {
        let mut extra = Map::new();
        extra.insert("name".into(), json!(name.unwrap_or(slug)));
        CrewLog::open_or_create(&self.root, Kind::Member, slug, extra)
    }

    /// Append one event, creating the member's log on first write.
    pub fn append(
        &self,
        slug: &str,
        name: Option<&str>,
        type_: &str,
        data: Value,
    ) -> Res<MemberEvent> {
        let (stored, src) = to_stored(type_)?;
        let mut log = self.open_for_write(slug, name)?;
        let e = log.append(NewEntry::new(stored, src, data))?;
        Ok(MemberEvent::from_entry(&e))
    }

    /// Slugs that have a log (header reads only; a slug must fold back to its directory).
    pub fn slugs(&self) -> Vec<String> {
        CrewLog::list_units(&self.root, Kind::Member)
            .into_iter()
            .map(|h| h.id)
            .collect()
    }

    /// The display name the header holds, or `None` when there is no log.
    pub fn logged_name(&self, slug: &str) -> Option<String> {
        CrewLog::list_units(&self.root, Kind::Member)
            .into_iter()
            .find(|h| h.id == slug)
            .and_then(|h| {
                h.extra
                    .get("name")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
    }

    fn read(&self, slug: &str) -> Res<Option<(CrewLog, Vec<Entry>)>> {
        match CrewLog::open(&self.root, Kind::Member, slug) {
            Ok(l) => {
                let (es, _) = l.read_all()?;
                Ok(Some((l, es)))
            }
            Err(e) if e.code == "not_found" => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Newest-first page of envelopes older than `before` (a seq).
    pub fn history(&self, slug: &str, before: Option<u64>, limit: usize) -> Res<Vec<MemberEvent>> {
        let Some((_, es)) = self.read(slug)? else {
            return Ok(vec![]);
        };
        Ok(es
            .iter()
            .rev()
            .filter(|e| before.map(|b| e.seq < b).unwrap_or(true))
            .take(limit)
            .map(MemberEvent::from_entry)
            .collect())
    }

    /// `{asOfSeq, values:{roster, activity, wake, driving}}`. `asOfSeq` is read off the newest
    /// event, not counted, so a damaged skipped line cannot hand a subscriber a stale cursor.
    pub fn snapshot(&self, slug: &str) -> Res<Snapshot> {
        self.snapshot_at(slug, now_ms())
    }

    pub fn snapshot_at(&self, slug: &str, now: u64) -> Res<Snapshot> {
        let mut st = MemberState::new(slug, now);
        let Some((log, es)) = self.read(slug)? else {
            return Ok(st.snapshot());
        };
        if let Some(n) = log.header.extra.get("name").and_then(Value::as_str) {
            st.name = n.to_string();
        }
        for e in &es {
            st.apply(e);
        }
        Ok(st.snapshot())
    }

    /// Close spans whose owner is gone: slots the fold holds open that are not live, and an
    /// armed patrol that is not running. Each closer is appended only while the tail is still
    /// where the decision was made (`append_if`); a decline re-decides from a fresh snapshot,
    /// so a state that closed or reopened itself meanwhile is never regressed.
    pub fn reconcile(
        &self,
        slug: &str,
        live_slots: &BTreeSet<String>,
        patrol_running: bool,
    ) -> Res<usize> {
        let mut written = 0;
        for _round in 0..3 {
            let snap = self.snapshot(slug)?;
            let mut closers: Vec<(&str, Value)> = vec![];
            for s in &snap.driving_open {
                if !live_slots.contains(s) {
                    closers.push(("slot/closed", json!({"slot_key": s, "reason": "restart"})));
                }
            }
            if snap.patrol_armed && !patrol_running {
                closers.push((
                    "patrol/stopped",
                    json!({"slot_key": snap.patrol_slot, "reason": "restart"}),
                ));
            }
            if closers.is_empty() {
                return Ok(written);
            }
            let mut log = self.open_for_write(slug, None)?;
            let mut at = snap.as_of_seq;
            let mut contended = false;
            for (t, d) in closers {
                match log.append_if(NewEntry::gateway(t, d), at)? {
                    Some(e) => {
                        written += 1;
                        at = e.seq;
                    }
                    None => {
                        contended = true;
                        break;
                    }
                }
            }
            if !contended {
                return Ok(written);
            }
        }
        Err(CrewLogError::new(
            "contended",
            "closers unplaced: foreign writes kept moving the tail",
        ))
    }

    /// Remove a member's whole unit (the roster's delete door).
    pub fn remove(&self, slug: &str) -> Res<bool> {
        CrewLog::remove_unit(&self.root, Kind::Member, slug)
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub as_of_seq: u64,
    pub values: Value,
    pub driving_open: Vec<String>,
    pub patrol_armed: bool,
    pub patrol_slot: Option<String>,
}

impl Snapshot {
    pub fn to_value(&self) -> Value {
        json!({"asOfSeq": self.as_of_seq, "values": self.values})
    }
}

/// The four folds the members page reads: `roster`, `activity`, `wake`, `driving`.
pub struct MemberState {
    slug: String,
    pub name: String,
    now: u64,
    seq: u64,
    roster: Map<String, Value>,
    last_active_ts: Option<u64>,
    activity: VecDeque<Value>,
    patrol: Option<(bool, Option<String>, Option<String>, u64)>, // armed, slot, reason, since
    driving: BTreeSet<String>,
}

impl MemberState {
    pub fn new(slug: &str, now: u64) -> Self {
        Self {
            slug: slug.into(),
            name: slug.into(),
            now,
            seq: 0,
            roster: Map::new(),
            last_active_ts: None,
            activity: VecDeque::new(),
            patrol: None,
            driving: BTreeSet::new(),
        }
    }

    pub fn apply(&mut self, e: &Entry) {
        self.seq = self.seq.max(e.seq);
        let slot = e.str("slot_key").map(String::from);
        match e.type_.as_str() {
            "member/config" => {
                for (k, v) in e.data.as_object().into_iter().flatten() {
                    if k != "changed" {
                        self.roster.insert(k.clone(), v.clone());
                    }
                }
            }
            "member/binding" => {
                self.roster.insert("binding".into(), json!(slot));
            }
            "member/rules" => {
                let n = e.str("text").map(|t| t.chars().count()).unwrap_or(0);
                self.roster.insert("rules_chars".into(), json!(n));
            }
            "member/reset" => {
                if let Some(r) = e.data.get("reset_at") {
                    self.roster.insert("reset_at".into(), r.clone());
                }
            }
            "member/message" => {
                if let Some(p) = e.str("preview") {
                    self.roster.insert("last_message".into(), json!(p));
                }
                if let Some(ts) = e.u64("ts") {
                    // Monotone: a stale correction must not move recency backwards, and a
                    // future `ts` is clamped so a jumped clock cannot pin the member on top.
                    let ts = ts.min(self.now + FUTURE_TS_SKEW_MS);
                    if self.last_active_ts.map(|c| ts > c).unwrap_or(true) {
                        self.last_active_ts = Some(ts);
                    }
                }
            }
            "activity/record" => {
                if self.activity.len() >= ACTIVITY_RING {
                    self.activity.pop_back();
                }
                self.activity.push_front(e.data.clone());
            }
            "slot/opened" => {
                if let Some(s) = slot {
                    self.driving.insert(s);
                }
            }
            "slot/closed" => {
                if let Some(s) = slot {
                    self.driving.remove(&s);
                }
            }
            "patrol/started" => self.patrol = Some((true, slot, None, e.time)),
            "patrol/stopped" => {
                self.patrol = Some((false, slot, e.str("reason").map(String::from), e.time))
            }
            _ => {}
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut roster = self.roster.clone();
        roster.insert("name".into(), json!(self.name));
        roster.insert("slug".into(), json!(self.slug));
        if let Some(t) = self.last_active_ts {
            roster.insert("last_active_ts".into(), json!(t));
        }
        let day = |ms: u64| ms / 86_400_000;
        let ts_of = |v: &Value| v.get("ts").and_then(Value::as_u64);
        let today = self
            .activity
            .iter()
            .filter(|v| ts_of(v).map(|t| day(t) == day(self.now)).unwrap_or(false))
            .count();
        let week = self
            .activity
            .iter()
            .filter(|v| {
                ts_of(v)
                    .map(|t| t + 7 * 86_400_000 > self.now && t <= self.now + FUTURE_TS_SKEW_MS)
                    .unwrap_or(false)
            })
            .count();
        let wake = match &self.patrol {
            None => json!({"patrol": "none"}),
            Some((armed, slot, reason, since)) => {
                let mut w = json!({"patrol": if *armed {"armed"} else {"stopped"}, "since": since});
                if let Some(s) = slot {
                    w["slot_key"] = json!(s);
                }
                if let Some(r) = reason {
                    w["stopped_reason"] = json!(r);
                }
                w
            }
        };
        Snapshot {
            as_of_seq: self.seq,
            values: json!({
                "roster": roster,
                "activity": {"recent": self.activity, "today": today, "week": week},
                "wake": wake,
                "driving": {"open": self.driving},
            }),
            driving_open: self.driving.iter().cloned().collect(),
            patrol_armed: matches!(self.patrol, Some((true, ..))),
            patrol_slot: self.patrol.as_ref().and_then(|p| p.1.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> (tempfile::TempDir, EventLog) {
        let d = tempfile::tempdir().unwrap();
        let l = EventLog::new(d.path());
        (d, l)
    }

    #[test]
    fn reads_are_pure_and_seq_is_the_stored_entry_number() {
        let (d, l) = log();
        let snap = l.snapshot("dev").unwrap();
        assert_eq!(snap.as_of_seq, 0);
        assert_eq!(snap.values["wake"]["patrol"], "none");
        assert!(l.history("dev", None, 10).unwrap().is_empty());
        assert!(l.slugs().is_empty());
        assert!(!CrewLog::exists(d.path(), Kind::Member, "dev")); // no log created by reading
        let e = l
            .append(
                "dev",
                Some("Dev"),
                "member/config",
                json!({"model": "sonnet", "changed": ["model"]}),
            )
            .unwrap();
        assert_eq!(e.seq, 1);
        assert_eq!(l.logged_name("dev").as_deref(), Some("Dev"));
        assert_eq!(l.slugs(), ["dev"]);
        let s = l.snapshot("dev").unwrap();
        assert_eq!(s.values["roster"]["model"], "sonnet");
        assert_eq!(s.values["roster"]["name"], "Dev");
        assert!(s.values["roster"].get("changed").is_none());
    }

    #[test]
    fn vocabulary_and_contributed_types() {
        let (d, l) = log();
        assert_eq!(
            l.append("dev", None, "bogus", json!({})).unwrap_err().code,
            "bad_type"
        );
        assert_eq!(
            l.append("dev", None, "member/nope", json!({}))
                .unwrap_err()
                .code,
            "bad_type"
        );
        // a contributed type is stored namespaced and read back in protocol spelling
        let e = l
            .append("dev", None, "kanban/moved", json!({"card": 3}))
            .unwrap();
        assert_eq!(e.type_, "kanban/moved");
        let raw = CrewLog::open(d.path(), Kind::Member, "dev")
            .unwrap()
            .read_all()
            .unwrap()
            .0;
        assert_eq!(
            (raw[0].type_.as_str(), raw[0].src.as_str()),
            ("app:kanban/moved", "app:kanban")
        );
        assert_eq!(l.history("dev", None, 5).unwrap()[0].type_, "kanban/moved");
        // reserved namespaces cannot be contributed
        assert_eq!(
            l.append("dev", None, "slot/whatever", json!({}))
                .unwrap_err()
                .code,
            "bad_type"
        );
    }

    #[test]
    fn last_active_ts_is_monotone_and_clamped() {
        let (_d, l) = log();
        let now = 1_000_000_000_000u64;
        l.append(
            "dev",
            None,
            "member/message",
            json!({"ts": now - 10, "preview": "hi"}),
        )
        .unwrap();
        // a stale correction lands its quote but does not move recency back
        l.append(
            "dev",
            None,
            "member/message",
            json!({"ts": now - 5000, "preview": "older quote"}),
        )
        .unwrap();
        let r = l.snapshot_at("dev", now).unwrap().values["roster"].clone();
        assert_eq!(r["last_active_ts"], now - 10);
        assert_eq!(r["last_message"], "older quote");
        // a jumped clock is clamped to now + skew
        l.append(
            "dev",
            None,
            "member/message",
            json!({"ts": now + 10_000_000}),
        )
        .unwrap();
        let r = l.snapshot_at("dev", now).unwrap().values["roster"].clone();
        assert_eq!(r["last_active_ts"], now + FUTURE_TS_SKEW_MS);
        // a message with no preview keeps the last quote
        assert_eq!(r["last_message"], "older quote");
    }

    #[test]
    fn activity_ring_counts_and_history_paging() {
        let (_d, l) = log();
        let now = 20 * 86_400_000u64 + 3_600_000;
        for i in 0..60u64 {
            let ts = if i < 3 {
                now - 3 * 86_400_000
            } else {
                now - i * 1000
            };
            l.append(
                "dev",
                None,
                "activity/record",
                json!({"ts": ts, "via": "chat", "n": i}),
            )
            .unwrap();
        }
        let a = l.snapshot_at("dev", now).unwrap().values["activity"].clone();
        assert_eq!(a["recent"].as_array().unwrap().len(), ACTIVITY_RING);
        assert_eq!(a["recent"][0]["n"], 59); // newest first
        assert_eq!(a["today"], 50);
        assert_eq!(a["week"], 50);
        let h1 = l.history("dev", None, 25).unwrap();
        assert_eq!((h1[0].seq, h1.len()), (60, 25));
        let h2 = l.history("dev", Some(h1.last().unwrap().seq), 100).unwrap();
        assert_eq!((h2[0].seq, h2.len()), (35, 35));
    }

    #[test]
    fn driving_and_wake_folds() {
        let (_d, l) = log();
        l.append("dev", None, "slot/opened", json!({"slot_key": "a"}))
            .unwrap();
        l.append("dev", None, "slot/opened", json!({"slot_key": "b"}))
            .unwrap();
        l.append(
            "dev",
            None,
            "slot/closed",
            json!({"slot_key": "a", "reason": "x"}),
        )
        .unwrap();
        l.append("dev", None, "patrol/started", json!({"slot_key": "p"}))
            .unwrap();
        let v = l.snapshot("dev").unwrap().values;
        assert_eq!(v["driving"]["open"], json!(["b"]));
        assert_eq!(
            (v["wake"]["patrol"].as_str(), v["wake"]["slot_key"].as_str()),
            (Some("armed"), Some("p"))
        );
        l.append(
            "dev",
            None,
            "patrol/stopped",
            json!({"slot_key": "p", "reason": "user"}),
        )
        .unwrap();
        let v = l.snapshot("dev").unwrap().values;
        assert_eq!(v["wake"]["patrol"], "stopped");
        assert_eq!(v["wake"]["stopped_reason"], "user");
    }

    #[test]
    fn reconcile_closes_dead_spans_once_and_never_regresses_live_ones() {
        let (_d, l) = log();
        l.append("dev", None, "slot/opened", json!({"slot_key": "dead"}))
            .unwrap();
        l.append("dev", None, "slot/opened", json!({"slot_key": "live"}))
            .unwrap();
        l.append("dev", None, "patrol/started", json!({"slot_key": "p"}))
            .unwrap();
        let live: BTreeSet<String> = ["live".to_string()].into();
        assert_eq!(l.reconcile("dev", &live, false).unwrap(), 2);
        let v = l.snapshot("dev").unwrap().values;
        assert_eq!(v["driving"]["open"], json!(["live"]));
        assert_eq!(v["wake"]["patrol"], "stopped");
        assert_eq!(v["wake"]["stopped_reason"], "restart");
        assert_eq!(l.reconcile("dev", &live, false).unwrap(), 0); // idempotent
                                                                  // a running patrol is left alone
        l.append("dev", None, "patrol/started", json!({"slot_key": "p"}))
            .unwrap();
        assert_eq!(l.reconcile("dev", &live, true).unwrap(), 0);
    }

    #[test]
    fn append_if_declines_a_closer_decided_against_a_stale_tail() {
        let (d, l) = log();
        l.append("dev", None, "slot/opened", json!({"slot_key": "s"}))
            .unwrap();
        let stale = l.snapshot("dev").unwrap().as_of_seq;
        // the slot is closed and reopened while the reconcile was deciding
        l.append("dev", None, "slot/closed", json!({"slot_key": "s"}))
            .unwrap();
        l.append("dev", None, "slot/opened", json!({"slot_key": "s"}))
            .unwrap();
        let mut log = CrewLog::open(d.path(), Kind::Member, "dev").unwrap();
        let r = log
            .append_if(
                NewEntry::gateway("slot/closed", json!({"slot_key": "s", "reason": "restart"})),
                stale,
            )
            .unwrap();
        assert!(r.is_none());
        assert_eq!(
            l.snapshot("dev").unwrap().values["driving"]["open"],
            json!(["s"])
        );
    }

    #[test]
    fn remove_takes_the_whole_unit() {
        let (_d, l) = log();
        l.append("dev", None, "member/rules", json!({"text": "be nice"}))
            .unwrap();
        assert_eq!(
            l.snapshot("dev").unwrap().values["roster"]["rules_chars"],
            7
        );
        assert!(l.remove("dev").unwrap());
        assert!(l.slugs().is_empty());
        assert!(!l.remove("dev").unwrap());
    }
}
