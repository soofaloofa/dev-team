//! `memory_recall`: modes (auto, words, meaning, exact, latest, browse, open) and the `kind`,
//! `since`/`until` (write time) and `as_of` (validity) filters. Dates: RFC 3339, `YYYY-MM-DD`, or
//! relative (`7d`, `12h`). A malformed filter is dropped and named in a `Warning:` line; every
//! reply ends with `Took x.x s.`. Rows start with `[memory:<id>]`.
use crate::embeddings::Embedder;
use crate::store::lessons::LessonStore;
use crate::store::memory::{MemoryEntry, MemoryStore};
use anyhow::Result;
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

pub const KINDS: &[&str] = &[
    "fact",
    "episode",
    "lesson",
    "preference",
    "decision",
    "pinned",
    "note",
    "project",
    "user",
    "failure",
    "summary",
    "event",
    "rule",
];
/// Rows a non-auto mode lists.
pub const MODE_ROWS: usize = 8;
const FILTERS_REFUSED: &str = "Error: kind, since, until and as_of apply to mode=auto only";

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
    /// `auto` (default) | words | meaning | exact | latest | browse | open.
    pub mode: String,
    /// Memory id for `mode: open`.
    pub id: Option<String>,
    pub kind: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub as_of: Option<DateTime<Utc>>,
    pub limit: usize,
    /// Filters were passed (even if dropped): refused outside `auto`.
    pub filtered: bool,
    /// One entry per dropped filter, shown as a `Warning:` line.
    pub warnings: Vec<String>,
}

impl Recall {
    /// Never fails on a bad filter: it is dropped and named in `warnings`.
    pub fn from_args(args: &Value) -> Result<Self> {
        let s = |k: &str| {
            args.get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
        };
        let mut warnings = vec![];
        let filtered = ["kind", "since", "until", "as_of"].iter().any(|k| {
            args.get(*k)
                .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        });
        let mut kind = s("kind").map(|k| k.to_ascii_lowercase());
        if let Some(k) = &kind {
            if !KINDS.contains(&k.as_str()) {
                warnings.push(format!(
                    "kind ignored: it must be one of {}",
                    KINDS.join(", ")
                ));
                kind = None;
            }
        }
        let mut points: Vec<(&str, DateTime<Utc>)> = vec![];
        for name in ["since", "until", "as_of"] {
            if let Some(v) = s(name) {
                match parse_time(v) {
                    Ok(t) => points.push((name, t)),
                    Err(_) => warnings.push(format!(
                        "{name} ignored: it must be an ISO date or timestamp"
                    )),
                }
            }
        }
        let get = |points: &Vec<(&str, DateTime<Utc>)>, n: &str| {
            points.iter().find(|p| p.0 == n).map(|p| p.1)
        };
        let (mut since, mut until) = (get(&points, "since"), get(&points, "until"));
        let mut as_of = get(&points, "as_of");
        if let (Some(a), Some(b)) = (since, until) {
            if a >= b {
                since = None;
                until = None;
                warnings.push("since and until ignored: since must be earlier than until".into());
            }
        }
        if kind.as_deref() == Some("lesson") {
            let mut names = vec![];
            if since.take().is_some() {
                names.push("since");
            }
            if until.take().is_some() {
                names.push("until");
            }
            if as_of.take().is_some() {
                names.push("as_of");
            }
            if !names.is_empty() {
                warnings.push(format!(
                    "{} ignored: time filters apply to facts and episodes, not lessons",
                    names.join(", ")
                ));
            }
        }
        let mode = s("mode")
            .map(|m| m.to_ascii_lowercase())
            .unwrap_or_else(|| "auto".into());
        Ok(Self {
            query: s("query").unwrap_or("").to_string(),
            mode,
            id: s("id").map(String::from),
            kind,
            since,
            until,
            as_of,
            limit: args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(8)
                .clamp(1, 50) as usize,
            filtered,
            warnings,
        })
    }

    fn keeps(&self, e: &MemoryEntry) -> bool {
        self.kind.as_deref().is_none_or(|k| e.kind == k)
            && self.since.is_none_or(|t| e.created >= t)
            && self.until.is_none_or(|t| e.created < t)
            && e.live_at(self.as_of.unwrap_or_else(Utc::now))
            // `as_of` also cannot see a fact written after that instant
            && self.as_of.is_none_or(|t| e.created <= t || e.valid_from.is_some_and(|f| f <= t))
    }
}

