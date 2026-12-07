//! `memory_recall` filters: `kind` (fact|episode|lesson|...), `since`/`until` on the write time
//! and `as_of` on the validity window. Dates: RFC 3339, `YYYY-MM-DD`, or relative (`7d`, `12h`).
use crate::store::lessons::LessonStore;
use crate::store::memory::{MemoryEntry, MemoryStore};
use anyhow::{bail, Result};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use std::path::Path;

pub fn parse_time(s: &str) -> Result<DateTime<Utc>> {
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Ok(d.with_timezone(&Utc));
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(d.and_hms_opt(0, 0, 0).unwrap().and_utc());
    }
    if s.eq_ignore_ascii_case("now") {
        return Ok(Utc::now());
    }
    crate::session_cmds::parse_since(s)
        .map_err(|_| anyhow::anyhow!("bad time {s:?} (use RFC 3339, YYYY-MM-DD, 7d, 12h or now)"))
}

#[derive(Debug, Default, Clone)]
pub struct Recall {
    pub query: String,
    pub kind: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub as_of: Option<DateTime<Utc>>,
    pub limit: usize,
}

impl Recall {
    pub fn from_args(args: &Value) -> Result<Self> {
        let s = |k: &str| {
            args.get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
        };
        let t = |k: &str| s(k).map(parse_time).transpose();
        let kind = s("kind").map(|k| k.to_ascii_lowercase());
        let r = Self {
            query: s("query").unwrap_or("").to_string(),
            kind,
            since: t("since")?,
            until: t("until")?,
            as_of: t("as_of")?,
            limit: args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(8)
                .clamp(1, 50) as usize,
        };
        if let (Some(a), Some(b)) = (r.since, r.until) {
            if b < a {
                bail!("`until` is before `since`");
            }
        }
        Ok(r)
    }

    fn keeps(&self, e: &MemoryEntry) -> bool {
        self.kind.as_deref().is_none_or(|k| e.kind == k)
            && self.since.is_none_or(|t| e.created >= t)
            && self.until.is_none_or(|t| e.created <= t)
            && e.live_at(self.as_of.unwrap_or_else(Utc::now))
            // `as_of` also cannot see a fact written after that instant
            && self.as_of.is_none_or(|t| e.created <= t || e.valid_from.is_some_and(|f| f <= t))
    }
}

/// Run a recall; returns one line per hit (`id [kind] text`, with the validity window shown).
pub fn recall(
    mem: &MemoryStore,
    lessons: &LessonStore,
    r: &Recall,
    scope: Option<&Path>,
) -> Result<Vec<String>> {
    if r.kind.as_deref() == Some("lesson") {
        let cwd = scope.unwrap_or_else(|| Path::new("."));
        let mut v = lessons.relevant(cwd, &r.query, usize::MAX)?;
        v.retain(|l| {
            r.since.is_none_or(|t| l.created >= t) && r.until.is_none_or(|t| l.created <= t)
        });
        return Ok(v
            .into_iter()
            .take(r.limit)
            .map(|l| format!("{} [lesson] {}", l.id, l.text.replace('\n', " ")))
            .collect());
    }
    // Rank over the whole store (window filters must see closed facts for `as_of`), then filter.
    let ranked: Vec<MemoryEntry> = if r.query.trim().is_empty() {
        let mut all = mem.list()?;
        all.retain(|e| crate::store::scope_applies(&e.repo_scope, scope));
        all.sort_by_key(|a| std::cmp::Reverse(a.created));
        all
    } else if r.as_of.is_some() {
        historic_search(mem, &r.query, scope)?
    } else {
        mem.search(&r.query, scope, usize::MAX)?
    };
    Ok(ranked
        .into_iter()
        .filter(|e| r.keeps(e))
        .take(r.limit)
        .map(|e| {
            let win = match (e.valid_from, e.valid_until) {
                (None, None) => String::new(),
                (f, u) => format!(
                    " (valid {} .. {})",
                    f.map(|x| x.format("%Y-%m-%d").to_string())
                        .unwrap_or_default(),
                    u.map(|x| x.format("%Y-%m-%d").to_string())
                        .unwrap_or_default()
                ),
            };
            format!("{} [{}]{win} {}", e.id, e.kind, e.text.replace('\n', " "))
        })
        .collect())
}

