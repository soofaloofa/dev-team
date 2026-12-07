//! Local-only metrics: counters, gauges and histograms appended as JSONL shards under
//! `<home>/metrics/metrics-YYYY-MM-DD-<pid>.jsonl`. Nothing leaves the host (there is no beacon
//! and no exporter). Recording is on by default, bounded by `retention_days` and `max_total_mb`
//! (`[telemetry]` in config.toml), pinned off by `DO_NOT_TRACK` / `DEV_TEAM_TELEMETRY=0`, and
//! every call is a best-effort no-op that can never fail its caller.
//!
//! Guardrails (low-cardinality contract): names live in the `devteam.` namespace; at most 8
//! attributes; attribute values over 48 characters, or shaped like paths, URLs, UUIDs or long
//! hex ids, are dropped (the point is still recorded); surviving values are redacted.
use crate::memcfg::TelemetrySettings;
use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const NS: &str = "devteam.";
const MAX_ATTRS: usize = 8;
const MAX_VALUE: usize = 48;
const PRUNE_EVERY_SECS: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Counter,
    Gauge,
    Histogram,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub ts: DateTime<Utc>,
    pub name: String,
    pub kind: Kind,
    pub value: f64,
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Metrics {
    dir: PathBuf,
    enabled: bool,
    retention_days: i64,
    max_total_bytes: u64,
}

fn valid_ident(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.')
}

pub fn validate_name(name: &str) -> bool {
    name.starts_with(NS) && name.len() > NS.len() && valid_ident(name, 64)
}

fn high_cardinality(v: &str) -> bool {
    if v.chars().count() > MAX_VALUE || v.contains('/') || v.contains('\\') || v.contains("://") {
        return true;
    }
    let compact: String = v.chars().filter(|c| *c != '-').collect();
    compact.len() >= 16 && compact.chars().all(|c| c.is_ascii_hexdigit())
}

/// Attributes that pass the contract, redacted, at most [`MAX_ATTRS`].
pub fn clean_attrs(attrs: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in attrs {
        if out.len() >= MAX_ATTRS {
            break;
        }
        if !valid_ident(k, 32) || high_cardinality(v) {
            continue;
        }
        out.insert((*k).to_string(), crate::redact::redact(v));
    }
    out
}

fn shard_date(name: &str) -> Option<NaiveDate> {
    let rest = name.strip_prefix("metrics-")?;
    NaiveDate::parse_from_str(rest.get(..10)?, "%Y-%m-%d").ok()
}

