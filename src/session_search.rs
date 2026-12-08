//! Session search: ranked, multi-term, filterable search over transcripts and titles.
//! Terms are ANDed across a session (each term must appear somewhere in it, in the title or any
//! message); `"quoted phrases"` match as a unit. Score = term-frequency (message text, capped) plus a
//! title boost plus recency; results come best first with a snippet around the first hit.
use crate::store::sessions::{SessionMeta, SessionStore};
use crate::types::{Message, Role};
use anyhow::Result;
use chrono::{DateTime, Utc};

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub terms: Vec<String>,
    /// Only sessions of this agent.
    pub agent: Option<String>,
    /// Only sessions whose cwd path contains this substring.
    pub cwd: Option<String>,
    /// Only sessions updated at or after this instant.
    pub since: Option<DateTime<Utc>>,
    /// Restrict matching to one role's messages.
    pub role: Option<Role>,
    pub limit: usize,
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub meta: SessionMeta,
    pub score: f64,
    /// Total term occurrences in message text.
    pub matches: usize,
    pub snippet: String,
}

/// Split a query string into lowercase terms; `"a b"` stays one phrase.
pub fn parse_terms(q: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut quoted = false;
    for c in q.chars() {
        match c {
            '"' => {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_lowercase());
                }
                cur.clear();
                quoted = !quoted;
            }
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(cur.to_lowercase());
                    cur.clear();
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_lowercase());
    }
    out.dedup();
    out
}

fn count(hay: &str, needle: &str) -> usize {
    if needle.is_empty() {
        0
    } else {
        hay.matches(needle).count()
    }
}

fn snippet(text: &str, lower: &str, needle: &str) -> String {
    let Some(pos) = lower.find(needle) else {
        return String::new();
    };
    // `lower` may differ in byte length from `text` for exotic case mappings; map via chars.
    let char_pos = lower[..pos].chars().count();
    let start = char_pos.saturating_sub(40);
    let s: String = text
        .chars()
        .skip(start)
        .take(120 + needle.chars().count())
        .collect();
    let s = s.replace('\n', " ");
    if start > 0 {
        format!("…{s}")
    } else {
        s
    }
}

fn score_session(
    meta: &SessionMeta,
    msgs: &[Message],
    q: &Query,
    now: DateTime<Utc>,
) -> Option<Hit> {
    let title = meta.title.to_lowercase();
    let texts: Vec<(String, String)> = msgs
        .iter()
        .filter(|m| q.role.map(|r| r == m.role).unwrap_or(true))
        .map(|m| {
            let t = m.text();
            let l = t.to_lowercase();
            (t, l)
        })
        .collect();
    let mut score = 0.0;
    let mut total = 0usize;
    let mut snip = String::new();
    for term in &q.terms {
        let in_title = count(&title, term);
        let mut n = 0usize;
        for (t, l) in &texts {
            let c = count(l, term);
            if c > 0 && snip.is_empty() {
                snip = snippet(t, l, term);
            }
            n += c;
        }
        if in_title == 0 && n == 0 {
            return None; // AND semantics
        }
        total += n;
        score += (n.min(20) as f64).sqrt() * 2.0 + if in_title > 0 { 5.0 } else { 0.0 };
    }
    if snip.is_empty() {
        snip = meta.title.clone();
    }
    let age_days = (now - meta.updated).num_hours().max(0) as f64 / 24.0;
    score += 1.0 / (1.0 + age_days / 30.0);
    Some(Hit {
        meta: meta.clone(),
        score,
        matches: total,
        snippet: snip,
    })
}

