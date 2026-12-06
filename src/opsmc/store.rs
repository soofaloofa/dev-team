//! The dispatch index: claimed signals as incidents with a status grammar enforced at one door
//! (`transition`). Every read-modify-write holds the index lock. A closed incident does not own its
//! signal: a recurrence is claimed as a NEW incident, never a reopening, which is what lets the
//! ledger's fast path pay off on the second occurrence.
use super::*;
use crate::store::{atomic_write, FileLock};
use anyhow::bail;

pub const ST_UNCLAIMED: &str = "unclaimed";
pub const ST_DISPATCHED: &str = "dispatched";
pub const ST_INVESTIGATING: &str = "investigating";
pub const ST_NEEDS_HUMAN: &str = "needs_human";
pub const ST_RESOLVED: &str = "resolved";
pub const ST_ESCALATED: &str = "escalated";
pub const ST_STALE: &str = "stale";

pub const MAX_CLOSED_INCIDENTS: usize = 500;
pub const MAX_PROPOSAL_TEXT_CHARS: usize = 4000;
pub const DEFAULT_PROPOSAL_TTL_SECS: i64 = 24 * 60 * 60;

/// The whole status grammar. `unclaimed -> resolved` is deliberately absent: a resolution
/// asserts an investigation (or at least a claim) happened.
pub fn legal_next(status: &str) -> &'static [&'static str] {
    match status {
        ST_UNCLAIMED => &[ST_DISPATCHED],
        ST_DISPATCHED => &[ST_INVESTIGATING, ST_NEEDS_HUMAN, ST_RESOLVED, ST_STALE],
        ST_INVESTIGATING => &[ST_NEEDS_HUMAN, ST_RESOLVED, ST_ESCALATED, ST_STALE],
        ST_NEEDS_HUMAN => &[ST_INVESTIGATING, ST_RESOLVED, ST_ESCALATED, ST_STALE],
        ST_STALE => &[ST_DISPATCHED, ST_RESOLVED],
        _ => &[],
    }
}

pub const ALL_STATUSES: &[&str] = &[
    ST_UNCLAIMED,
    ST_DISPATCHED,
    ST_INVESTIGATING,
    ST_NEEDS_HUMAN,
    ST_RESOLVED,
    ST_ESCALATED,
    ST_STALE,
];

/// Terminal = no outgoing transition, derived from the grammar rather than hand-listed.
pub fn is_terminal(status: &str) -> bool {
    legal_next(status).is_empty()
}

pub fn is_open(status: &str) -> bool {
    matches!(
        status,
        ST_UNCLAIMED | ST_DISPATCHED | ST_INVESTIGATING | ST_NEEDS_HUMAN
    )
}

fn sweepable(status: &str) -> bool {
    matches!(status, ST_DISPATCHED | ST_INVESTIGATING | ST_NEEDS_HUMAN)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Incident {
    pub incident_id: String,
    pub signal: Signal,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub operating_mode: String,
    #[serde(default)]
    pub claimed_at: String,
    #[serde(default)]
    pub claimed_by: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub ledger_matches: Vec<String>,
    #[serde(default)]
    pub diagnosis: String,
    #[serde(default)]
    pub proposed_action: Option<Value>,
    #[serde(default)]
    pub resolution: String,
    #[serde(default)]
    pub blocked_reason: String,
    #[serde(default)]
    pub last_action: String,
    #[serde(default)]
    pub last_action_at: String,
    #[serde(default)]
    pub verify_after: String,
    #[serde(default)]
    pub verification: String,
    #[serde(default)]
    pub verification_detail: String,
}

impl Incident {
    pub fn is_open(&self) -> bool {
        is_open(&self.status)
    }
}

type Index = std::collections::BTreeMap<String, Incident>;

fn read_index_raw(ctx: &Ctx) -> Result<Index> {
    let text = match std::fs::read_to_string(ctx.index()) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Index::new()),
        Err(e) => return Err(e.into()),
    };
    if text.trim().is_empty() {
        return Ok(Index::new());
    }
    // A document that fails to parse is CORRUPT, not empty: a mutation rewrites the whole file, so
    // treating it as empty would destroy every incident.
    serde_json::from_str(&text).map_err(|e| {
        anyhow!(
            "dispatch index is corrupt ({e}); refusing to overwrite {}",
            ctx.index().display()
        )
    })
}