fn row(e: &MemoryEntry, with_date: bool) -> String {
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
    let date = if with_date {
        format!(" {}", e.created.format("%Y-%m-%d"))
    } else {
        String::new()
    };
    format!(
        "[memory:{}] [{}]{date}{win} {}",
        e.id,
        e.kind,
        e.text.replace('\n', " ")
    )
}

/// Full `memory_recall` reply: the rows (or the mode's text), any `Warning:` line, `Took x.x s.`.
pub fn run(
    mem: &MemoryStore,
    lessons: &LessonStore,
    r: &Recall,
    scope: Option<&Path>,
    emb: Option<&dyn Embedder>,
) -> Result<String> {
    let started = std::time::Instant::now();
    let took = |t: std::time::Instant| format!("Took {:.1} s.", t.elapsed().as_secs_f64());
    let mode = r.mode.as_str();
    if !matches!(
        mode,
        "auto" | "words" | "meaning" | "exact" | "latest" | "browse" | "open"
    ) {
        return Ok(format!(
            "Error: unknown mode {mode:?} (auto, words, meaning, exact, latest, browse, open)"
        ));
    }
    if mode != "auto" && r.filtered {
        return Ok(FILTERS_REFUSED.into());
    }
    let mut out = match mode {
        "auto" => {
            let hits = recall_auto(mem, lessons, r, scope, emb)?;
            let mut t = if hits.is_empty() {
                "no matching memories".to_string()
            } else {
                hits.join("\n")
            };
            if let Some(w) = warn_line(r) {
                t.push('\n');
                t.push_str(&w);
            }
            t
        }
        "open" => match open(mem, r.id.as_deref().or(Some(r.query.as_str()))) {
            Ok(t) => t,
            Err(e) => format!("Error: {e}"),
        },
        _ => match recall_mode(mem, r, scope, emb) {
            Ok(t) => t,
            Err(e) => format!("Error: {e:#}"),
        },
    };
    out.push('\n');
    out.push_str(&took(started));
    Ok(out)
}

fn warn_line(r: &Recall) -> Option<String> {
    (!r.warnings.is_empty()).then(|| format!("Warning: {}", r.warnings.join("; ")))
}

/// Run an auto recall; returns one line per hit (`[memory:id] [kind] text`).
pub fn recall(
    mem: &MemoryStore,
    lessons: &LessonStore,
    r: &Recall,
    scope: Option<&Path>,
) -> Result<Vec<String>> {
    recall_auto(mem, lessons, r, scope, None)
}

fn recall_auto(
    mem: &MemoryStore,
    lessons: &LessonStore,
    r: &Recall,
    scope: Option<&Path>,
    emb: Option<&dyn Embedder>,
) -> Result<Vec<String>> {
    if r.kind.as_deref() == Some("lesson") {
        let cwd = scope.unwrap_or_else(|| Path::new("."));
        let v = lessons.relevant(cwd, &r.query, usize::MAX)?;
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
        let kw = mem.search(&r.query, scope, usize::MAX)?;
        match emb {
            Some(e) => fuse_semantic(mem, e, &r.query, scope, kw),
            None => kw,
        }
    };
    Ok(ranked
        .into_iter()
        .filter(|e| r.keeps(e))
        .take(r.limit)
        .map(|e| row(&e, false))
        .collect())
}

/// Blend the keyword rank with embedder similarity (reciprocal-rank fusion); keyword on failure.
fn fuse_semantic(
    mem: &MemoryStore,
    emb: &dyn Embedder,
    query: &str,
    scope: Option<&Path>,
    kw: Vec<MemoryEntry>,
) -> Vec<MemoryEntry> {
    let Ok(sem) = semantic_ids(mem, emb, query, scope) else {
        return kw;
    };
    let all: Vec<MemoryEntry> = mem.list().unwrap_or_default();
    let fused = crate::vecmem::rrf(&[kw.iter().map(|e| e.id.clone()).collect(), sem]);
    let by_id: std::collections::HashMap<&str, &MemoryEntry> =
        all.iter().map(|e| (e.id.as_str(), e)).collect();
    fused
        .iter()
        .filter_map(|id| by_id.get(id.as_str()).map(|e| (*e).clone()))
        .collect()
}

fn mem_text(e: &MemoryEntry) -> String {
    if e.tags.is_empty() {
        format!("{} {}", e.kind, e.text)
    } else {
        format!("{} {} {}", e.kind, e.text, e.tags.join(" "))
    }
}

