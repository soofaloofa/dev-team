//! Lessons learned from user corrections, optionally scoped to a repo.
use super::{read_jsonl, scope_applies, tokens, write_jsonl, FileLock};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Lesson {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub repo_scope: Option<String>,
    pub created: DateTime<Utc>,
    /// `tool` | `preference` | `knowledge` (None = classify from the text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Writer: `user_explicit` rows are never deleted by the contradiction sweep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// `always` (default: injected whenever its scope applies) | `on_topic` (only when the
    /// message shares a word with it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply: Option<String>,
}

impl Lesson {
    /// True for a lesson that applies only when the query touches its topic.
    pub fn is_on_topic(&self) -> bool {
        self.apply.as_deref() == Some("on_topic")
    }
}

#[derive(Debug, Clone)]
pub struct LessonStore {
    file: PathBuf,
}

impl LessonStore {
    /// `file` is the lessons JSONL path.
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }
    pub fn default_location() -> Self {
        Self::new(crate::paths::lessons_file())
    }
    /// The backing JSONL file.
    pub fn path(&self) -> &Path {
        &self.file
    }

    /// Adds a lesson; an identical (case-insensitive) lesson in the same scope is not duplicated.
    pub fn add(&self, text: &str, repo_scope: Option<String>) -> Result<Lesson> {
        crate::memcfg::check_writes("lesson add")?;
        let text = text.trim().to_string();
        let _g = FileLock::acquire(&self.file)?;
        if let Some(ex) = self
            .list()?
            .into_iter()
            .find(|l| l.repo_scope == repo_scope && l.text.to_lowercase() == text.to_lowercase())
        {
            return Ok(ex);
        }
        let l = Lesson {
            id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            text,
            repo_scope,
            created: Utc::now(),
            category: None,
            source: None,
            apply: None,
        };
        // lock already held; append directly without re-locking via a separate fd
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)?;
        writeln!(f, "{}", serde_json::to_string(&l)?)?;
        Ok(l)
    }

    /// Replace the text of one lesson (id or unique prefix); returns the updated lesson.
    pub fn update_text(&self, id: &str, text: &str) -> Result<Option<Lesson>> {
        let (id, text) = (id.trim(), text.trim());
        if id.is_empty() || text.is_empty() {
            anyhow::bail!("id and text must not be empty");
        }
        let _g = FileLock::acquire(&self.file)?;
        let mut all = self.list()?;
        let hits: Vec<usize> = match all.iter().position(|l| l.id == id) {
            Some(i) => vec![i],
            None => (0..all.len())
                .filter(|&i| all[i].id.starts_with(id))
                .collect(),
        };
        match hits.as_slice() {
            [] => Ok(None),
            [i] => {
                all[*i].text = text.to_string();
                let out = all[*i].clone();
                write_jsonl(&self.file, &all)?;
                Ok(Some(out))
            }
            _ => anyhow::bail!("ambiguous id prefix {id:?}; use more characters"),
        }
    }

    /// Update the text and/or the `apply` setting (`always` | `on_topic`) of one lesson.
    pub fn update(
        &self,
        id: &str,
        text: Option<&str>,
        apply: Option<&str>,
    ) -> Result<Option<Lesson>> {
        if let Some(a) = apply {
            if !matches!(a, "always" | "on_topic") {
                anyhow::bail!("apply must be `always` or `on_topic`");
            }
        }
        if text.is_none() && apply.is_none() {
            anyhow::bail!("nothing to update (give text and/or apply)");
        }
        let id = id.trim();
        if id.is_empty() || text.is_some_and(|t| t.trim().is_empty()) {
            anyhow::bail!("id and text must not be empty");
        }
        let _g = FileLock::acquire(&self.file)?;
        let mut all = self.list()?;
        let hits: Vec<usize> = match all.iter().position(|l| l.id == id) {
            Some(i) => vec![i],
            None => (0..all.len())
                .filter(|&i| all[i].id.starts_with(id))
                .collect(),
        };
        match hits.as_slice() {
            [] => Ok(None),
            [i] => {
                if let Some(t) = text {
                    all[*i].text = t.trim().to_string();
                }
                if let Some(a) = apply {
                    all[*i].apply = (a != "always").then(|| a.to_string());
                }
                let out = all[*i].clone();
                write_jsonl(&self.file, &all)?;
                Ok(Some(out))
            }
            _ => anyhow::bail!("ambiguous id prefix {id:?}; use more characters"),
        }
    }

    pub fn list(&self) -> Result<Vec<Lesson>> {
        read_jsonl(&self.file)
    }

    /// Remove one lesson by id or unique id prefix. An empty id, or a prefix that matches
    /// several entries, is an error (nothing is removed).
    pub fn remove(&self, id: &str) -> Result<bool> {
        let id = id.trim();
        if id.is_empty() {
            anyhow::bail!("id must not be empty");
        }
        let _g = FileLock::acquire(&self.file)?;
        let all = self.list()?;
        let target = match all.iter().find(|l| l.id == id) {
            Some(x) => x.id.clone(),
            None => {
                let hits: Vec<_> = all.iter().filter(|l| l.id.starts_with(id)).collect();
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
        let kept: Vec<_> = all.iter().filter(|l| l.id != target).cloned().collect();
        write_jsonl(&self.file, &kept)?;
        Ok(true)
    }

    /// Lessons applicable to `cwd`, ranked: query-keyword overlap, repo-specific, then newest.
    pub fn relevant(&self, cwd: &Path, query: &str, limit: usize) -> Result<Vec<Lesson>> {
        let q: HashSet<String> = tokens(query).into_iter().collect();
        let mut v: Vec<(usize, bool, Lesson)> = self
            .list()?
            .into_iter()
            .filter(|l| scope_applies(&l.repo_scope, Some(cwd)))
            .map(|l| {
                let hits = tokens(&l.text)
                    .into_iter()
                    .filter(|t| q.contains(t))
                    .count();
                (hits, l.repo_scope.is_some(), l)
            })
            .collect();
        v.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(b.1.cmp(&a.1))
                .then(b.2.created.cmp(&a.2.created))
        });
        Ok(v.into_iter().take(limit).map(|x| x.2).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remove_rejects_empty_id() {
        let d = tempfile::tempdir().unwrap();
        let s = LessonStore::new(d.path().join("l.jsonl"));
        s.add("one", None).unwrap();
        s.add("two", None).unwrap();
        assert!(s.remove("").is_err());
        assert_eq!(s.list().unwrap().len(), 2);
    }

    #[test]
    fn lessons_flow() {
        let d = tempfile::tempdir().unwrap();
        let s = LessonStore::new(d.path().join("l.jsonl"));
        s.add("Always use pnpm", Some("/repo/web".into())).unwrap();
        s.add("Prefer small commits", None).unwrap();
        let dup = s.add("prefer small commits", None).unwrap();
        assert_eq!(s.list().unwrap().len(), 2);
        let r = s
            .relevant(Path::new("/repo/web/src"), "install with pnpm", 5)
            .unwrap();
        assert_eq!(r[0].text, "Always use pnpm");
        assert_eq!(s.relevant(Path::new("/other"), "pnpm", 5).unwrap().len(), 1);
        assert!(s.remove(&dup.id).unwrap());
        assert_eq!(s.list().unwrap().len(), 1);
    }
}
