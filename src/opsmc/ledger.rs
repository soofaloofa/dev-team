//! The knowledge ledger: what broke, what fixed it, how much that is trusted. Append-friendly JSONL
//! with content-addressed ids so two ledgers merge by union. Duplicate ids are reconciled on read
//! (identity lists union and cap; confidence and trust take the strongest; counters take the max)
//! so a git-merged file never loses a fingerprint or provider key, and malformed lines
//! (including conflict markers) are skipped rather than fatal.
use super::*;
use crate::store::{atomic_write, FileLock};
use chrono::Duration;

pub const MAX_LEDGER_ENTRIES: usize = 500;
pub const MAX_MATCHES_PER_SIGNAL: usize = 3;
pub const DECAY_AFTER_DAYS: i64 = 90;
pub const MAX_KEYS_PER_ENTRY: usize = 200;
pub const MIN_USES_FOR_FAST_PATH: i64 = 2;
pub const MAX_MISSES_FOR_FAST_PATH: i64 = 0;
pub const MISS_RATIO_FOR_DECAY: f64 = 0.5;

fn d_v() -> i64 {
    LEDGER_RECORD_V1
}
fn d_medium() -> String {
    "medium".into()
}
fn d_observed() -> String {
    "observed".into()
}
fn d_agent() -> String {
    "agent".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub entry_id: String,
    pub pattern: String,
    pub fix: String,
    /// Record format version. A line without it predates the field and reads as v1; a future
    /// version round-trips unchanged. Nothing gates on it today.
    #[serde(default = "d_v", deserialize_with = "lenient_i64_v")]
    pub v: i64,
    #[serde(default)]
    pub fingerprints: Vec<String>,
    #[serde(default)]
    pub provider_keys: Vec<String>,
    #[serde(default = "d_medium")]
    pub confidence: String,
    #[serde(default = "d_observed")]
    pub trust: String,
    #[serde(default, deserialize_with = "lenient_i64")]
    pub use_count: i64,
    #[serde(default, deserialize_with = "lenient_i64")]
    pub miss_count: i64,
    #[serde(default)]
    pub last_miss: String,
    #[serde(default, deserialize_with = "lenient_i64")]
    pub decayed_at_miss_count: i64,
    #[serde(default)]
    pub first_seen: String,
    #[serde(default)]
    pub last_used: String,
    #[serde(default = "d_agent")]
    pub source: String,
}

fn lenient(v: Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}
fn lenient_i64<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<i64, D::Error> {
    Ok(lenient(Value::deserialize(d)?).unwrap_or(0))
}
/// An unparseable `v` reads as v1 rather than failing the line.
fn lenient_i64_v<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<i64, D::Error> {
    Ok(lenient(Value::deserialize(d)?).unwrap_or(LEDGER_RECORD_V1))
}

impl Entry {
    pub fn create(
        pattern: &str,
        fix: &str,
        fingerprints: Vec<String>,
        confidence: &str,
        trust: &str,
    ) -> Entry {
        let now = now_iso();
        Entry {
            entry_id: compute_entry_id(pattern, fix),
            pattern: pattern.into(),
            fix: fix.into(),
            v: LEDGER_RECORD_V1,
            fingerprints,
            provider_keys: vec![],
            confidence: if CONFIDENCES.contains(&confidence) {
                confidence
            } else {
                "medium"
            }
            .into(),
            trust: if trust == "verified" {
                "verified"
            } else {
                "observed"
            }
            .into(),
            use_count: 0,
            miss_count: 0,
            last_miss: String::new(),
            decayed_at_miss_count: 0,
            first_seen: now.clone(),
            last_used: now,
            source: "agent".into(),
        }
    }
}

fn conf_rank(c: &str) -> usize {
    CONFIDENCES
        .iter()
        .position(|x| *x == c)
        .unwrap_or(CONFIDENCES.len())
}

fn weaker(c: &str) -> String {
    match c {
        "high" => "medium",
        "medium" => "low",
        "low" => "low",
        other => return other.to_string(),
    }
    .to_string()
}

fn union_capped(a: &[String], b: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let all: Vec<String> = a
        .iter()
        .chain(b.iter())
        .filter(|x| seen.insert((*x).clone()))
        .cloned()
        .collect();
    let skip = all.len().saturating_sub(MAX_KEYS_PER_ENTRY);
    all[skip..].to_vec()
}