fn semantic_ids(
    mem: &MemoryStore,
    emb: &dyn Embedder,
    query: &str,
    scope: Option<&Path>,
) -> Result<Vec<String>> {
    let min = crate::memcfg::MemorySettings::load().semantic_min_score;
    let items: Vec<(String, String)> = mem
        .list()?
        .into_iter()
        .filter(|e| e.live_at(Utc::now()) && crate::store::scope_applies(&e.repo_scope, scope))
        .map(|e| (e.id.clone(), mem_text(&e)))
        .collect();
    let idx = crate::vecmem::VecIndex::for_store(mem.path());
    Ok(crate::vecmem::rank_semantic(&idx, emb, query, &items, min)?
        .into_iter()
        .map(|x| x.0)
        .collect())
}

/// An identifier named by a query.
#[derive(Debug, Clone, PartialEq)]
pub struct Ident {
    pub text: String,
    /// Written as a PR/issue reference (`#123`, `PR 123`, `issue 123`).
    pub pr: bool,
}

/// Identifiers in `q`: PR/issue numbers, bare numbers (`min_digits..=6`), SHAs, versions.
pub fn identifiers(q: &str, min_digits: usize) -> Vec<Ident> {
    let mut out: Vec<Ident> = vec![];
    let push = |text: String, pr: bool, out: &mut Vec<Ident>| {
        if let Some(x) = out.iter_mut().find(|i| i.text == text) {
            x.pr |= pr;
        } else {
            out.push(Ident { text, pr });
        }
    };
    let lower = q.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || ",;()[]{}\"'".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, w0) in words.iter().enumerate() {
        let w = w0.trim_end_matches(['.', ':', '?', '!']);
        let w = w.trim_start_matches('#').trim_start_matches("pr-");
        let hashed = w0.starts_with('#') || w0.starts_with("pr-");
        if w.is_empty() {
            continue;
        }
        let prev_pr = i > 0 && matches!(words[i - 1], "pr" | "issue" | "pull" | "#" | "pr#");
        if w.chars().all(|c| c.is_ascii_digit()) {
            if hashed || prev_pr {
                push(w.to_string(), true, &mut out);
            } else if w.len() >= min_digits && w.len() <= 6 {
                push(w.to_string(), false, &mut out);
            }
        } else if is_version(w.strip_prefix('v').unwrap_or(w)) {
            push(
                w.strip_prefix('v').unwrap_or(w).to_string(),
                false,
                &mut out,
            );
        } else if (7..=40).contains(&w.len())
            && w.chars().all(|c| c.is_ascii_hexdigit())
            && w.chars().any(|c| c.is_ascii_digit())
            && w.chars().any(|c| c.is_ascii_alphabetic())
        {
            push(w.to_string(), false, &mut out);
        }
    }
    out
}

fn is_version(w: &str) -> bool {
    let parts: Vec<&str> = w.split('.').collect();
    parts.len() >= 2
        && parts.len() <= 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 6 && p.chars().all(|c| c.is_ascii_digit()))
}

/// Does `hay` mention `needle` as a whole token (not inside a longer number/word)? A version
/// also matches with a leading `v`.
fn mentions(hay: &str, needle: &str) -> bool {
    mentions_exact(hay, needle)
        || (needle.contains('.') && mentions_exact(hay, &format!("v{needle}")))
}

fn mentions_exact(hay: &str, needle: &str) -> bool {
    let h = hay.to_lowercase();
    let mut from = 0;
    while let Some(p) = h[from..].find(needle) {
        let s = from + p;
        let e = s + needle.len();
        let before = h[..s].chars().next_back();
        let after = h[e..].chars().next();
        let ok_b =
            before.is_none_or(|c| !c.is_alphanumeric() && !(c == '.' && needle.contains('.')));
        let ok_a = after.is_none_or(|c| {
            !c.is_alphanumeric()
                && !(c == '.' && h[e + 1..].starts_with(|d: char| d.is_ascii_digit()))
        });
        if ok_b && ok_a {
            return true;
        }
        from = s + h[s..].chars().next().map_or(1, |c| c.len_utf8());
    }
    false
}

