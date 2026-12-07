//! Append-only fact memory (`memory.jsonl`) with keyword+recency search and pruning.
use super::{append_line, read_jsonl, scope_applies, tokens, write_jsonl, FileLock};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryEntry {
    pub id: String,
    /// e.g. "fact", "preference", "decision", "pinned" (pinned never decays).
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Repo path prefix this applies to; None = global.
    #[serde(default)]
    pub repo_scope: Option<String>,
    pub created: DateTime<Utc>,
    /// Validity window: the fact holds from `valid_from` (inclusive) until `valid_until`
    /// (exclusive). `None` = open on that side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<DateTime<Utc>>,
    /// Semantic key (`pref.*`, `project.*`, `user.*`): one live value per key and scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Writer's confidence 0..=1 (gates supersession of a keyed fact).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

impl MemoryEntry {
    /// True when the entry's validity window contains `t`.
    pub fn live_at(&self, t: DateTime<Utc>) -> bool {
        self.valid_from.is_none_or(|f| f <= t) && self.valid_until.is_none_or(|u| t < u)
    }
}

/// Keys that supersede: `pref.`, `project.` or `user.` followed by `[a-z0-9_.-]+`.
pub fn valid_key(k: &str) -> bool {
    ["pref.", "project.", "user."].iter().any(|p| {
        k.strip_prefix(p).is_some_and(|r| {
            !r.is_empty()
                && r.len() <= 80
                && r.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c))
        })
    })
}

#[derive(Debug, Clone, Default)]
pub struct AddOpts {
    pub kind: String,
    pub text: String,
    pub tags: Vec<String>,
    pub repo_scope: Option<String>,
    pub valid_from: Option<DateTime<Utc>>,
    pub valid_until: Option<DateTime<Utc>>,
    pub key: Option<String>,
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct AddOutcome {
    /// The stored entry, or `None` when a lower-confidence write lost to the live value.
    pub entry: Option<MemoryEntry>,
    /// Ids of older keyed facts closed (their `valid_until` set to now) by this write.
    pub superseded: Vec<String>,
    /// Set when the write was refused (why).
    pub rejected: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MemoryStore {
    file: PathBuf,
}

impl MemoryStore {
    /// `dir` is the memory directory; the file is `dir/memory.jsonl`.
    pub fn new(dir: impl AsRef<Path>) -> Self {
        Self {
            file: dir.as_ref().join("memory.jsonl"),
        }
    }
    pub fn default_location() -> Self {
        Self::new(crate::paths::memory_dir())
    }
    /// The backing JSONL file.
    pub fn path(&self) -> &Path {
        &self.file
    }

    pub fn add(
        &self,
        kind: &str,
        text: &str,
        tags: Vec<String>,
        repo_scope: Option<String>,
    ) -> Result<MemoryEntry> {
        crate::memcfg::check_writes("memory add")?;
        let e = MemoryEntry {
            id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            kind: kind.into(),
            text: text.trim().into(),
            tags,
            repo_scope,
            created: Utc::now(),
            valid_from: None,
            valid_until: None,
            key: None,
            confidence: None,
        };
        append_line(&self.file, &serde_json::to_string(&e)?)?;
        Ok(e)
    }

    /// Add with a validity window and/or a semantic key. A keyed write replaces the live value
    /// for the same key and scope (closing it at now, so `as_of` queries still see it) only when
    /// its confidence is not lower; otherwise it is refused.
    pub fn add_with(&self, o: AddOpts) -> Result<AddOutcome> {
        crate::memcfg::check_writes("memory add")?;
        if let (Some(f), Some(u)) = (o.valid_from, o.valid_until) {
            if u <= f {
                anyhow::bail!("valid_until must be after valid_from");
            }
        }
        if let Some(k) = &o.key {
            if !valid_key(k) {
                anyhow::bail!("key must look like pref.<name>, project.<name> or user.<name>");
            }
        }
        if let Some(c) = o.confidence {
            if !(0.0..=1.0).contains(&c) {
                anyhow::bail!("confidence must be between 0 and 1");
            }
        }
        let now = Utc::now();
        let mut superseded = Vec::new();
        let entry = MemoryEntry {
            id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            kind: o.kind,
            text: o.text.trim().into(),
            tags: o.tags,
            repo_scope: o.repo_scope.clone(),
            created: now,
            valid_from: o.valid_from,
            valid_until: o.valid_until,
            key: o.key.clone(),
            confidence: o.confidence,
        };
        let Some(k) = &o.key else {
            append_line(&self.file, &serde_json::to_string(&entry)?)?;
            return Ok(AddOutcome {
                entry: Some(entry),
                superseded,
                rejected: None,
            });
        };
        // Keyed write: read-modify-write under the lock (append_line locks on its own, so the
        // whole file is rewritten here instead).
        let _g = FileLock::acquire(&self.file)?;
        let mut all = self.list()?;
        let new_conf = o.confidence.unwrap_or(1.0);
        let live: Vec<usize> = all
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.key.as_deref() == Some(k) && e.repo_scope == o.repo_scope && e.live_at(now)
            })
            .map(|(i, _)| i)
            .collect();
        if let Some(i) = live
            .iter()
            .find(|&&i| all[i].confidence.unwrap_or(1.0) > new_conf)
        {
            return Ok(AddOutcome {
                entry: None,
                superseded,
                rejected: Some(format!(
                    "kept the existing {k} ({}): its confidence {} is higher than {new_conf}",
                    all[*i].id,
                    all[*i].confidence.unwrap_or(1.0)
                )),
            });
        }
        for i in live {
            all[i].valid_until = Some(now);
            superseded.push(all[i].id.clone());
        }
        all.push(entry.clone());
        write_jsonl(&self.file, &all)?;
        Ok(AddOutcome {
            entry: Some(entry),
            superseded,
            rejected: None,
        })
    }