/// Keyword search that does not drop facts whose validity window has closed.
fn historic_search(mem: &MemoryStore, q: &str, scope: Option<&Path>) -> Result<Vec<MemoryEntry>> {
    let toks: std::collections::HashSet<String> = crate::store::tokens(q).into_iter().collect();
    let mut v: Vec<(usize, MemoryEntry)> = mem
        .list()?
        .into_iter()
        .filter(|e| crate::store::scope_applies(&e.repo_scope, scope))
        .filter_map(|e| {
            let hay: std::collections::HashSet<String> = crate::store::tokens(&e.text)
                .into_iter()
                .chain(e.tags.iter().flat_map(|t| crate::store::tokens(t)))
                .collect();
            let n = toks.intersection(&hay).count();
            (n > 0).then_some((n, e))
        })
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.created.cmp(&a.1.created)));
    Ok(v.into_iter().map(|x| x.1).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::memory::AddOpts;
    use serde_json::json;

    fn stores() -> (tempfile::TempDir, MemoryStore, LessonStore) {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path().join("m"));
        let l = LessonStore::new(d.path().join("l.jsonl"));
        (d, m, l)
    }

    fn opts(kind: &str, text: &str) -> AddOpts {
        AddOpts {
            kind: kind.into(),
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn kind_since_until_filters() {
        let (_d, m, l) = stores();
        m.add("fact", "deploys use terraform", vec![], None)
            .unwrap();
        m.add("episode", "deploys failed on friday", vec![], None)
            .unwrap();
        let r = |a: Value| recall(&m, &l, &Recall::from_args(&a).unwrap(), None).unwrap();
        assert_eq!(r(json!({"query":"deploys"})).len(), 2);
        assert_eq!(r(json!({"query":"deploys","kind":"episode"})).len(), 1);
        assert_eq!(r(json!({"query":"deploys","since":"1h"})).len(), 2);
        assert_eq!(r(json!({"query":"deploys","until":"2001-01-01"})).len(), 0);
        assert!(Recall::from_args(&json!({"since":"2025-01-02","until":"2025-01-01"})).is_err());
        assert!(Recall::from_args(&json!({"as_of":"garbage"})).is_err());
    }

    #[test]
    fn lessons_kind_routes_to_lessons() {
        let (_d, m, l) = stores();
        l.add("Always run cargo fmt before committing", None)
            .unwrap();
        m.add("fact", "cargo fmt is installed", vec![], None)
            .unwrap();
        let out = recall(
            &m,
            &l,
            &Recall::from_args(&json!({"query":"cargo fmt","kind":"lesson"})).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("[lesson]"));
    }

    #[test]
    fn windows_and_as_of() {
        let (_d, m, l) = stores();
        let past = Utc::now() - chrono::Duration::days(30);
        let mut o = opts("fact", "the vpn gateway is gw-old");
        o.valid_from = Some(past);
        o.valid_until = Some(Utc::now() - chrono::Duration::days(10));
        m.add_with(o).unwrap();
        m.add_with(opts("fact", "the vpn gateway is gw-new"))
            .unwrap();
        let now = recall(
            &m,
            &l,
            &Recall::from_args(&json!({"query":"vpn gateway"})).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(now.len(), 1);
        assert!(now[0].contains("gw-new"));
        let then = (Utc::now() - chrono::Duration::days(20))
            .format("%Y-%m-%d")
            .to_string();
        let asof = recall(
            &m,
            &l,
            &Recall::from_args(&json!({"query":"vpn gateway","as_of":then})).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(asof.len(), 1, "{asof:?}");
        assert!(asof[0].contains("gw-old") && asof[0].contains("valid"));
        // future-dated fact is not live yet
        let mut f = opts("fact", "the vpn gateway will be gw-future");
        f.valid_from = Some(Utc::now() + chrono::Duration::days(5));
        m.add_with(f).unwrap();
        assert_eq!(
            recall(
                &m,
                &l,
                &Recall::from_args(&json!({"query":"gateway"})).unwrap(),
                None
            )
            .unwrap()
            .len(),
            1
        );
    }

    #[test]
    fn keyed_supersession_is_confidence_gated() {
        let (_d, m, _l) = stores();
        let mut a = opts("preference", "editor is vim");
        a.key = Some("pref.editor".into());
        a.confidence = Some(0.8);
        let first = m.add_with(a.clone()).unwrap();
        let mut b = a.clone();
        b.text = "editor is helix".into();
        b.confidence = Some(0.9);
        let out = m.add_with(b).unwrap();
        assert_eq!(
            out.superseded,
            vec![first.entry.as_ref().unwrap().id.clone()]
        );
        // lower confidence loses to the live value
        let mut c = a.clone();
        c.text = "editor is emacs".into();
        c.confidence = Some(0.3);
        let out = m.add_with(c).unwrap();
        assert!(out.entry.is_none() && out.rejected.is_some());
        // equal confidence: newer replaces
        let mut d = a.clone();
        d.text = "editor is zed".into();
        d.confidence = Some(0.9);
        assert_eq!(m.add_with(d).unwrap().superseded.len(), 1);
        let live: Vec<_> = m
            .list()
            .unwrap()
            .into_iter()
            .filter(|e| e.live_at(Utc::now()))
            .collect();
        assert_eq!(live.len(), 1);
        assert!(live[0].text.contains("zed"));
        // bad keys / windows are refused
        let mut bad = opts("fact", "x");
        bad.key = Some("random.key".into());
        assert!(m.add_with(bad).is_err());
        let mut w = opts("fact", "x");
        w.valid_from = Some(Utc::now());
        w.valid_until = Some(Utc::now() - chrono::Duration::days(1));
        assert!(m.add_with(w).is_err());
    }
}
