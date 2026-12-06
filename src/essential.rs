//! Essential context: the small block that is injected into every system prompt regardless of
//! the query (the always-on layer under on-demand recall). Sources, in order:
//!
//! 1. `<dev-team home>/essential.md`          (user-wide, hand written)
//! 2. `<cwd>/.dev-team/essential.md`          (project, hand written)
//! 3. memory entries of kind `pinned` / `essential` that apply to `cwd` (global first, then the
//!    repo-scoped ones, newest first within each)
//!
//! The block is redacted and capped to a character budget; whole items are dropped (never cut
//! mid-item) once the budget is spent, and the cut is reported with a trailing note.
use crate::store::memory::MemoryStore;
use std::collections::HashSet;
use std::path::Path;

pub const ESSENTIAL_KINDS: &[&str] = &["pinned", "essential"];
const MAX_ITEM_CHARS: usize = 600;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Essential {
    /// Markdown body (without a heading); empty when nothing is essential.
    pub text: String,
    /// Memory ids rendered into `text`, so recall can skip them.
    pub ids: HashSet<String>,
    /// Items that did not fit the budget.
    pub dropped: usize,
}

impl Essential {
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max).collect();
        t.push('…');
        t
    }
}

fn file_items(path: &Path) -> Vec<String> {
    let Ok(t) = std::fs::read_to_string(path) else {
        return vec![];
    };
    // paragraphs; a leading `---` frontmatter block is not content
    let t = t.trim_start_matches('\u{feff}');
    let body = match t.strip_prefix("---\n") {
        Some(rest) => rest.split_once("\n---").map(|x| x.1).unwrap_or(t),
        None => t,
    };
    body.split("\n\n")
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

pub fn build_in(home: &Path, cwd: &Path, mem: &MemoryStore, budget: usize) -> Essential {
    let mut items: Vec<(String, Option<String>)> = vec![];
    for p in [
        home.join("essential.md"),
        cwd.join(".dev-team").join("essential.md"),
    ] {
        items.extend(file_items(&p).into_iter().map(|t| (t, None)));
    }
    let mut pinned: Vec<_> = mem
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| ESSENTIAL_KINDS.contains(&e.kind.as_str()))
        .filter(|e| crate::store::scope_applies(&e.repo_scope, Some(cwd)))
        .collect();
    pinned.sort_by(|a, b| {
        a.repo_scope
            .is_some()
            .cmp(&b.repo_scope.is_some())
            .then(b.created.cmp(&a.created))
    });
    items.extend(pinned.into_iter().map(|e| (e.text, Some(e.id))));

    let mut out = Essential::default();
    let mut used = 0usize;
    for (text, id) in items {
        let line = format!(
            "- {}",
            clip(
                &crate::redact::redact(&text.replace('\n', " ")),
                MAX_ITEM_CHARS
            )
        );
        let n = line.chars().count() + 1;
        if used + n > budget {
            out.dropped += 1;
            continue;
        }
        used += n;
        out.text.push_str(&line);
        out.text.push('\n');
        if let Some(id) = id {
            out.ids.insert(id);
        }
    }
    if out.dropped > 0 {
        out.text.push_str(&format!(
            "[{} more essential item(s) omitted: over budget]\n",
            out.dropped
        ));
    }
    out
}

pub fn build(cwd: &Path, mem: &MemoryStore, budget: usize) -> Essential {
    build_in(&crate::paths::home(), cwd, mem, budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_files_and_pinned_scoped_and_budgeted() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let cwd = d.path().join("repo");
        std::fs::create_dir_all(cwd.join(".dev-team")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("essential.md"),
            "---\nx: y\n---\nI am Kevin.\n\nPrefers terse answers.",
        )
        .unwrap();
        std::fs::write(cwd.join(".dev-team/essential.md"), "Repo uses pnpm").unwrap();
        let m = MemoryStore::new(d.path().join("m"));
        let g = m.add("pinned", "global pin", vec![], None).unwrap();
        let r = m
            .add(
                "essential",
                "repo pin",
                vec![],
                Some(cwd.to_string_lossy().into()),
            )
            .unwrap();
        m.add("pinned", "other repo", vec![], Some("/elsewhere".into()))
            .unwrap();
        m.add("fact", "plain fact", vec![], None).unwrap();
        let e = build_in(&home, &cwd, &m, 1000);
        let order: Vec<&str> = e.text.lines().collect();
        assert_eq!(order[0], "- I am Kevin.");
        assert!(e.text.contains("Prefers terse"));
        assert!(e.text.contains("Repo uses pnpm"));
        assert!(!e.text.contains("other repo") && !e.text.contains("plain fact"));
        assert!(e.text.find("global pin").unwrap() < e.text.find("repo pin").unwrap());
        assert!(e.ids.contains(&g.id) && e.ids.contains(&r.id));
        // tight budget drops whole items and says so
        let t = build_in(&home, &cwd, &m, 40);
        assert!(t.dropped > 0 && t.text.contains("omitted"), "{t:?}");
        assert!(t
            .text
            .lines()
            .filter(|l| l.starts_with("- "))
            .all(|l| l.len() <= 40));
    }

    #[test]
    fn redacts_and_empty_is_empty() {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path().join("m"));
        assert!(build_in(d.path(), d.path(), &m, 500).is_empty());
        m.add("pinned", "key AKIAABCDEFGHIJKLMNOP is pinned", vec![], None)
            .unwrap();
        let e = build_in(d.path(), d.path(), &m, 500);
        assert!(!e.text.contains("AKIAABCDEFGHIJKLMNOP"), "{}", e.text);
    }
}
