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
        let e = MemoryEntry {
            id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            kind: kind.into(),
            text: text.trim().into(),
            tags,
            repo_scope,
            created: Utc::now(),
        };
        append_line(&self.file, &serde_json::to_string(&e)?)?;
        Ok(e)
    }

    /// All entries, oldest first.
    pub fn list(&self) -> Result<Vec<MemoryEntry>> {
        read_jsonl(&self.file)
    }

    pub fn remove(&self, id: &str) -> Result<bool> {
        let _g = FileLock::acquire(&self.file)?;
        let all = self.list()?;
        let kept: Vec<_> = all
            .iter()
            .filter(|e| !e.id.starts_with(id))
            .cloned()
            .collect();
        let removed = kept.len() != all.len();
        if removed {
            write_jsonl(&self.file, &kept)?;
        }
        Ok(removed)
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
        let cutoff = Utc::now() - chrono::Duration::days(max_age_days);
        let mut out: Vec<MemoryEntry> = vec![];
        for e in all
            .into_iter()
            .filter(|e| e.kind == "pinned" || e.created >= cutoff)
        {
            let key =
                |x: &MemoryEntry| (x.kind.clone(), x.text.to_lowercase(), x.repo_scope.clone());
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
            idx.sort_by_key(|&i| (out[i].kind != "pinned", std::cmp::Reverse(out[i].created)));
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