/// Written as a PR reference in `hay` (`#123`, `PR 123`, `pull/123`, ...).
fn pr_form(hay: &str, num: &str) -> bool {
    let h = hay.to_lowercase();
    [
        "#", "pr ", "pr#", "pr-", "pull/", "issue ", "issues/", "pull ",
    ]
    .iter()
    .any(|p| {
        let pat = format!("{p}{num}");
        h.match_indices(&pat).any(|(i, _)| {
            h[i + pat.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric())
        })
    })
}

fn eligible(mem: &MemoryStore, scope: Option<&Path>) -> Result<Vec<MemoryEntry>> {
    let now = Utc::now();
    Ok(mem
        .list()?
        .into_iter()
        .filter(|e| e.live_at(now) && crate::store::scope_applies(&e.repo_scope, scope))
        .collect())
}

fn hay(e: &MemoryEntry) -> String {
    let mut h = format!("{} {}", e.text, e.tags.join(" "));
    if let Some(k) = &e.key {
        h.push(' ');
        h.push_str(k);
    }
    h
}

fn recall_mode(
    mem: &MemoryStore,
    r: &Recall,
    scope: Option<&Path>,
    emb: Option<&dyn Embedder>,
) -> Result<String> {
    let q = r.query.trim();
    if q.is_empty() {
        anyhow::bail!("{} needs a query", r.mode);
    }
    let mut rows = eligible(mem, scope)?;
    rows.sort_by_key(|e| std::cmp::Reverse(e.created));
    let mut head: Vec<String> = vec![];
    // true when the list is newest-first, so cut rows are older
    let mut newest_first = true;
    let list: Vec<MemoryEntry> = match r.mode.as_str() {
        "words" | "latest" => {
            let toks: Vec<String> = {
                let mut seen = HashSet::new();
                crate::store::tokens(q)
                    .into_iter()
                    .filter(|t| seen.insert(t.clone()))
                    .collect()
            };
            let ids = identifiers(q, 5);
            let cover = |e: &MemoryEntry| -> usize {
                let set: HashSet<String> = crate::store::tokens(&hay(e)).into_iter().collect();
                toks.iter().filter(|t| set.contains(*t)).count()
            };
            let scored: Vec<(usize, MemoryEntry)> =
                rows.iter().map(|e| (cover(e), e.clone())).collect();
            let full: Vec<MemoryEntry> = scored
                .iter()
                .filter(|(n, _)| *n == toks.len() && !toks.is_empty())
                .map(|x| x.1.clone())
                .collect();
            let mut l = if !full.is_empty() || r.mode == "latest" {
                full
            } else {
                let mut part: Vec<(usize, MemoryEntry)> =
                    scored.into_iter().filter(|(n, _)| *n > 0).collect();
                part.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.created.cmp(&a.1.created)));
                let held: HashSet<String> = part
                    .iter()
                    .flat_map(|(_, e)| crate::store::tokens(&hay(e)))
                    .collect();
                let missing: Vec<&String> = toks.iter().filter(|t| !held.contains(*t)).collect();
                head.push(if part.is_empty() {
                    "No stored memory holds any word of the query.".to_string()
                } else {
                    format!(
                        "No row holds every word. Rows holding the most words, most first; no row holds: {}.",
                        missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                    )
                });
                newest_first = false;
                part.into_iter().map(|x| x.1).collect()
            };
            if r.mode == "words" && !ids.is_empty() {
                // identifier mentions first, newest first (stable sort keeps the order inside groups)
                let hit = |e: &MemoryEntry| ids.iter().any(|i| mentions(&hay(e), &i.text));
                if newest_first {
                    l.sort_by_key(|e| (!hit(e), std::cmp::Reverse(e.created)));
                } else {
                    l.sort_by_key(|e| !hit(e));
                    newest_first = false;
                }
            }
            if r.mode == "latest" {
                l.sort_by_key(|e| std::cmp::Reverse(e.created));
                newest_first = true;
            }
            l
        }
        "meaning" => {
            let Some(emb) = emb else {
                anyhow::bail!("meaning search needs memory.embedding_provider to be set");
            };
            let ids = semantic_ids(mem, emb, q, scope)?;
            let by: std::collections::HashMap<&str, &MemoryEntry> =
                rows.iter().map(|e| (e.id.as_str(), e)).collect();
            newest_first = false;
            ids.iter()
                .filter_map(|i| by.get(i.as_str()).map(|e| (*e).clone()))
                .collect()
        }
        "exact" => {
            let ids = identifiers(q, 4);
            if ids.is_empty() {
                anyhow::bail!(
                    "exact needs an identifier in the query (PR or issue number, 4 to 6 digit number, SHA, version)"
                );
            }
            let mut l: Vec<MemoryEntry> = rows
                .iter()
                .filter(|e| ids.iter().any(|i| mentions(&hay(e), &i.text)))
                .cloned()
                .collect();
            let prs: Vec<&Ident> = ids.iter().filter(|i| i.pr).collect();
            l.sort_by_key(|e| {
                (
                    !prs.iter().any(|i| pr_form(&hay(e), &i.text)),
                    std::cmp::Reverse(e.created),
                )
            });
            if l.is_empty() {
                return Ok(format!(
                    "No stored memory mentions {}.",
                    ids.iter()
                        .map(|i| i.text.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            newest_first = !ids.iter().any(|i| i.pr);
            l
        }
        "browse" => {
            let p = q.to_lowercase();
            let mut l: Vec<MemoryEntry> = rows
                .iter()
                .filter(|e| {
                    e.key
                        .as_deref()
                        .is_some_and(|k| k.to_lowercase().starts_with(&p))
                })
                .cloned()
                .collect();
            l.sort_by(|a, b| a.key.cmp(&b.key).then(b.created.cmp(&a.created)));
            newest_first = false;
            l
        }
        _ => unreachable!(),
    };
    if list.is_empty() {
        head.push(format!("No stored memory matches ({}).", r.mode));
        return Ok(head.join("\n"));
    }
    let total = list.len();
    let mut lines = head;
    for e in list.iter().take(MODE_ROWS) {
        let mut l = row(e, true);
        if r.mode == "browse" {
            if let Some(k) = &e.key {
                l = l.replacen("] [", &format!("] key={k} ["), 1);
            }
        }
        lines.push(l);
    }
    if total > MODE_ROWS {
        let cut = total - MODE_ROWS;
        lines.push(if newest_first {
            format!("{cut} more rows not shown; they are older than the ones shown.")
        } else {
            format!("{cut} more rows not shown.")
        });
    }
    Ok(lines.join("\n"))
}

/// `mode: open`: one memory by id (or unique id prefix), with its context.
fn open(mem: &MemoryStore, id: Option<&str>) -> Result<String> {
    let id = id
        .map(|s| {
            s.trim()
                .trim_start_matches("[memory:")
                .trim_end_matches(']')
                .trim()
        })
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("open needs the id of one memory, as shown in [memory:<id>]")
        })?;
    let all = mem.list()?;
    let hits: Vec<&MemoryEntry> = all.iter().filter(|e| e.id == id).collect();
    let hits = if hits.is_empty() {
        all.iter().filter(|e| e.id.starts_with(id)).collect()
    } else {
        hits
    };
    let e = match hits.as_slice() {
        [e] => *e,
        [] => anyhow::bail!("no memory with id {id:?}"),
        _ => anyhow::bail!("id {id:?} is ambiguous ({} memories)", hits.len()),
    };
    let mut out = vec![format!("[memory:{}]", e.id), format!("kind: {}", e.kind)];
    out.push(format!("recorded: {}", e.created.to_rfc3339()));
    if let Some(k) = &e.key {
        out.push(format!("key: {k}"));
    }
    if !e.tags.is_empty() {
        out.push(format!("tags: {}", e.tags.join(", ")));
    }
    if let Some(s) = &e.repo_scope {
        out.push(format!("scope: {s}"));
    }
    if let Some(f) = e.valid_from {
        out.push(format!("valid_from: {}", f.format("%Y-%m-%d")));
    }
    if let Some(u) = e.valid_until {
        out.push(format!("valid_until: {}", u.format("%Y-%m-%d")));
    }
    out.push(format!("text: {}", e.text));
    // Neighbours in write order stand in for the surrounding turns (no turn log is kept per row).
    let mut sorted: Vec<&MemoryEntry> = all.iter().collect();
    sorted.sort_by_key(|x| x.created);
    if let Some(p) = sorted.iter().position(|x| x.id == e.id) {
        let lo = p.saturating_sub(2);
        let hi = (p + 3).min(sorted.len());
        let near: Vec<String> = sorted[lo..hi]
            .iter()
            .filter(|x| x.id != e.id)
            .map(|x| {
                let t: String = x.text.replace('\n', " ").chars().take(600).collect();
                format!("  [memory:{}] {}", x.id, t)
            })
            .collect();
        if !near.is_empty() {
            out.push("written around the same time:".into());
            out.extend(near);
        }
    }
    out.push("No source quote or conversation turns are stored with this memory.".into());
    Ok(out.join("\n"))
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
    }

    #[test]
    fn bad_filters_are_dropped_with_warning() {
        let (_d, m, l) = stores();
        m.add("fact", "deploys use terraform", vec![], None)
            .unwrap();
        for a in [
            json!({"query":"deploys","since":"2025-01-02","until":"2025-01-01"}),
            json!({"query":"deploys","as_of":"garbage"}),
            json!({"query":"deploys","kind":"bogus"}),
        ] {
            let r = Recall::from_args(&a).unwrap();
            assert!(!r.warnings.is_empty(), "{a}");
            let out = run(&m, &l, &r, None, None).unwrap();
            assert!(
                out.contains("[memory:") && out.contains("\nWarning: "),
                "{out}"
            );
            assert!(
                out.trim_end().lines().last().unwrap().starts_with("Took "),
                "{out}"
            );
        }
        // time filters beside kind=lesson are dropped
        let r = Recall::from_args(&json!({"query":"x","kind":"lesson","since":"1d"})).unwrap();
        assert!(r.since.is_none() && r.warnings[0].contains("not lessons"));
    }

    #[test]
    fn modes() {
        let (_d, m, l) = stores();
        m.add("fact", "PR #4521 fixed the cache bug", vec![], None)
            .unwrap();
        m.add(
            "fact",
            "release v1.2.3 shipped with cache changes",
            vec![],
            None,
        )
        .unwrap();
        m.add("fact", "mentions 4521 only as a port number", vec![], None)
            .unwrap();
        let mut k = opts("preference", "editor is vim");
        k.key = Some("pref.editor".into());
        m.add_with(k).unwrap();
        let go = |a: Value| run(&m, &l, &Recall::from_args(&a).unwrap(), None, None).unwrap();
        let w = go(json!({"mode":"words","query":"cache bug"}));
        assert!(
            w.contains("[memory:") && w.lines().next().unwrap().contains("4521"),
            "{w}"
        );
        assert!(w.contains("Took "));
        let w = go(json!({"mode":"words","query":"cache zebra"}));
        assert!(w.contains("zebra"), "{w}");
        let e = go(json!({"mode":"exact","query":"#4521"}));
        assert!(e.lines().next().unwrap().contains("PR #4521"), "{e}");
        assert!(go(json!({"mode":"exact","query":"v1.2.3"})).contains("release"));
        assert!(
            go(json!({"mode":"exact","query":"9999"})).contains("No stored memory mentions 9999")
        );
        assert!(go(json!({"mode":"latest","query":"cache"})).contains("[memory:"));
        let b = go(json!({"mode":"browse","query":"pref."}));
        assert!(b.contains("key=pref.editor") && !b.contains("cache"), "{b}");
        assert!(go(json!({"mode":"words","query":"cache","kind":"fact"}))
            .contains("apply to mode=auto only"));
        assert!(go(json!({"mode":"meaning","query":"cache"})).contains("Error"));
        let id = m.list().unwrap()[0].id.clone();
        let o = go(json!({"mode":"open","id":id}));
        assert!(
            o.contains("text: PR #4521") && o.contains("written around"),
            "{o}"
        );
        assert!(go(json!({"mode":"open","id":"nope"})).contains("Error"));
        // cut rows
        for i in 0..12 {
            m.add("fact", &format!("zeta item {i}"), vec![], None)
                .unwrap();
        }
        let c = go(json!({"mode":"latest","query":"zeta"}));
        assert!(c.contains("4 more rows not shown; they are older"), "{c}");
    }

    #[test]
    fn meaning_uses_embedder_and_auto_blends() {
        let (_d, m, l) = stores();
        m.add("fact", "terraform state lives in s3", vec![], None)
            .unwrap();
        m.add("fact", "tabs not spaces", vec![], None).unwrap();
        let emb = crate::embeddings::HashEmbedder::new(128);
        let r = Recall::from_args(&json!({"mode":"meaning","query":"terraform state s3"})).unwrap();
        let out = run(&m, &l, &r, None, Some(&emb)).unwrap();
        assert!(out.lines().next().unwrap().contains("terraform"), "{out}");
        let r = Recall::from_args(&json!({"query":"terraform"})).unwrap();
        assert!(run(&m, &l, &r, None, Some(&emb))
            .unwrap()
            .contains("terraform"));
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