pub fn search(store: &SessionStore, q: &Query) -> Result<Vec<Hit>> {
    if q.terms.is_empty() {
        return Ok(vec![]);
    }
    let now = Utc::now();
    let mut hits = vec![];
    for m in store.list()? {
        if q.agent.as_deref().is_some_and(|a| a != m.agent) {
            continue;
        }
        if q.cwd
            .as_deref()
            .is_some_and(|c| !m.cwd.to_string_lossy().contains(c))
        {
            continue;
        }
        if q.since.is_some_and(|s| m.updated < s) {
            continue;
        }
        let msgs = store.load(&m.id).unwrap_or_default();
        if let Some(h) = score_session(&m, &msgs, q, now) {
            hits.push(h);
        }
    }
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(if q.limit == 0 { 20 } else { q.limit });
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn terms() {
        assert_eq!(
            parse_terms("Foo  \"Bar baz\" qux"),
            vec!["foo", "bar baz", "qux"]
        );
        assert_eq!(parse_terms("  "), Vec::<String>::new());
        assert_eq!(parse_terms("\"open"), vec!["open"]);
    }

    fn seed(s: &SessionStore, agent: &str, cwd: &str, msgs: &[(&str, bool)]) -> String {
        let m = s.create(agent, "bedrock", Path::new(cwd)).unwrap();
        let v: Vec<Message> = msgs
            .iter()
            .map(|(t, user)| {
                if *user {
                    Message::user_text(*t)
                } else {
                    Message::assistant_text(*t)
                }
            })
            .collect();
        s.append(&m.id, &v).unwrap();
        m.id
    }

    #[test]
    fn and_semantics_ranking_filters() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let a = seed(
            &s,
            "dev",
            "/p/one",
            &[
                ("fix the flaky build", true),
                ("build fixed; the build was flaky", false),
            ],
        );
        let b = seed(
            &s,
            "dev",
            "/p/two",
            &[("deploy notes", true), ("the build is fine", false)],
        );
        let c = seed(&s, "ops", "/p/one", &[("unrelated", true)]);
        let q = |t: &str| Query {
            terms: parse_terms(t),
            ..Default::default()
        };
        // AND: only `a` has both
        let h = search(&s, &q("flaky build")).unwrap();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].meta.id, a);
        assert!(h[0].snippet.to_lowercase().contains("flaky"));
        // single term: a (title+more hits) ranks above b
        let h = search(&s, &q("build")).unwrap();
        assert_eq!(
            h.iter().map(|x| x.meta.id.clone()).collect::<Vec<_>>(),
            vec![a.clone(), b.clone()]
        );
        assert!(h[0].matches > h[1].matches);
        // filters
        let mut f = q("build");
        f.cwd = Some("two".into());
        assert_eq!(search(&s, &f).unwrap()[0].meta.id, b);
        let mut f = q("unrelated");
        f.agent = Some("dev".into());
        assert!(search(&s, &f).unwrap().is_empty());
        f.agent = Some("ops".into());
        assert_eq!(search(&s, &f).unwrap()[0].meta.id, c);
        let mut f = q("build");
        f.role = Some(Role::Assistant);
        assert_eq!(search(&s, &f).unwrap().len(), 2);
        f.since = Some(Utc::now() + chrono::Duration::hours(1));
        assert!(search(&s, &f).unwrap().is_empty());
        let mut f = q("build");
        f.limit = 1;
        assert_eq!(search(&s, &f).unwrap().len(), 1);
        assert!(search(&s, &q("")).unwrap().is_empty());
        // phrase
        assert_eq!(search(&s, &q("\"build fixed\"")).unwrap().len(), 1);
    }

    #[test]
    fn title_only_match_and_unicode_snippet() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let id = seed(
            &s,
            "dev",
            "/x",
            &[(
                "Ünïcode İstanbul is a nice city to visit during the spring",
                true,
            )],
        );
        let h = search(
            &s,
            &Query {
                terms: parse_terms("nice"),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(h[0].meta.id, id);
        assert!(h[0].snippet.contains("nice"));
        // title match without body match
        let h = search(
            &s,
            &Query {
                terms: parse_terms("ünïcode"),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(h.len(), 1);
    }
}