    /// All entries, oldest first.
    pub fn list(&self) -> Result<Vec<MemoryEntry>> {
        read_jsonl(&self.file)
    }

    /// Remove one memory entry by id or unique id prefix. An empty id, or a prefix that matches
    /// several entries, is an error (nothing is removed).
    pub fn remove(&self, id: &str) -> Result<bool> {
        let id = id.trim();
        if id.is_empty() {
            anyhow::bail!("id must not be empty");
        }
        let _g = FileLock::acquire(&self.file)?;
        let all = self.list()?;
        let target = match all.iter().find(|e| e.id == id) {
            Some(x) => x.id.clone(),
            None => {
                let hits: Vec<_> = all.iter().filter(|e| e.id.starts_with(id)).collect();
                match hits.as_slice() {
                    [] => return Ok(false),
                    [one] => one.id.clone(),
                    many => anyhow::bail!(
                        "ambiguous id prefix {id:?} matches {} entries; use more characters",
                        many.len()
                    ),
                }
            }
        };
        let kept: Vec<_> = all.iter().filter(|e| e.id != target).cloned().collect();
        write_jsonl(&self.file, &kept)?;
        Ok(true)
    }

    /// Keyword + tag + recency scored search; entries scoped to other repos are excluded.
    pub fn search(
        &self,
        query: &str,
        cwd: Option<&Path>,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>> {
        let q: HashSet<String> = tokens(query).into_iter().collect();
        let now = Utc::now();
        let mut scored: Vec<(f64, MemoryEntry)> = self
            .list()?
            .into_iter()
            .filter(|e| e.live_at(now))
            .filter(|e| scope_applies(&e.repo_scope, cwd))
            .filter_map(|e| {
                let mut hay: HashSet<String> = tokens(&e.text).into_iter().collect();
                hay.extend(e.tags.iter().flat_map(|t| tokens(t)));
                hay.extend(tokens(&e.kind));
                let hits = q.intersection(&hay).count() as f64;
                if !q.is_empty() && hits == 0.0 {
                    return None;
                }
                let age_days = (now - e.created).num_hours().max(0) as f64 / 24.0;
                let recency = 1.0 / (1.0 + age_days / 30.0);
                let scope_bonus = if e.repo_scope.is_some() { 0.5 } else { 0.0 };
                Some((hits * 2.0 + recency + scope_bonus, e))
            })
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        Ok(scored.into_iter().take(limit).map(|(_, e)| e).collect())
    }

    /// Drop entries older than `max_age_days` (except kind "pinned"), merge exact duplicates
    /// (same kind+text+scope, keeping newest, unioning tags), and cap to `max_entries` newest.
    /// Returns the number of entries removed.
    pub fn consolidate(&self, max_age_days: i64, max_entries: usize) -> Result<usize> {
        let _g = FileLock::acquire(&self.file)?;
        let all = self.list()?;
        let before = all.len();
        let now = Utc::now();
        let cutoff = now - chrono::Duration::days(max_age_days);
        // Pinned entries and the live value of a keyed fact never decay with age.
        let keep_always =
            |e: &MemoryEntry| e.kind == "pinned" || (e.key.is_some() && e.live_at(now));
        let mut out: Vec<MemoryEntry> = vec![];
        for e in all
            .into_iter()
            .filter(|e| keep_always(e) || e.created >= cutoff)
        {
            // Entries differing in key or validity window are different facts, not duplicates.
            let key = |x: &MemoryEntry| {
                (
                    x.kind.clone(),
                    x.text.to_lowercase(),
                    x.repo_scope.clone(),
                    x.key.clone(),
                    x.valid_from,
                    x.valid_until,
                )
            };
            if let Some(ex) = out.iter_mut().find(|x| key(x) == key(&e)) {
                let mut tags = ex.tags.clone();
                for t in &e.tags {
                    if !tags.contains(t) {
                        tags.push(t.clone());
                    }
                }
                *ex = MemoryEntry { tags, ..e };
            } else {
                out.push(e);
            }
        }
        if out.len() > max_entries {
            let mut idx: Vec<usize> = (0..out.len()).collect();
            // keep pinned first, then newest
            idx.sort_by_key(|&i| (!keep_always(&out[i]), std::cmp::Reverse(out[i].created)));
            let keep: HashSet<usize> = idx.into_iter().take(max_entries).collect();
            out = out
                .into_iter()
                .enumerate()
                .filter(|(i, _)| keep.contains(i))
                .map(|(_, e)| e)
                .collect();
        }
        out.sort_by_key(|e| e.created);
        write_jsonl(&self.file, &out)?;
        // The consolidator also rewrites the readable layers and prunes aged history.
        if let Some(dir) = self.file.parent() {
            let _ = crate::memlayers::rebuild(dir, &out);
            let _ = crate::memlayers::prune_history(dir, Utc::now());
        }
        Ok(before - out.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn add_search_remove() {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path());
        m.add(
            "fact",
            "The deploy uses Terraform",
            vec!["infra".into()],
            None,
        )
        .unwrap();
        let b = m
            .add(
                "fact",
                "Tests run with cargo nextest",
                vec![],
                Some("/repo/a".into()),
            )
            .unwrap();
        assert_eq!(m.search("terraform deploy", None, 5).unwrap().len(), 1);
        assert_eq!(m.search("nextest", None, 5).unwrap().len(), 0);
        assert_eq!(
            m.search("nextest", Some(Path::new("/repo/a/sub")), 5)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(m.search("infra", None, 5).unwrap().len(), 1);
        assert!(m.remove(&b.id).unwrap());
        assert_eq!(m.list().unwrap().len(), 1);
    }
    #[test]
    fn remove_rejects_empty_and_ambiguous_ids() {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path());
        let a = m.add("fact", "one", vec![], None).unwrap();
        m.add("fact", "two", vec![], None).unwrap();
        assert!(m.remove("").is_err());
        assert!(m.remove("  ").is_err());
        assert_eq!(m.list().unwrap().len(), 2);
        assert!(!m.remove("zzzzzzzz").unwrap());
        // A unique prefix still works; only that entry goes.
        assert!(m.remove(&a.id[..8]).unwrap());
        assert_eq!(m.list().unwrap().len(), 1);
        let mut all = m.list().unwrap();
        let mut dup = all[0].clone();
        dup.id = format!("{}x", &all[0].id[..7]);
        all.push(dup);
        write_jsonl(&m.file, &all).unwrap();
        let e = m.remove(&all[0].id[..7]).unwrap_err();
        assert!(e.to_string().contains("ambiguous"), "{e}");
        assert_eq!(m.list().unwrap().len(), 2);
    }
    #[test]
    fn consolidate_keeps_live_keyed_facts_and_distinct_validity_windows() {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path());
        let old = Utc::now() - chrono::Duration::days(100);
        let mk = |text: &str, key: Option<&str>, until: Option<DateTime<Utc>>| MemoryEntry {
            id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            kind: "preference".into(),
            text: text.into(),
            tags: vec![],
            repo_scope: None,
            created: old,
            valid_from: None,
            valid_until: until,
            key: key.map(String::from),
            confidence: None,
        };
        let live = mk("editor is helix", Some("pref.editor"), None);
        // Same text, but a closed window and a different key: history, not a duplicate.
        let closed = mk(
            "editor is helix",
            Some("pref.editor"),
            Some(old + chrono::Duration::days(1)),
        );
        let plain = mk("random old note", None, None);
        write_jsonl(&m.file, &[live.clone(), closed, plain]).unwrap();
        assert_eq!(m.consolidate(90, 100).unwrap(), 2);
        let l = m.list().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].id, live.id, "the only live value of the key survives");
        // Within the age limit, the live and the closed entry stay separate.
        let recent = Utc::now() - chrono::Duration::days(1);
        let a = MemoryEntry {
            created: recent,
            ..mk("same", Some("pref.x"), None)
        };
        let b = MemoryEntry {
            created: recent,
            ..mk(
                "same",
                Some("pref.x"),
                Some(recent + chrono::Duration::hours(1)),
            )
        };
        write_jsonl(&m.file, &[a, b]).unwrap();
        assert_eq!(m.consolidate(90, 100).unwrap(), 0);
    }

    #[test]
    fn consolidate_dedups_and_decays() {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path());
        m.add("fact", "same", vec!["a".into()], None).unwrap();
        m.add("fact", "Same", vec!["b".into()], None).unwrap();
        m.add("pinned", "keep", vec![], None).unwrap();
        let mut all = m.list().unwrap();
        all[2].created = Utc::now() - chrono::Duration::days(400);
        write_jsonl(&m.file, &all).unwrap();
        m.add("fact", "old", vec![], None).unwrap();
        let mut all = m.list().unwrap();
        all[3].created = Utc::now() - chrono::Duration::days(400);
        write_jsonl(&m.file, &all).unwrap();
        assert_eq!(m.consolidate(90, 100).unwrap(), 2);
        let l = m.list().unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l.iter().find(|e| e.kind == "fact").unwrap().tags.len(), 2);
    }
}
