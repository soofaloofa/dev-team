//! Per-item credit spend: the deterministic half of the conductor's budget check. Sums what an
//! item's sessions burned from the usage store and answers `within`, `exhausted`, `truncated` or
//! `unmetered`. The conductor never estimates spend from a transcript.
//!
//! One credit is `1 / credits_per_usd` dollars (default 100 credits per dollar, i.e. a credit is
//! one cent); the usage store records dollars, priced from the model table.
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

pub const DEFAULT_CREDITS_PER_USD: f64 = 100.0;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SlotSpend {
    pub credits: f64,
    pub turns: u64,
    /// No usage row at all for this slot: its spend is unknown, not zero.
    pub unmetered: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rollup {
    pub slots: BTreeMap<String, SlotSpend>,
    pub total_credits: f64,
    /// Some rows could not be read or priced, so the total may be short.
    pub truncated: bool,
    pub budget: Option<f64>,
    pub remaining: Option<f64>,
    pub verdict: Option<&'static str>,
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

pub fn rollup(
    slots: &[String],
    usage_dir: &Path,
    budget: Option<f64>,
    credits_per_usd: f64,
) -> Result<Rollup> {
    if slots.is_empty() {
        bail!("no slot keys given");
    }
    if let Some(b) = budget {
        // NaN compares false against everything and would fall through to `within`.
        if !b.is_finite() || b <= 0.0 {
            bail!("budget must be a finite positive number, got {b}");
        }
    }
    let mut per: BTreeMap<String, SlotSpend> = BTreeMap::new();
    let mut truncated = false;
    for key in slots {
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid slot key `{key}`");
        }
        let mut s = SlotSpend::default();
        match std::fs::read(usage_dir.join(format!("{key}.jsonl"))) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => s.unmetered = true,
            Err(_) => {
                // Unreadable shard: the total is incomplete, never complete-and-within.
                truncated = true;
                s.unmetered = true;
            }
            Ok(raw) => {
                for line in String::from_utf8_lossy(&raw)
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                {
                    let Ok(row) = serde_json::from_str::<Value>(line) else {
                        truncated = true; // a torn row
                        continue;
                    };
                    s.turns += 1;
                    match row.get("cost_usd").and_then(Value::as_f64) {
                        Some(c) if c.is_finite() && c >= 0.0 => s.credits += c * credits_per_usd,
                        // Unpriced model or corrupt value: not free, so the scan is not complete.
                        _ => truncated = true,
                    }
                }
                if s.turns == 0 {
                    s.unmetered = true;
                }
            }
        }
        per.insert(key.clone(), s);
    }
    let total: f64 = per.values().map(|s| s.credits).sum();
    let (remaining, verdict) = match budget {
        None => (None, None),
        Some(b) => (
            Some(round4(b - total)),
            Some(if total >= b {
                // Monotone: more rows can only add spend.
                "exhausted"
            } else if per.values().any(|s| s.unmetered) {
                "unmetered"
            } else if truncated {
                "truncated"
            } else {
                "within"
            }),
        ),
    };
    Ok(Rollup {
        slots: per,
        total_credits: round4(total),
        truncated,
        budget,
        remaining,
        verdict,
    })
}

impl Rollup {
    pub fn to_json(&self) -> Value {
        let slots: serde_json::Map<String, Value> = self
            .slots
            .iter()
            .map(|(k, s)| {
                let mut o = json!({"credits": round4(s.credits), "turns": s.turns});
                if s.unmetered {
                    o["unmetered"] = json!(true);
                }
                (k.clone(), o)
            })
            .collect();
        let mut v = json!({"slots": slots, "total_credits": self.total_credits, "truncated": self.truncated});
        if let (Some(b), Some(r), Some(vd)) = (self.budget, self.remaining, self.verdict) {
            v["budget"] = json!(b);
            v["remaining"] = json!(r);
            v["verdict"] = json!(vd);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cost: &str) -> String {
        format!(r#"{{"ts":"2026-01-01T00:00:00Z","session_id":"s","cost_usd":{cost}}}"#)
    }
    fn setup(files: &[(&str, Vec<String>)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (k, rows) in files {
            std::fs::write(d.path().join(format!("{k}.jsonl")), rows.join("\n") + "\n").unwrap();
        }
        d
    }
    fn slots(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn within_exhausted_and_totals() {
        let d = setup(&[
            ("a", vec![row("0.10"), row("0.20")]),
            ("b", vec![row("0.05")]),
        ]);
        let r = rollup(&slots(&["a", "b"]), d.path(), Some(100.0), 100.0).unwrap();
        assert_eq!(r.total_credits, 35.0);
        assert_eq!(r.remaining, Some(65.0));
        assert_eq!(r.verdict, Some("within"));
        assert_eq!(r.slots["a"].turns, 2);
        let r = rollup(&slots(&["a", "b"]), d.path(), Some(30.0), 100.0).unwrap();
        assert_eq!(r.verdict, Some("exhausted"));
        // No budget: a plain rollup carries no verdict.
        let r = rollup(&slots(&["a"]), d.path(), None, 100.0).unwrap();
        assert!(r.verdict.is_none() && r.to_json().get("verdict").is_none());
    }

    #[test]
    fn unmetered_beats_within_but_exhausted_beats_unmetered() {
        let d = setup(&[("a", vec![row("0.10")])]);
        let r = rollup(&slots(&["a", "ghost"]), d.path(), Some(100.0), 100.0).unwrap();
        assert_eq!(r.verdict, Some("unmetered"));
        assert!(r.slots["ghost"].unmetered);
        let r = rollup(&slots(&["a", "ghost"]), d.path(), Some(5.0), 100.0).unwrap();
        assert_eq!(r.verdict, Some("exhausted"));
    }

    #[test]
    fn torn_unpriced_and_negative_rows_make_the_scan_truncated() {
        for bad in ["{torn", &row("null"), &row("-1.0")] {
            let d = setup(&[("a", vec![row("0.10"), bad.to_string()])]);
            let r = rollup(&slots(&["a"]), d.path(), Some(100.0), 100.0).unwrap();
            assert!(r.truncated, "{bad}");
            assert_eq!(r.verdict, Some("truncated"), "{bad}");
        }
    }

    #[test]
    fn malformed_arguments_are_errors() {
        let d = setup(&[]);
        assert!(rollup(&[], d.path(), None, 100.0).is_err());
        assert!(rollup(&slots(&["a"]), d.path(), Some(f64::NAN), 100.0).is_err());
        assert!(rollup(&slots(&["a"]), d.path(), Some(0.0), 100.0).is_err());
        assert!(rollup(&slots(&["../x"]), d.path(), None, 100.0).is_err());
    }

    #[test]
    fn reads_what_the_real_usage_store_writes() {
        use crate::usage::{TurnStats, UsageRecord, UsageStore};
        let d = tempfile::tempdir().unwrap();
        let store = UsageStore::new(d.path());
        let stats = TurnStats::new(
            &crate::types::Usage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                ..Default::default()
            },
            10,
            Some("claude-sonnet-4-5"),
        );
        store
            .record(&UsageRecord {
                ts: chrono::Utc::now(),
                session_id: "w1".into(),
                agent: "a".into(),
                backend: "bedrock".into(),
                stats,
            })
            .unwrap();
        let r = rollup(&slots(&["w1"]), d.path(), Some(1000.0), 100.0).unwrap();
        assert_eq!(
            r.total_credits, 300.0,
            "1M input tokens at $3 = 300 credits"
        );
        assert_eq!(r.verdict, Some("within"));
    }
}