fn reconcile(prior: &mut Entry, other: &Entry) {
    prior.fingerprints = union_capped(&prior.fingerprints, &other.fingerprints);
    prior.provider_keys = union_capped(&prior.provider_keys, &other.provider_keys);
    if conf_rank(&other.confidence) < conf_rank(&prior.confidence) {
        prior.confidence = other.confidence.clone();
    }
    if other.trust == "verified" {
        prior.trust = "verified".into();
    }
    prior.use_count = prior.use_count.max(other.use_count);
    prior.miss_count = prior.miss_count.max(other.miss_count);
    if other.last_miss > prior.last_miss {
        prior.last_miss = other.last_miss.clone();
    }
    prior.decayed_at_miss_count = prior.decayed_at_miss_count.max(other.decayed_at_miss_count);
    if other.last_used > prior.last_used {
        prior.last_used = other.last_used.clone();
    }
    if !other.first_seen.is_empty()
        && (prior.first_seen.is_empty() || other.first_seen < prior.first_seen)
    {
        prior.first_seen = other.first_seen.clone();
    }
}

/// Read with duplicate ids reconciled; returns the entries and how many duplicate lines collapsed.
fn read_counted(ctx: &Ctx) -> (Vec<Entry>, usize) {
    let Ok(text) = std::fs::read_to_string(ctx.ledger()) else {
        return (vec![], 0);
    };
    let mut order: Vec<String> = vec![];
    let mut by: std::collections::HashMap<String, Entry> = Default::default();
    let mut collapsed = 0;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(e) = serde_json::from_str::<Entry>(line) else {
            continue;
        };
        if e.entry_id.is_empty() {
            continue;
        }
        match by.get_mut(&e.entry_id) {
            None => {
                order.push(e.entry_id.clone());
                by.insert(e.entry_id.clone(), e);
            }
            Some(p) => {
                reconcile(p, &e);
                collapsed += 1;
            }
        }
    }
    (
        order.into_iter().filter_map(|id| by.remove(&id)).collect(),
        collapsed,
    )
}

pub fn read_entries(ctx: &Ctx) -> Vec<Entry> {
    read_counted(ctx).0
}

fn write_all(ctx: &Ctx, entries: &[Entry]) -> Result<()> {
    let mut out = String::new();
    for e in entries {
        out.push_str(&serde_json::to_string(e)?);
        out.push('\n');
    }
    atomic_write(&ctx.ledger(), out.as_bytes())
}

/// Insert, or merge into the entry with the same id. A re-POST can only raise trust/confidence and
/// can never reduce the recorded misses.
pub fn upsert(ctx: &Ctx, entry: Entry) -> Result<Entry> {
    let _g = FileLock::acquire(&ctx.ledger())?;
    let mut all = read_counted(ctx).0;
    if let Some(p) = all.iter_mut().find(|e| e.entry_id == entry.entry_id) {
        reconcile(p, &entry);
        p.last_used = now_iso();
        let out = p.clone();
        write_all(ctx, &all)?;
        return Ok(out);
    }
    all.push(entry.clone());
    write_all(ctx, &all)?;
    Ok(entry)
}

pub fn is_exact_match(e: &Entry, provider_key: &str) -> bool {
    !provider_key.is_empty() && e.provider_keys.iter().any(|k| k == provider_key)
}

/// Entries for a fingerprint or provider key: exact provider identity first, then trust,
/// confidence and use count.
pub fn match_entries(ctx: &Ctx, fingerprint: &str, provider_key: &str, limit: usize) -> Vec<Entry> {
    if fingerprint.is_empty() && provider_key.is_empty() {
        return vec![];
    }
    let mut c: Vec<Entry> = read_entries(ctx)
        .into_iter()
        .filter(|e| {
            (!fingerprint.is_empty() && e.fingerprints.iter().any(|f| f == fingerprint))
                || is_exact_match(e, provider_key)
        })
        .collect();
    c.sort_by_key(|e| {
        (
            !is_exact_match(e, provider_key),
            e.trust != "verified",
            conf_rank(&e.confidence),
            -e.use_count,
        )
    });
    c.truncate(limit);
    c
}