impl Metrics {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self::with_settings(dir, &TelemetrySettings::default())
    }
    pub fn with_settings(dir: impl Into<PathBuf>, s: &TelemetrySettings) -> Self {
        Self {
            dir: dir.into(),
            enabled: s.enabled && crate::memcfg::env_pin().is_none(),
            retention_days: s.retention_days,
            max_total_bytes: s.max_total_mb.saturating_mul(1024 * 1024),
        }
    }
    /// `<home>/metrics` with the configured settings.
    pub fn default_location() -> Self {
        Self::with_settings(
            crate::paths::home().join("metrics"),
            &TelemetrySettings::load(),
        )
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    fn shard_path(&self, now: DateTime<Utc>) -> PathBuf {
        self.dir.join(format!(
            "metrics-{}-{}.jsonl",
            now.format("%Y-%m-%d"),
            std::process::id()
        ))
    }

    /// Record one point. Returns whether it was written. Never errors.
    pub fn record(&self, name: &str, kind: Kind, value: f64, attrs: &[(&str, &str)]) -> bool {
        self.record_at(Utc::now(), name, kind, value, attrs)
    }

    pub fn record_at(
        &self,
        now: DateTime<Utc>,
        name: &str,
        kind: Kind,
        value: f64,
        attrs: &[(&str, &str)],
    ) -> bool {
        if !self.enabled || !validate_name(name) || !value.is_finite() {
            return false;
        }
        let p = Point {
            ts: now,
            name: name.into(),
            kind,
            value,
            attrs: clean_attrs(attrs),
        };
        let Ok(line) = serde_json::to_string(&p) else {
            return false;
        };
        let r = (|| -> std::io::Result<()> {
            crate::filemode::ensure_private_dir(&self.dir)?;
            let mut f = crate::filemode::open_append_private(&self.shard_path(now))?;
            f.write_all(format!("{line}\n").as_bytes())
        })();
        if r.is_err() {
            return false;
        }
        self.maybe_prune(now);
        true
    }

    pub fn counter(&self, name: &str, by: f64, attrs: &[(&str, &str)]) {
        self.record(name, Kind::Counter, by, attrs);
    }
    pub fn histogram(&self, name: &str, v: f64, attrs: &[(&str, &str)]) {
        self.record(name, Kind::Histogram, v, attrs);
    }
    pub fn gauge(&self, name: &str, v: f64, attrs: &[(&str, &str)]) {
        self.record(name, Kind::Gauge, v, attrs);
    }

    /// One finished turn: count, duration, tokens, cost.
    pub fn record_turn(&self, st: &crate::usage::TurnStats, agent: &str, backend: &str) {
        if !self.enabled {
            return;
        }
        let model = st.model.as_deref().unwrap_or("unknown");
        let a = [("agent", agent), ("backend", backend), ("model", model)];
        self.counter("devteam.turn.count", 1.0, &a);
        self.histogram("devteam.turn.duration_ms", st.duration_ms as f64, &a);
        self.counter("devteam.tokens.input", st.input_tokens as f64, &a);
        self.counter("devteam.tokens.output", st.output_tokens as f64, &a);
        if let Some(c) = st.cost_usd {
            self.counter("devteam.cost.usd", c, &a);
        }
    }

    /// One tool call. `tool` is bucketed (`mcp__*` -> `mcp`) to keep cardinality bounded.
    pub fn record_tool(&self, tool: &str, is_error: bool, duration_ms: u64) {
        crate::gwctl::note_tool();
        if !self.enabled {
            return;
        }
        let bucket = if tool.starts_with("mcp__") {
            "mcp"
        } else {
            tool
        };
        let a = [
            ("tool", bucket),
            ("outcome", if is_error { "error" } else { "ok" }),
        ];
        self.counter("devteam.tool.calls", 1.0, &a);
        self.histogram("devteam.tool.duration_ms", duration_ms as f64, &a);
    }

    fn shards(&self) -> Vec<(PathBuf, NaiveDate, u64)> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return vec![];
        };
        let mut v: Vec<_> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                let d = shard_date(&name)?;
                name.ends_with(".jsonl")
                    .then(|| (e.path(), d, e.metadata().map(|m| m.len()).unwrap_or(0)))
            })
            .collect();
        v.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        v
    }

    fn maybe_prune(&self, now: DateTime<Utc>) {
        let stamp = self.dir.join(".last-prune");
        let due = std::fs::metadata(&stamp)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|e| e.as_secs() >= PRUNE_EVERY_SECS)
            .unwrap_or(true);
        if due {
            let _ = std::fs::write(&stamp, b"");
            let _ = self.prune(now);
        }
    }

    /// Delete shards older than the retention window, then oldest-first while the directory is
    /// over its size cap. Today's shards are never removed (a live writer may own them).
    /// Returns the number of shards removed. `0` for either limit means unlimited.
    pub fn prune(&self, now: DateTime<Utc>) -> Result<usize> {
        let today = now.date_naive();
        let mut removed = 0;
        let mut left: Vec<(PathBuf, NaiveDate, u64)> = vec![];
        for (p, d, n) in self.shards() {
            let expired =
                self.retention_days > 0 && d < today - Duration::days(self.retention_days);
            if expired && d < today && std::fs::remove_file(&p).is_ok() {
                removed += 1;
            } else {
                left.push((p, d, n));
            }
        }
        if self.max_total_bytes > 0 {
            let mut total: u64 = left.iter().map(|x| x.2).sum();
            for (p, d, n) in &left {
                if total <= self.max_total_bytes {
                    break;
                }
                if *d < today && std::fs::remove_file(p).is_ok() {
                    total -= n;
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    /// Points of the last `days` days (0 = all), oldest first.
    pub fn read(&self, days: i64, now: DateTime<Utc>) -> Vec<Point> {
        let cutoff = (days > 0).then(|| crate::store::days_before(now, days));
        let mut out: Vec<Point> = vec![];
        for (p, d, _) in self.shards() {
            if cutoff.is_some_and(|c| d < c.date_naive()) {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            out.extend(
                text.lines()
                    .filter_map(|l| serde_json::from_str::<Point>(l).ok())
                    .filter(|pt| cutoff.is_none_or(|c| pt.ts >= c)),
            );
        }
        out.sort_by_key(|p| p.ts);
        out
    }

    pub fn disk_bytes(&self) -> u64 {
        self.shards().iter().map(|s| s.2).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub name: String,
    pub kind: Kind,
    /// Value of the `--by` attribute, or empty.
    pub group: String,
    pub count: usize,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    pub avg: f64,
    pub last: f64,
}

/// Aggregate points by metric name (and optionally one attribute).
pub fn aggregate(points: &[Point], by: Option<&str>) -> Vec<Row> {
    let mut m: BTreeMap<(String, String), Row> = BTreeMap::new();
    for p in points {
        let g = by.and_then(|k| p.attrs.get(k).cloned()).unwrap_or_default();
        let r = m.entry((p.name.clone(), g.clone())).or_insert(Row {
            name: p.name.clone(),
            kind: p.kind,
            group: g,
            count: 0,
            sum: 0.0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            avg: 0.0,
            last: 0.0,
        });
        r.count += 1;
        r.sum += p.value;
        r.min = r.min.min(p.value);
        r.max = r.max.max(p.value);
        r.last = p.value;
    }
    m.into_values()
        .map(|mut r| {
            r.avg = r.sum / r.count as f64;
            r
        })
        .collect()
}

fn num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v:.3}")
    }
}

pub fn render_report(rows: &[Row], by: Option<&str>, json: bool) -> String {
    if json {
        return serde_json::to_string_pretty(&serde_json::json!({"by": by, "metrics": rows}))
            .unwrap_or_default();
    }
    if rows.is_empty() {
        return "no metrics recorded".into();
    }
    let mut out = String::new();
    for r in rows {
        let g = if r.group.is_empty() {
            String::new()
        } else {
            format!(" [{}={}]", by.unwrap_or("?"), r.group)
        };
        let detail = match r.kind {
            Kind::Counter => format!("total {} over {} point(s)", num(r.sum), r.count),
            Kind::Gauge => format!(
                "last {} (min {} max {})",
                num(r.last),
                num(r.min),
                num(r.max)
            ),
            Kind::Histogram => format!(
                "n={} avg {} min {} max {}",
                r.count,
                num(r.avg),
                num(r.min),
                num(r.max)
            ),
        };
        out.push_str(&format!("{}{g}  {detail}\n", r.name));
    }
    out
}

/// `metrics status`: what is on, where, and how big.
pub fn status(m: &Metrics, s: &TelemetrySettings) -> Value {
    serde_json::json!({
        "enabled": m.enabled(),
        "config_enabled": s.enabled,
        "pinned_off_by": crate::memcfg::env_pin(),
        "dir": m.dir().display().to_string(),
        "retention_days": s.retention_days,
        "max_total_mb": s.max_total_mb,
        "disk_bytes": m.disk_bytes(),
        "exports": "none (local only)",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() -> TelemetrySettings {
        TelemetrySettings {
            enabled: true,
            retention_days: 30,
            max_total_mb: 100,
        }
    }

    // `with_settings` consults the process environment pins; tests that need recording use a
    // struct literal so a developer's DO_NOT_TRACK does not fail them.
    fn m(dir: &Path) -> Metrics {
        Metrics {
            dir: dir.into(),
            enabled: true,
            retention_days: 30,
            max_total_bytes: 100 << 20,
        }
    }

    #[test]
    fn guardrails() {
        assert!(validate_name("devteam.turn.count"));
        for bad in ["turn.count", "devteam.", "devteam.Bad", "devteam.a b"] {
            assert!(!validate_name(bad), "{bad}");
        }
        let a = clean_attrs(&[
            ("model", "claude-x"),
            ("path", "/etc/passwd"),
            ("id", "123e4567-e89b-12d3-a456-426614174000"),
            ("Bad Key", "v"),
            ("long", &"x".repeat(60)),
        ]);
        assert_eq!(a.keys().collect::<Vec<_>>(), vec!["model"]);
        let many: Vec<(String, String)> = (0..20).map(|i| (format!("k{i}"), "v".into())).collect();
        let refs: Vec<(&str, &str)> = many.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(clean_attrs(&refs).len(), MAX_ATTRS);
    }

    #[test]
    fn records_aggregates_and_reports() {
        let d = tempfile::tempdir().unwrap();
        let mt = m(d.path());
        assert!(mt.record(
            "devteam.turn.count",
            Kind::Counter,
            1.0,
            &[("agent", "dev")]
        ));
        mt.counter("devteam.turn.count", 2.0, &[("agent", "ops")]);
        mt.histogram("devteam.turn.duration_ms", 100.0, &[]);
        mt.histogram("devteam.turn.duration_ms", 300.0, &[]);
        assert!(!mt.record("other.name", Kind::Counter, 1.0, &[]));
        assert!(!mt.record("devteam.x", Kind::Gauge, f64::NAN, &[]));
        let pts = mt.read(7, Utc::now());
        assert_eq!(pts.len(), 4);
        let rows = aggregate(&pts, None);
        let tc = rows
            .iter()
            .find(|r| r.name == "devteam.turn.count")
            .unwrap();
        assert_eq!((tc.count, tc.sum), (2, 3.0));
        let h = rows
            .iter()
            .find(|r| r.name == "devteam.turn.duration_ms")
            .unwrap();
        assert_eq!((h.avg, h.min, h.max), (200.0, 100.0, 300.0));
        let by = aggregate(&pts, Some("agent"));
        assert!(by.iter().any(|r| r.group == "ops" && r.sum == 2.0));
        let text = render_report(&rows, None, false);
        assert!(text.contains("devteam.turn.count  total 3"), "{text}");
        assert!(render_report(&rows, None, true).contains("\"metrics\""));
        assert_eq!(render_report(&[], None, false), "no metrics recorded");
    }

    #[test]
    fn disabled_writes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let mut s = on();
        s.enabled = false;
        let mt = Metrics::with_settings(d.path().join("mx"), &s);
        assert!(!mt.record("devteam.a", Kind::Counter, 1.0, &[]));
        assert!(!d.path().join("mx").exists());
    }

    #[test]
    fn turn_and_tool_helpers_bucket_mcp() {
        let d = tempfile::tempdir().unwrap();
        let mt = m(d.path());
        let u = crate::types::Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        };
        let st = crate::usage::TurnStats::new(&u, 1234, Some("m1"));
        mt.record_turn(&st, "dev", "bedrock");
        mt.record_tool("mcp__srv__tool", true, 7);
        let rows = aggregate(&mt.read(0, Utc::now()), None);
        assert!(rows
            .iter()
            .any(|r| r.name == "devteam.tokens.input" && r.sum == 10.0));
        let by = aggregate(&mt.read(0, Utc::now()), Some("tool"));
        assert!(by
            .iter()
            .any(|r| r.name == "devteam.tool.calls" && r.group == "mcp"));
    }

    #[test]
    fn retention_and_size_pruning() {
        let d = tempfile::tempdir().unwrap();
        let mut mt = m(d.path());
        let now = Utc::now();
        for age in [40i64, 20, 10, 0] {
            let t = now - Duration::days(age);
            mt.record_at(t, "devteam.a", Kind::Counter, 1.0, &[]);
        }
        // record_at triggers a throttled prune that already ran once on the first write; force it
        let _ = mt.prune(now).unwrap();
        let names: Vec<_> = mt.shards().into_iter().map(|s| s.1).collect();
        assert!(!names.contains(&(now - Duration::days(40)).date_naive()));
        assert!(names.contains(&(now - Duration::days(20)).date_naive()));
        // size cap: everything but today goes
        mt.max_total_bytes = 1;
        mt.prune(now).unwrap();
        let left: Vec<_> = mt.shards().into_iter().map(|s| s.1).collect();
        assert_eq!(left, vec![now.date_naive()]);
        assert!(status(&mt, &on())["exports"]
            .as_str()
            .unwrap()
            .contains("none"));
    }
}