fn write_index(ctx: &Ctx, ix: &Index) -> Result<()> {
    atomic_write(&ctx.index(), serde_json::to_string_pretty(ix)?.as_bytes())
}

pub fn read_index(ctx: &Ctx) -> Index {
    read_index_raw(ctx).unwrap_or_default()
}

fn next_id(ix: &Index) -> String {
    let n = ix
        .keys()
        .filter_map(|k| k.strip_prefix("INV-").and_then(|x| x.parse::<u64>().ok()))
        .max()
        .unwrap_or(0);
    format!("INV-{}", n + 1)
}

/// Claim a signal. `None` when an OPEN incident already owns it (that dedupe is what stops two
/// heartbeats double-investigating one alarm). A `stale` incident is re-dispatched under the same
/// id; a closed one is ignored, so the recurrence becomes a fresh incident.
pub fn claim(ctx: &Ctx, signal: &Signal, mode: &str, by: &str) -> Result<Option<Incident>> {
    let _g = FileLock::acquire(&ctx.index())?;
    let mut ix = read_index_raw(ctx)?;
    for inc in ix.values_mut() {
        if inc.signal.id != signal.id {
            continue;
        }
        if inc.status == ST_STALE {
            inc.status = ST_DISPATCHED.into();
            inc.operating_mode = mode.into();
            inc.updated_at = now_iso();
            inc.signal = signal.clone();
            let out = inc.clone();
            write_index(ctx, &ix)?;
            return Ok(Some(out));
        }
        if is_terminal(&inc.status) {
            continue;
        }
        return Ok(None);
    }
    let id = next_id(&ix);
    let now = now_iso();
    let inc = Incident {
        incident_id: id.clone(),
        signal: signal.clone(),
        status: ST_DISPATCHED.into(),
        operating_mode: mode.into(),
        claimed_at: now.clone(),
        claimed_by: if by == "operator" {
            "operator"
        } else {
            "heartbeat"
        }
        .into(),
        updated_at: now,
        ledger_matches: vec![],
        diagnosis: String::new(),
        proposed_action: None,
        resolution: String::new(),
        blocked_reason: String::new(),
        last_action: String::new(),
        last_action_at: String::new(),
        verify_after: String::new(),
        verification: String::new(),
        verification_detail: String::new(),
    };
    ix.insert(id, inc.clone());
    write_index(ctx, &ix)?;
    Ok(Some(inc))
}

/// Field updates applied by `transition` / `update_fields` (only these are writable).
#[derive(Debug, Default, Clone)]
pub struct Update {
    pub diagnosis: Option<String>,
    pub resolution: Option<String>,
    pub blocked_reason: Option<String>,
    pub ledger_matches: Option<Vec<String>>,
    pub proposed_action: Option<Option<Value>>,
    pub last_action: Option<String>,
    pub last_action_at: Option<String>,
    pub verify_after: Option<String>,
    pub verification: Option<String>,
    pub verification_detail: Option<String>,
}

fn apply(inc: &mut Incident, u: Update) {
    macro_rules! set {
        ($($f:ident),*) => { $( if let Some(v) = u.$f { inc.$f = v; } )* };
    }
    set!(
        diagnosis,
        resolution,
        blocked_reason,
        ledger_matches,
        proposed_action,
        last_action,
        last_action_at,
        verify_after,
        verification,
        verification_detail
    );
}