/// The bar for "propose this fix directly": verified, high confidence, used at least twice by
/// OTHER incidents, never observed to fail.
pub fn entry_unlocks_fast_path(e: &Entry) -> bool {
    e.trust == "verified"
        && e.confidence == "high"
        && e.use_count >= MIN_USES_FOR_FAST_PATH
        && e.miss_count <= MAX_MISSES_FOR_FAST_PATH
}

pub fn is_fast_path(entries: &[Entry]) -> bool {
    entries.iter().any(entry_unlocks_fast_path)
}

pub fn is_demoted(e: &Entry) -> bool {
    e.miss_count > 0
}

/// The fix was shown for an incident: count it and bind the fingerprint / provider key.
pub fn record_use(
    ctx: &Ctx,
    entry_id: &str,
    fingerprint: &str,
    provider_key: &str,
) -> Result<Option<Entry>> {
    let _g = FileLock::acquire(&ctx.ledger())?;
    let mut all = read_counted(ctx).0;
    let Some(e) = all.iter_mut().find(|e| e.entry_id == entry_id) else {
        return Ok(None);
    };
    e.use_count += 1;
    e.last_used = now_iso();
    if !fingerprint.is_empty() && !e.fingerprints.iter().any(|f| f == fingerprint) {
        e.fingerprints.push(fingerprint.into());
        let skip = e.fingerprints.len().saturating_sub(MAX_KEYS_PER_ENTRY);
        e.fingerprints.drain(..skip);
    }
    if !provider_key.is_empty() && !e.provider_keys.iter().any(|k| k == provider_key) {
        e.provider_keys.push(provider_key.into());
        let skip = e.provider_keys.len().saturating_sub(MAX_KEYS_PER_ENTRY);
        e.provider_keys.drain(..skip);
    }
    let out = e.clone();
    write_all(ctx, &all)?;
    Ok(Some(out))
}

/// The fix was cited and the failure came back. Its only caller is the verification pass.
pub fn record_miss(ctx: &Ctx, entry_id: &str) -> Result<Option<Entry>> {
    let _g = FileLock::acquire(&ctx.ledger())?;
    let mut all = read_counted(ctx).0;
    let Some(e) = all.iter_mut().find(|e| e.entry_id == entry_id) else {
        return Ok(None);
    };
    e.miss_count += 1;
    e.last_miss = now_iso();
    let out = e.clone();
    write_all(ctx, &all)?;
    Ok(Some(out))
}

pub fn remove(ctx: &Ctx, entry_id: &str) -> Result<bool> {
    let _g = FileLock::acquire(&ctx.ledger())?;
    let all = read_counted(ctx).0;
    let keep: Vec<Entry> = all
        .iter()
        .filter(|e| e.entry_id != entry_id)
        .cloned()
        .collect();
    if keep.len() == all.len() {
        return Ok(false);
    }
    write_all(ctx, &keep)?;
    Ok(true)
}