/// The only door for status changes: an illegal move is an error, never a silent write.
pub fn transition(ctx: &Ctx, id: &str, new_status: Option<&str>, u: Update) -> Result<Incident> {
    let out = {
        let _g = FileLock::acquire(&ctx.index())?;
        let mut ix = read_index_raw(ctx)?;
        let Some(inc) = ix.get_mut(id) else {
            bail!("unknown incident {id}");
        };
        if let Some(ns) = new_status {
            if ns != inc.status {
                if !legal_next(&inc.status).contains(&ns) {
                    bail!("illegal transition {:?} -> {:?} for {id}", inc.status, ns);
                }
                inc.status = ns.into();
            }
        }
        apply(inc, u);
        inc.updated_at = now_iso();
        let out = inc.clone();
        write_index(ctx, &ix)?;
        out
    };
    if is_terminal(&out.status) {
        let _ = write_log(ctx, &out, &out.diagnosis, &out.resolution, "");
    }
    Ok(out)
}

pub fn update_fields(ctx: &Ctx, id: &str, u: Update) -> Result<Incident> {
    transition(ctx, id, None, u)
}

/// Release investigations idle past their window to `stale`. `needs_human` gets a longer window of
/// its own (default 6x): waiting on a person is slower than an agent dying, but an abandoned
/// question must not pin a signal forever.
pub fn sweep_stale(
    ctx: &Ctx,
    stale_after: i64,
    needs_human_after: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Vec<String>> {
    let nh = needs_human_after.unwrap_or(stale_after * NEEDS_HUMAN_MULTIPLIER);
    let _g = FileLock::acquire(&ctx.index())?;
    let mut ix = read_index_raw(ctx)?;
    let mut released = vec![];
    for (id, inc) in ix.iter_mut() {
        if !sweepable(&inc.status) {
            continue;
        }
        let threshold = if inc.status == ST_NEEDS_HUMAN {
            nh
        } else {
            stale_after
        };
        let Some(seen) = parse_iso(&inc.updated_at) else {
            continue;
        };
        if (now - seen).num_seconds() < threshold {
            continue;
        }
        inc.status = ST_STALE.into();
        inc.updated_at = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        released.push(id.clone());
    }
    if !released.is_empty() {
        write_index(ctx, &ix)?;
    }
    Ok(released)
}

pub fn open_incidents(ctx: &Ctx) -> Vec<Incident> {
    let mut v: Vec<Incident> = read_index(ctx)
        .into_values()
        .filter(|i| i.is_open())
        .collect();
    v.sort_by(|a, b| {
        b.claimed_at
            .cmp(&a.claimed_at)
            .then(b.incident_id.cmp(&a.incident_id))
    });
    v
}

pub fn counts_by_status(ctx: &Ctx) -> std::collections::BTreeMap<String, usize> {
    let mut m = std::collections::BTreeMap::new();
    for i in read_index(ctx).values() {
        *m.entry(i.status.clone()).or_insert(0) += 1;
    }
    m
}

/// Retire the oldest CLOSED incidents beyond `keep` (by when they closed). Open work is never
/// pruned at any age. Investigation logs are separate files and untouched.
pub fn prune_closed(ctx: &Ctx, keep: usize) -> Result<usize> {
    let _g = FileLock::acquire(&ctx.index())?;
    let mut ix = read_index_raw(ctx)?;
    let mut closed: Vec<(String, String)> = ix
        .values()
        .filter(|i| is_terminal(&i.status))
        .map(|i| (i.updated_at.clone(), i.incident_id.clone()))
        .collect();
    if closed.len() <= keep {
        return Ok(0);
    }
    closed.sort_by(|a, b| b.cmp(a));
    let drop: Vec<String> = closed[keep..].iter().map(|c| c.1.clone()).collect();
    for d in &drop {
        ix.remove(d);
    }
    write_index(ctx, &ix)?;
    Ok(drop.len())
}

// ------------------------------------------------------------------------------------- logs

/// Incident ids are written into file names: only `INV-<digits>` is accepted.
pub fn valid_incident_id(id: &str) -> bool {
    id.strip_prefix("INV-")
        .is_some_and(|n| !n.is_empty() && n.len() <= 12 && n.bytes().all(|b| b.is_ascii_digit()))
}

pub fn log_path(ctx: &Ctx, id: &str) -> Result<PathBuf> {
    if !valid_incident_id(id) {
        bail!("invalid incident id {id:?}");
    }
    Ok(ctx.logs().join(format!("{id}.md")))
}

fn verification_line(i: &Incident) -> String {
    if i.verification.is_empty() {
        return String::new();
    }
    let detail = crate::redact::redact(&i.verification_detail);
    match i.verification.as_str() {
        VERIFY_NOT_CHECKABLE => format!("> **Verification:** the `{}` was accepted by the provider, but this cannot observe whether it took effect. Treat it as sent, not as confirmed.\n", i.last_action),
        VERIFY_PENDING | VERIFY_UNKNOWN => format!("> **Verification:** NOT CONFIRMED. The `{}` was accepted by the provider and this incident closed before a re-read could say whether the condition changed. {}\n", i.last_action, detail),
        VERIFY_STILL_FIRING => format!("> **Verification: the signal was STILL FIRING after this action.** {}\n", if detail.is_empty() { "The provider accepted the request; the condition did not change." } else { &detail }),
        _ => format!("> **Verification:** confirmed. {}\n", if detail.is_empty() { "The signal is no longer firing." } else { &detail }),
    }
}

/// The investigation log / postmortem. It is a redaction sink: everything written passes the redactor.
pub fn write_log(
    ctx: &Ctx,
    i: &Incident,
    diagnosis: &str,
    actions: &str,
    next_steps: &str,
) -> Result<PathBuf> {
    let path = log_path(ctx, &i.incident_id)?;
    let matched: String = i
        .ledger_matches
        .iter()
        .map(|m| format!("- `{}`\n", crate::redact::redact(m)))
        .collect();
    let body = format!(
        "# {} - {}\n\n- Status: {}\n- Source: {}\n- Severity: {}\n- Fingerprint: {}\n- Mode: {}\n- Claimed: {}\n- Updated: {}\n\n{}## Ledger matches\n{}\n## Diagnosis\n{}\n\n## Actions\n{}\n\n## Next steps\n{}\n",
        i.incident_id,
        crate::redact::redact(&i.signal.title),
        i.status,
        i.signal.source,
        i.signal.severity,
        i.signal.fingerprint,
        i.operating_mode,
        i.claimed_at,
        i.updated_at,
        verification_line(i),
        if matched.is_empty() { "(none)\n".to_string() } else { matched },
        crate::redact::redact(diagnosis),
        crate::redact::redact(actions),
        crate::redact::redact(next_steps),
    );
    atomic_write(&path, body.as_bytes())?;
    Ok(path)
}

pub fn read_log(ctx: &Ctx, id: &str) -> String {
    log_path(ctx, id)
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------- proposals

/// Draft an action for a person to approve. The approval binds to the digest of the exact terms.
pub fn propose_action(
    ctx: &Ctx,
    id: &str,
    action: &str,
    sink: &str,
    note: &str,
    duration: Option<i64>,
    ttl: i64,
) -> Result<Incident> {
    if !VALID_ACTIONS.contains(&action) {
        bail!("unknown action {action:?}");
    }
    let sink = sink.trim();
    if sink.is_empty() {
        bail!("a proposal must name the sink it would act through");
    }
    let note: String = note.trim().chars().take(MAX_PROPOSAL_TEXT_CHARS).collect();
    let duration = if EXPIRING_ACTIONS.contains(&action) {
        Some(resolve_silence_secs(duration.map(Value::from).as_ref()))
    } else {
        None
    };
    let now = now_iso();
    let p = json!({
        "state": "pending", "action": action, "sink": sink, "note": note, "duration_secs": duration,
        "digest": proposal_digest(action, sink, &note, duration),
        "proposed_at": now, "expires_at": iso_after(&now, ttl.max(1)), "decided_at": "",
    });
    update_fields(
        ctx,
        id,
        Update {
            proposed_action: Some(Some(p)),
            ..Default::default()
        },
    )
}

/// Decide a pending proposal as a compare-and-set under the index lock: an approval carries the
/// digest it saw and is refused if the stored draft changed or already left `pending`.
pub fn decide_proposal(ctx: &Ctx, id: &str, approve: bool, digest: &str) -> Result<Value> {
    let _g = FileLock::acquire(&ctx.index())?;
    let mut ix = read_index_raw(ctx)?;
    let Some(inc) = ix.get_mut(id) else {
        bail!("unknown incident {id}")
    };
    let Some(mut p) = inc.proposed_action.clone() else {
        return Ok(json!({"ok": false, "reason": "no proposal on this incident"}));
    };
    let state = p
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if state != "pending" {
        return Ok(
            json!({"ok": false, "reason": format!("proposal is already {state:?}"), "proposal": p}),
        );
    }
    let expired = p
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(parse_iso)
        .is_some_and(|t| t <= Utc::now());
    if expired {
        p["state"] = "expired".into();
        inc.proposed_action = Some(p.clone());
        write_index(ctx, &ix)?;
        return Ok(json!({"ok": false, "reason": "proposal expired", "proposal": p}));
    }
    if approve {
        let stored = p.get("digest").and_then(Value::as_str).unwrap_or("");
        if digest.is_empty() || digest != stored {
            return Ok(
                json!({"ok": false, "reason": "digest mismatch: the draft changed since you read it", "proposal": p}),
            );
        }
    }
    p["state"] = if approve { "approved" } else { "rejected" }.into();
    p["decided_at"] = now_iso().into();
    inc.proposed_action = Some(p.clone());
    inc.updated_at = now_iso();
    write_index(ctx, &ix)?;
    Ok(json!({"ok": true, "proposal": p}))
}

/// Mark pending proposals past their TTL as expired; returns the incident ids touched.
pub fn expire_stale_proposals(ctx: &Ctx, now: DateTime<Utc>) -> Result<Vec<String>> {
    let _g = FileLock::acquire(&ctx.index())?;
    let mut ix = read_index_raw(ctx)?;
    let mut out = vec![];
    for (id, inc) in ix.iter_mut() {
        let Some(p) = inc.proposed_action.as_mut() else {
            continue;
        };
        if p.get("state").and_then(Value::as_str) != Some("pending") {
            continue;
        }
        if p.get("expires_at")
            .and_then(Value::as_str)
            .and_then(parse_iso)
            .is_some_and(|t| t <= now)
        {
            p["state"] = "expired".into();
            out.push(id.clone());
        }
    }
    if !out.is_empty() {
        write_index(ctx, &ix)?;
    }
    Ok(out)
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

    fn sig(id: &str) -> Signal {
        Signal::create("cw", id, "Orders DLQ depth")
    }

    #[test]
    fn grammar_matches_the_spec() {
        assert!(legal_next("unclaimed") == ["dispatched"]);
        assert!(!legal_next("unclaimed").contains(&"resolved"));
        assert!(
            legal_next("dispatched").contains(&"resolved"),
            "signal cleared before the first turn"
        );
        assert!(legal_next("stale").contains(&"resolved"));
        assert!(legal_next("needs_human").contains(&"stale"));
        assert!(is_terminal("resolved") && is_terminal("escalated"));
        assert!(!is_terminal("stale") && !is_terminal("needs_human"));
        for s in ALL_STATUSES {
            assert_eq!(is_terminal(s), legal_next(s).is_empty());
        }
    }

    #[test]
    fn claim_dedupes_open_and_reclaims_closed_as_new_incident() {
        let (_d, c) = ctx();
        let s = sig("1");
        let a = claim(&c, &s, "observe", "heartbeat").unwrap().unwrap();
        assert_eq!(a.incident_id, "INV-1");
        assert!(
            claim(&c, &s, "observe", "heartbeat").unwrap().is_none(),
            "open incident owns its signal"
        );
        transition(&c, "INV-1", Some(ST_NEEDS_HUMAN), Update::default()).unwrap();
        assert!(
            claim(&c, &s, "observe", "heartbeat").unwrap().is_none(),
            "needs_human is waiting, not closed"
        );
        transition(
            &c,
            "INV-1",
            Some(ST_RESOLVED),
            Update {
                resolution: Some("fixed".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let b = claim(&c, &s, "observe", "heartbeat").unwrap().unwrap();
        assert_eq!(b.incident_id, "INV-2", "recurrence is a new incident");
        assert_eq!(
            read_index(&c)["INV-1"].status,
            ST_RESOLVED,
            "the first keeps its diagnosis"
        );
    }

    #[test]
    fn stale_incident_is_redispatched_under_the_same_id() {
        let (_d, c) = ctx();
        let s = sig("1");
        claim(&c, &s, "observe", "heartbeat").unwrap();
        let old = Utc::now() + chrono::Duration::hours(3);
        assert_eq!(sweep_stale(&c, 7200, None, old).unwrap(), vec!["INV-1"]);
        let again = claim(&c, &s, "propose", "heartbeat").unwrap().unwrap();
        assert_eq!(again.incident_id, "INV-1");
        assert_eq!(again.status, ST_DISPATCHED);
        assert_eq!(again.operating_mode, "propose");
    }

    #[test]
    fn illegal_transition_is_refused_and_writes_nothing() {
        let (_d, c) = ctx();
        claim(&c, &sig("1"), "observe", "heartbeat").unwrap();
        let before = read_index(&c);
        assert!(transition(&c, "INV-1", Some(ST_ESCALATED), Update::default()).is_err());
        assert_eq!(read_index(&c), before);
        assert!(transition(&c, "INV-9", Some(ST_RESOLVED), Update::default()).is_err());
    }

    #[test]
    fn needs_human_gets_a_longer_window() {
        let (_d, c) = ctx();
        claim(&c, &sig("1"), "observe", "heartbeat").unwrap();
        claim(&c, &sig("2"), "observe", "heartbeat").unwrap();
        transition(&c, "INV-2", Some(ST_NEEDS_HUMAN), Update::default()).unwrap();
        let t = Utc::now() + chrono::Duration::hours(3);
        assert_eq!(
            sweep_stale(&c, 7200, None, t).unwrap(),
            vec!["INV-1"],
            "working window 2h, parked 12h"
        );
        let t = Utc::now() + chrono::Duration::hours(13);
        assert_eq!(sweep_stale(&c, 7200, None, t).unwrap(), vec!["INV-2"]);
        // an explicit window overrides the derived one
        claim(&c, &sig("3"), "observe", "heartbeat").unwrap();
        transition(&c, "INV-3", Some(ST_NEEDS_HUMAN), Update::default()).unwrap();
        let t = Utc::now() + chrono::Duration::hours(2);
        assert_eq!(sweep_stale(&c, 7200, Some(3600), t).unwrap(), vec!["INV-3"]);
    }

    #[test]
    fn corrupt_index_is_refused_not_overwritten() {
        let (_d, c) = ctx();
        std::fs::create_dir_all(&c.root).unwrap();
        std::fs::write(c.index(), "{oops").unwrap();
        assert!(claim(&c, &sig("1"), "observe", "heartbeat").is_err());
        assert_eq!(std::fs::read_to_string(c.index()).unwrap(), "{oops");
    }

    #[test]
    fn prune_closed_keeps_open_work_at_any_age() {
        let (_d, c) = ctx();
        for i in 0..5 {
            claim(&c, &sig(&i.to_string()), "observe", "heartbeat").unwrap();
        }
        for i in 1..=3 {
            transition(
                &c,
                &format!("INV-{i}"),
                Some(ST_RESOLVED),
                Update::default(),
            )
            .unwrap();
        }
        assert_eq!(prune_closed(&c, 1).unwrap(), 2);
        let ix = read_index(&c);
        assert_eq!(ix.len(), 3);
        assert!(
            ix.contains_key("INV-4") && ix.contains_key("INV-5"),
            "open incidents survive"
        );
        assert_eq!(prune_closed(&c, 5).unwrap(), 0);
    }

    #[test]
    fn closing_writes_a_redacted_postmortem_and_ids_are_validated() {
        let (_d, c) = ctx();
        claim(&c, &sig("1"), "observe", "heartbeat").unwrap();
        transition(
            &c,
            "INV-1",
            Some(ST_RESOLVED),
            Update {
                resolution: Some("rotated key AKIAABCDEFGHIJKLMNOP and restarted".into()),
                verification: Some(VERIFY_STILL_FIRING.into()),
                last_action: Some("silence".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let log = read_log(&c, "INV-1");
        assert!(log.contains("INV-1"));
        assert!(
            !log.contains("AKIAABCDEFGHIJKLMNOP"),
            "log is a redaction sink: {log}"
        );
        assert!(log.contains("STILL FIRING"));
        assert!(log_path(&c, "../etc/passwd").is_err());
        assert!(log_path(&c, "INV-").is_err());
        assert!(read_log(&c, "bad").is_empty());
    }

    #[test]
    fn proposal_approval_is_digest_bound_and_one_shot() {
        let (_d, c) = ctx();
        claim(&c, &sig("1"), "propose", "heartbeat").unwrap();
        assert!(propose_action(&c, "INV-1", "reboot", "cw", "", None, 60).is_err());
        assert!(propose_action(&c, "INV-1", "ack", "  ", "", None, 60).is_err());
        let inc = propose_action(
            &c,
            "INV-1",
            "silence",
            "cw",
            "noisy",
            Some(999_999_999),
            3600,
        )
        .unwrap();
        let p = inc.proposed_action.unwrap();
        assert_eq!(
            p["duration_secs"], MAX_SILENCE_SECS,
            "silence is clamped at the proposal too"
        );
        let digest = p["digest"].as_str().unwrap().to_string();
        let bad = decide_proposal(&c, "INV-1", true, "deadbeef").unwrap();
        assert_eq!(bad["ok"], false);
        assert!(bad["reason"].as_str().unwrap().contains("digest"));
        assert_eq!(
            decide_proposal(&c, "INV-1", true, "").unwrap()["ok"],
            false,
            "approval needs the digest"
        );
        let ok = decide_proposal(&c, "INV-1", true, &digest).unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["proposal"]["state"], "approved");
        let again = decide_proposal(&c, "INV-1", false, "").unwrap();
        assert_eq!(again["ok"], false, "already decided");
    }

    #[test]
    fn expired_proposals_cannot_be_approved() {
        let (_d, c) = ctx();
        claim(&c, &sig("1"), "propose", "heartbeat").unwrap();
        let inc = propose_action(&c, "INV-1", "ack", "cw", "x", None, 1).unwrap();
        let digest = inc.proposed_action.unwrap()["digest"]
            .as_str()
            .unwrap()
            .to_string();
        let later = Utc::now() + chrono::Duration::seconds(5);
        assert_eq!(expire_stale_proposals(&c, later).unwrap(), vec!["INV-1"]);
        let r = decide_proposal(&c, "INV-1", true, &digest).unwrap();
        assert_eq!(r["ok"], false);
    }
}