/// Two entries sharing a fingerprint but disagreeing on the fix.
pub fn find_contradictions(entries: &[Entry]) -> Vec<Value> {
    let mut by: std::collections::BTreeMap<&str, Vec<&Entry>> = Default::default();
    for e in entries {
        for f in &e.fingerprints {
            by.entry(f.as_str()).or_default().push(e);
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<(i64, String, Value)> = vec![];
    for (fp, group) in by {
        if group.len() < 2 {
            continue;
        }
        for (i, l) in group.iter().enumerate() {
            for r in &group[i + 1..] {
                if l.fix.trim() == r.fix.trim() {
                    continue;
                }
                let key = if l.entry_id <= r.entry_id {
                    (l.entry_id.clone(), r.entry_id.clone())
                } else {
                    (r.entry_id.clone(), l.entry_id.clone())
                };
                if !seen.insert(key) {
                    continue;
                }
                let uses = l.use_count + r.use_count;
                out.push((
                    uses,
                    fp.to_string(),
                    json!({"fingerprint": fp, "entries": [l, r], "uses": uses}),
                ));
            }
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    out.into_iter().map(|x| x.2).collect()
}

/// Dedupe, decay entries nobody confirmed in 90 days, demote one step per new miss, and cap.
/// `demoted` is reported separately from `decayed`: "nobody needed this" and "this did not work"
/// are opposite findings.
pub fn hygiene(ctx: &Ctx, now: DateTime<Utc>) -> Result<Value> {
    let _g = FileLock::acquire(&ctx.ledger())?;
    let (mut all, dupes) = read_counted(ctx);
    let before = all.len();
    let cutoff = now - Duration::days(DECAY_AFTER_DAYS);
    let mut decayed = 0;
    for e in all.iter_mut() {
        let Some(last) = parse_iso(&e.last_used) else {
            continue;
        };
        if last >= cutoff {
            continue;
        }
        let w = weaker(&e.confidence);
        if w != e.confidence {
            e.confidence = w;
            decayed += 1;
        }
    }
    let mut demoted = 0;
    for e in all.iter_mut() {
        if e.miss_count <= e.decayed_at_miss_count {
            continue;
        }
        if (e.miss_count as f64) < (1f64).max(e.use_count as f64 * MISS_RATIO_FOR_DECAY) {
            continue;
        }
        let w = weaker(&e.confidence);
        // One failure costs exactly one confidence step, however many nights hygiene runs.
        e.decayed_at_miss_count = e.miss_count;
        if w != e.confidence {
            e.confidence = w;
            demoted += 1;
        }
    }
    all.sort_by(|a, b| b.last_used.cmp(&a.last_used));
    all.sort_by_key(|e| {
        (
            -(e.use_count - e.miss_count),
            e.trust != "verified",
            conf_rank(&e.confidence),
        )
    });
    let pruned = all.len().saturating_sub(MAX_LEDGER_ENTRIES);
    all.truncate(MAX_LEDGER_ENTRIES);
    if dupes > 0 || decayed > 0 || demoted > 0 || pruned > 0 {
        write_all(ctx, &all)?;
    }
    Ok(json!({
        "before": before, "after": all.len(), "deduped": dupes, "decayed": decayed,
        "demoted": demoted, "pruned": pruned, "contradictions": find_contradictions(&all).len(),
    }))
}

pub fn stats(ctx: &Ctx) -> Value {
    let e = read_entries(ctx);
    json!({
        "total": e.len(),
        "verified": e.iter().filter(|x| x.trust == "verified").count(),
        "high_confidence": e.iter().filter(|x| x.confidence == "high").count(),
        "total_uses": e.iter().map(|x| x.use_count).sum::<i64>(),
        "proven": e.iter().filter(|x| entry_unlocks_fast_path(x)).count(),
        "demoted": e.iter().filter(|x| is_demoted(x)).count(),
        "total_misses": e.iter().map(|x| x.miss_count).sum::<i64>(),
    })
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    fn ctx() -> (tempfile::TempDir, Ctx) {
        let d = tempfile::tempdir().unwrap();
        let c = Ctx::new(d.path());
        (d, c)
    }

    fn entry(p: &str, f: &str, fps: &[&str]) -> Entry {
        Entry::create(
            p,
            f,
            fps.iter().map(|s| s.to_string()).collect(),
            "high",
            "verified",
        )
    }

    #[test]
    fn upsert_dedupes_by_content_and_never_launders_misses() {
        let (_d, c) = ctx();
        upsert(&c, entry("p", "f", &["a"])).unwrap();
        record_miss(&c, &compute_entry_id("p", "f")).unwrap();
        // Re-posting the same pattern+fix (how observed -> verified is promoted) merges.
        let again = upsert(&c, entry("p", "f", &["b"])).unwrap();
        assert_eq!(again.fingerprints, vec!["a", "b"]);
        assert_eq!(
            again.miss_count, 1,
            "a re-POST must not clear a recorded failure"
        );
        assert_eq!(read_entries(&c).len(), 1);
    }

    #[test]
    fn git_merge_shape_reconciles_both_identity_lists_and_survives_conflict_markers() {
        let (_d, c) = ctx();
        let mut a = entry("p", "f", &["fp1"]);
        a.provider_keys = vec!["pd:1".into()];
        a.use_count = 3;
        a.confidence = "medium".into();
        let mut b = entry("p", "f", &["fp2"]);
        b.provider_keys = vec!["pd:2".into()];
        b.use_count = 5;
        b.miss_count = 1;
        let other = entry("q", "g", &["fp9"]);
        let text = format!(
            "<<<<<<< HEAD\n{}\n=======\n{}\n{}\n>>>>>>> theirs\n",
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap(),
            serde_json::to_string(&other).unwrap()
        );
        std::fs::write(c.ledger(), text).unwrap();
        let es = read_entries(&c);
        assert_eq!(es.len(), 2, "4 raw lines (1 shared lesson twice) read as 2");
        let m = es.iter().find(|e| e.pattern == "p").unwrap();
        assert_eq!(m.fingerprints, vec!["fp1", "fp2"]);
        assert_eq!(m.provider_keys, vec!["pd:1", "pd:2"]);
        assert_eq!(m.use_count, 5);
        assert_eq!(m.miss_count, 1);
        assert_eq!(m.confidence, "high", "strongest confidence wins");
    }

    #[test]
    fn reconcile_caps_identity_lists() {
        let (_d, c) = ctx();
        let mut a = entry("p", "f", &[]);
        a.fingerprints = (0..150).map(|i| format!("a{i}")).collect();
        let mut b = entry("p", "f", &[]);
        b.fingerprints = (0..150).map(|i| format!("b{i}")).collect();
        std::fs::write(
            c.ledger(),
            format!(
                "{}\n{}\n",
                serde_json::to_string(&a).unwrap(),
                serde_json::to_string(&b).unwrap()
            ),
        )
        .unwrap();
        let e = &read_entries(&c)[0];
        assert_eq!(e.fingerprints.len(), MAX_KEYS_PER_ENTRY);
        assert_eq!(e.fingerprints.last().unwrap(), "b149", "newest kept");
    }

    #[test]
    fn version_stamp_defaults_and_round_trips() {
        let (_d, c) = ctx();
        std::fs::write(
            c.ledger(),
            concat!(
                r#"{"entry_id":"1","pattern":"p","fix":"f"}"#,
                "\n",
                r#"{"entry_id":"2","pattern":"p2","fix":"f","v":"junk"}"#,
                "\n",
                r#"{"entry_id":"3","pattern":"p3","fix":"f","v":7}"#,
                "\n",
            ),
        )
        .unwrap();
        let es = read_entries(&c);
        assert_eq!(es.iter().map(|e| e.v).collect::<Vec<_>>(), vec![1, 1, 7]);
        assert_eq!(es[0].confidence, "medium");
        assert_eq!(es[0].trust, "observed");
    }

    #[test]
    fn fast_path_needs_all_four_conditions() {
        let mut e = entry("p", "f", &["a"]);
        assert!(!entry_unlocks_fast_path(&e), "never used");
        e.use_count = 1;
        assert!(
            !entry_unlocks_fast_path(&e),
            "one use is vacuous: it counts the incident being judged"
        );
        e.use_count = 2;
        assert!(entry_unlocks_fast_path(&e));
        e.miss_count = 1;
        assert!(!entry_unlocks_fast_path(&e), "a recorded miss revokes it");
        e.miss_count = 0;
        e.trust = "observed".into();
        assert!(!entry_unlocks_fast_path(&e));
        e.trust = "verified".into();
        e.confidence = "medium".into();
        assert!(!entry_unlocks_fast_path(&e));
    }

    #[test]
    fn match_ranks_exact_over_shape_then_trust() {
        let (_d, c) = ctx();
        let mut shape = entry("shape", "f1", &["fp"]);
        shape.use_count = 50;
        let mut exact = Entry::create("exact", "f2", vec!["other".into()], "low", "observed");
        exact.provider_keys = vec!["pd:7".into()];
        upsert(&c, shape).unwrap();
        upsert(&c, exact).unwrap();
        let m = match_entries(&c, "fp", "pd:7", 3);
        assert_eq!(
            m[0].pattern, "exact",
            "exact identity outranks a heavily-used shape hit"
        );
        assert_eq!(m.len(), 2);
        assert!(match_entries(&c, "", "", 3).is_empty());
    }

    #[test]
    fn record_use_binds_identity_so_second_hit_is_exact() {
        let (_d, c) = ctx();
        let e = upsert(&c, entry("p", "f", &["fp"])).unwrap();
        record_use(&c, &e.entry_id, "fp", "pd:9").unwrap();
        let m = match_entries(&c, "zzz", "pd:9", 3);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].use_count, 1);
        assert!(record_use(&c, "nope", "", "").unwrap().is_none());
    }

    #[test]
    fn hygiene_demotes_once_per_miss_and_reports_separately() {
        let (_d, c) = ctx();
        let mut e = entry("p", "f", &["fp"]);
        e.use_count = 2;
        e.miss_count = 1;
        let id = e.entry_id.clone();
        upsert(&c, e).unwrap();
        let now = Utc::now();
        let r = hygiene(&c, now).unwrap();
        assert_eq!(r["demoted"], 1);
        assert_eq!(r["decayed"], 0);
        assert_eq!(read_entries(&c)[0].confidence, "medium");
        // Re-running with no new evidence must not walk it further down.
        let r = hygiene(&c, now).unwrap();
        assert_eq!(r["demoted"], 0);
        assert_eq!(read_entries(&c)[0].confidence, "medium");
        // A new miss costs exactly one more step.
        record_miss(&c, &id).unwrap();
        hygiene(&c, now).unwrap();
        assert_eq!(read_entries(&c)[0].confidence, "low");
        assert_eq!(
            read_entries(&c)[0].trust,
            "verified",
            "trust is never rewritten"
        );
    }

    #[test]
    fn hygiene_decays_stale_and_caps() {
        let (_d, c) = ctx();
        let mut old = entry("old", "f", &["a"]);
        old.last_used = "2020-01-01T00:00:00Z".into();
        upsert(&c, old).unwrap();
        let r = hygiene(&c, Utc::now()).unwrap();
        assert_eq!(r["decayed"], 1);
        assert_eq!(r["demoted"], 0);
        let mut text = String::new();
        for i in 0..(MAX_LEDGER_ENTRIES + 7) {
            text.push_str(&serde_json::to_string(&entry(&format!("p{i}"), "f", &[])).unwrap());
            text.push('\n');
        }
        std::fs::write(c.ledger(), text).unwrap();
        let r = hygiene(&c, Utc::now()).unwrap();
        assert_eq!(r["pruned"], 7);
        assert_eq!(read_entries(&c).len(), MAX_LEDGER_ENTRIES);
    }

    #[test]
    fn prune_order_prefers_entries_that_work_over_entries_that_keep_matching_wrong() {
        let (_d, c) = ctx();
        let mut good = entry("good", "f", &[]);
        good.use_count = 5;
        let mut bad = entry("bad", "f", &[]);
        bad.use_count = 9;
        bad.miss_count = 8;
        bad.decayed_at_miss_count = 8;
        std::fs::write(
            c.ledger(),
            format!(
                "{}\n{}\n",
                serde_json::to_string(&bad).unwrap(),
                serde_json::to_string(&good).unwrap()
            ),
        )
        .unwrap();
        // force a rewrite through hygiene's dedupe path
        let mut dupe = good.clone();
        dupe.use_count = 5;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(c.ledger())
            .unwrap();
        use std::io::Write;
        writeln!(f, "{}", serde_json::to_string(&dupe).unwrap()).unwrap();
        hygiene(&c, Utc::now()).unwrap();
        assert_eq!(read_entries(&c)[0].pattern, "good");
    }

    #[test]
    fn contradictions_found_for_same_fingerprint_different_fix() {
        let a = entry("p1", "restart", &["fp"]);
        let b = entry("p2", "scale up", &["fp"]);
        let c = entry("p3", "restart", &["fp"]);
        let found = find_contradictions(&[a, b, c]);
        assert_eq!(found.len(), 2, "p1/p2 and p2/p3 disagree; p1/p3 agree");
    }

    #[test]
    fn stats_report_proven_and_demoted() {
        let (_d, c) = ctx();
        let mut a = entry("a", "f", &[]);
        a.use_count = 3;
        let mut b = entry("b", "f", &[]);
        b.miss_count = 2;
        upsert(&c, a).unwrap();
        upsert(&c, b).unwrap();
        let s = stats(&c);
        assert_eq!(s["total"], 2);
        assert_eq!(s["proven"], 1);
        assert_eq!(s["demoted"], 1);
        assert_eq!(s["total_misses"], 2);
        assert!(remove(&c, &compute_entry_id("a", "f")).unwrap());
        assert!(!remove(&c, "nope").unwrap());
    }
}
