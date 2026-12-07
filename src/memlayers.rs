//! Memory layers on top of the flat `memory.jsonl`: `preferences.md` and `projects.md`
//! (rewritten by the consolidator), dated `history/YYYY-MM-DD.md` daily summaries with age tiers,
//! the first-turn `[Memory activity]` block, and the `memory show|stats|export|import|backup`
//! commands.
//!
//! History tiers on read: the last [`FULL_DAYS`] days in full; up to [`FIRST_ONLY_DAYS`] days the
//! first entry of each day plus a count; up to [`PRUNE_DAYS`] days counts only; older files are
//! pruned.
use crate::store::memory::{valid_key, AddOpts, MemoryEntry, MemoryStore};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use clap::Subcommand;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Ages 0..FULL_DAYS-1 are read in full (days 0-13).
pub const FULL_DAYS: i64 = 14;
/// Ages up to this read as the first entry plus a count (days 14-60).
pub const FIRST_ONLY_DAYS: i64 = 60;
/// Ages up to this read as a count only (days 61-180); older days are kept but not returned.
pub const COUNT_ONLY_DAYS: i64 = 180;
/// Hard ceiling of `memory.history_max_days`.
pub const PRUNE_DAYS: i64 = 365;

/// Days of daily history kept: `memory.history_max_days` clamped 7..=365.
pub fn history_keep_days() -> i64 {
    crate::memcfg::MemorySettings::load()
        .history_max_days
        .clamp(7, PRUNE_DAYS)
}
pub const EXPORT_VERSION: u32 = 1;

fn dir_of(store: &MemoryStore) -> PathBuf {
    store
        .path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn history_dir(dir: &Path) -> PathBuf {
    dir.join("history")
}

/// A named store lives under `<memory dir>/stores/<name>/`.
pub fn named_store(base: &MemoryStore, name: Option<&str>) -> Result<MemoryStore> {
    let Some(n) = name.filter(|n| !n.is_empty() && *n != "default") else {
        return Ok(base.clone());
    };
    if !n
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || n.len() > 40
    {
        bail!("store names are letters, digits, '-' and '_' (max 40)");
    }
    Ok(MemoryStore::new(dir_of(base).join("stores").join(n)))
}

// ------------------------------------------------------------------ preferences / projects

fn is_pref(e: &MemoryEntry) -> bool {
    e.kind == "preference" || e.key.as_deref().is_some_and(|k| k.starts_with("pref."))
}
fn is_project(e: &MemoryEntry) -> bool {
    e.kind == "project" || e.key.as_deref().is_some_and(|k| k.starts_with("project."))
}

pub fn render_preferences(entries: &[MemoryEntry], now: DateTime<Utc>) -> String {
    let mut s = String::from("# Preferences\n\n");
    for e in entries.iter().filter(|e| is_pref(e) && e.live_at(now)) {
        s.push_str(&format!(
            "- {}{}\n",
            e.text.replace('\n', " "),
            e.key
                .as_ref()
                .map(|k| format!(" ({k})"))
                .unwrap_or_default()
        ));
    }
    s
}

pub fn render_projects(entries: &[MemoryEntry], now: DateTime<Utc>) -> String {
    let mut by: std::collections::BTreeMap<String, Vec<&MemoryEntry>> = Default::default();
    for e in entries.iter().filter(|e| is_project(e) && e.live_at(now)) {
        by.entry(e.repo_scope.clone().unwrap_or_else(|| "Global".into()))
            .or_default()
            .push(e);
    }
    let mut s = String::from("# Projects\n\n");
    for (scope, es) in by {
        s.push_str(&format!("## {scope}\n"));
        for e in es {
            s.push_str(&format!("- {}\n", e.text.replace('\n', " ")));
        }
        s.push('\n');
    }
    s
}

/// Rewrite `preferences.md` and `projects.md` from the live entries (the consolidator calls this).
pub fn rebuild(dir: &Path, entries: &[MemoryEntry]) -> Result<()> {
    let now = Utc::now();
    crate::store::atomic_write(
        &dir.join("preferences.md"),
        render_preferences(entries, now).as_bytes(),
    )?;
    crate::store::atomic_write(
        &dir.join("projects.md"),
        render_projects(entries, now).as_bytes(),
    )?;
    Ok(())
}

// ------------------------------------------------------------------ history

/// Append one summary line to today's `history/YYYY-MM-DD.md`.
pub fn record_history(dir: &Path, now: DateTime<Utc>, text: &str) -> Result<()> {
    let hd = history_dir(dir);
    std::fs::create_dir_all(&hd)?;
    let p = hd.join(format!("{}.md", now.format("%Y-%m-%d")));
    let line = format!(
        "- {} {}",
        now.format("%H:%M"),
        crate::redact::redact(text).replace('\n', " ")
    );
    crate::store::append_line(&p, &line)
}

#[derive(Debug, Clone, PartialEq)]
pub struct DayEntries {
    pub date: NaiveDate,
    pub lines: Vec<String>,
}

pub fn read_history(dir: &Path) -> Vec<DayEntries> {
    let mut v: Vec<DayEntries> = std::fs::read_dir(history_dir(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let date = NaiveDate::parse_from_str(p.file_stem()?.to_str()?, "%Y-%m-%d").ok()?;
            let lines = std::fs::read_to_string(&p)
                .ok()?
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(String::from)
                .collect();
            Some(DayEntries { date, lines })
        })
        .collect();
    v.sort_by_key(|d| d.date);
    v
}

/// Delete day files older than [`PRUNE_DAYS`]. Returns how many were removed.
pub fn prune_history(dir: &Path, now: DateTime<Utc>) -> usize {
    let cutoff = now.date_naive() - Duration::days(history_keep_days());
    let mut n = 0;
    for d in read_history(dir) {
        if d.date < cutoff
            && std::fs::remove_file(history_dir(dir).join(format!("{}.md", d.date))).is_ok()
        {
            n += 1;
        }
    }
    n
}

/// Render the history with age decay, newest day first. `since` drops older days.
pub fn render_history(days: &[DayEntries], now: DateTime<Utc>, since: Option<NaiveDate>) -> String {
    let today = now.date_naive();
    let mut out = String::new();
    for d in days.iter().rev() {
        if since.is_some_and(|s| d.date < s) {
            continue;
        }
        let age = (today - d.date).num_days();
        if age > COUNT_ONLY_DAYS {
            continue; // retained on disk (up to history_max_days) but not returned
        }
        out.push_str(&format!("## {}\n", d.date));
        if age < FULL_DAYS {
            for l in &d.lines {
                out.push_str(l);
                out.push('\n');
            }
        } else if age <= FIRST_ONLY_DAYS {
            if let Some(f) = d.lines.first() {
                out.push_str(f);
                out.push('\n');
            }
            if d.lines.len() > 1 {
                out.push_str(&format!("(+{} more)\n", d.lines.len() - 1));
            }
        } else {
            out.push_str(&format!(
                "{} entr{}\n",
                d.lines.len(),
                if d.lines.len() == 1 { "y" } else { "ies" }
            ));
        }
        out.push('\n');
    }
    out
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct ActivityCfg {
    inject_activity: bool,
    activity_days: i64,
}
impl Default for ActivityCfg {
    fn default() -> Self {
        Self {
            inject_activity: false,
            activity_days: 3,
        }
    }
}

/// The first-turn `[Memory activity]` block (`memory.inject_activity`, default off): the last few
/// days of consolidation summaries. Empty when there is nothing or the setting is off.
pub fn activity_block(dir: &Path, now: DateTime<Utc>) -> String {
    let cfg: ActivityCfg = crate::memcfg::section("memory");
    activity_block_with(dir, now, cfg.inject_activity, cfg.activity_days)
}

fn activity_block_with(dir: &Path, now: DateTime<Utc>, on: bool, days: i64) -> String {
    if !on {
        return String::new();
    }
    let since = now.date_naive() - Duration::days(days.clamp(1, 14));
    let body = render_history(&read_history(dir), now, Some(since));
    if body.trim().is_empty() {
        return String::new();
    }
    format!("\n[Memory activity]\n{}", body.trim_end())
}

// ------------------------------------------------------------------ export / import / stats

pub fn export_json(store: &MemoryStore) -> Result<Value> {
    Ok(
        json!({"version": EXPORT_VERSION, "exported": Utc::now().to_rfc3339(), "entries": store.list()?}),
    )
}

/// Validate and import an export. Entries already present (same kind+text+scope) are skipped.
/// All-or-nothing: any invalid entry rejects the whole file.
pub fn import_json(store: &MemoryStore, v: &Value) -> Result<(usize, usize)> {
    if v.get("version").and_then(|x| x.as_u64()) != Some(EXPORT_VERSION as u64) {
        bail!("unsupported export version (expected {EXPORT_VERSION})");
    }
    let arr = v
        .get("entries")
        .and_then(|x| x.as_array())
        .context("missing `entries` array")?;
    let mut parsed: Vec<MemoryEntry> = Vec::new();
    for (i, e) in arr.iter().enumerate() {
        let m: MemoryEntry =
            serde_json::from_value(e.clone()).with_context(|| format!("entry {i} is malformed"))?;
        if m.text.trim().is_empty() || m.text.len() > 20_000 || m.kind.trim().is_empty() {
            bail!("entry {i}: empty or oversized text/kind");
        }
        if let Some(k) = &m.key {
            if !valid_key(k) {
                bail!("entry {i}: bad key {k:?}");
            }
        }
        if let (Some(f), Some(u)) = (m.valid_from, m.valid_until) {
            if u <= f {
                bail!("entry {i}: valid_until is not after valid_from");
            }
        }
        parsed.push(m);
    }
    let have: std::collections::HashSet<(String, String, Option<String>)> = store
        .list()?
        .into_iter()
        .map(|e| (e.kind, e.text.to_lowercase(), e.repo_scope))
        .collect();
    let (mut added, mut skipped) = (0, 0);
    for m in parsed {
        if have.contains(&(m.kind.clone(), m.text.to_lowercase(), m.repo_scope.clone())) {
            skipped += 1;
            continue;
        }
        crate::store::append_line(store.path(), &serde_json::to_string(&m)?)?;
        added += 1;
    }
    Ok((added, skipped))
}

pub fn stats_json(store: &MemoryStore, now: DateTime<Utc>) -> Result<Value> {
    let all = store.list()?;
    let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
    for e in &all {
        *kinds.entry(e.kind.clone()).or_default() += 1;
    }
    let live = all.iter().filter(|e| e.live_at(now)).count();
    let hist = read_history(&dir_of(store));
    Ok(json!({
        "entries": all.len(), "live": live, "expired_or_future": all.len() - live,
        "kinds": kinds, "keyed": all.iter().filter(|e| e.key.is_some()).count(),
        "history_days": hist.len(), "history_entries": hist.iter().map(|d| d.lines.len()).sum::<usize>(),
        "oldest": all.iter().map(|e| e.created).min().map(|d| d.to_rfc3339()),
    }))
}

// ------------------------------------------------------------------ CLI

#[derive(Subcommand, Debug, Clone)]
pub enum MemoryExtCmd {
    /// Show a memory layer: preferences, projects or history (default: preferences).
    Show {
        #[arg(default_value = "preferences")]
        layer: String,
        #[arg(long, default_value = "md")]
        format: String,
        /// History only: show days on/after this date (YYYY-MM-DD or 7d).
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        store: Option<String>,
    },
    /// Counts by kind, validity and history coverage.
    Stats {
        #[arg(long)]
        store: Option<String>,
    },
    /// Export every entry as JSON (stdout, or a file).
    Export {
        file: Option<PathBuf>,
        /// Also include the markdown layer (`markdown: {preferences, projects, history[]}`).
        #[arg(long)]
        include_markdown: bool,
        #[arg(long)]
        store: Option<String>,
    },
    /// Import a JSON export (validated; duplicates skipped).
    Import {
        file: PathBuf,
        #[arg(long)]
        store: Option<String>,
    },
    /// Scan memory, lessons and history for injection-like content, secrets and hidden characters.
    Audit {
        #[arg(long)]
        store: Option<String>,
    },
    /// Save facts from a text/Markdown file (one fact per line or bullet; max 200, 256 KiB).
    ImportText {
        file: PathBuf,
        /// Save every proposed fact without asking.
        #[arg(long)]
        yes: bool,
        /// List the new facts and write nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        store: Option<String>,
    },
    /// Import preferences.md / projects.md bullets as memory entries.
    Migrate {
        #[arg(long)]
        store: Option<String>,
    },
    /// Write a memory backup now, list backups, or restore one by name.
    Backup {
        #[arg(long)]
        list: bool,
        #[arg(long)]
        restore: Option<String>,
        #[arg(long, default_value_t = 5)]
        keep: usize,
    },
    /// Rebuild preferences.md / projects.md from the entries and prune old history.
    Rebuild {
        #[arg(long)]
        store: Option<String>,
    },
}

pub fn run_ext(base: &MemoryStore, cmd: MemoryExtCmd) -> Result<()> {
    match cmd {
        MemoryExtCmd::Show {
            layer,
            format,
            since,
            store,
        } => {
            let st = named_store(base, store.as_deref())?;
            let dir = dir_of(&st);
            let now = Utc::now();
            let entries = st.list()?;
            let since_d = since
                .as_deref()
                .map(crate::memrecall::parse_time)
                .transpose()?
                .map(|t| t.date_naive());
            match (layer.as_str(), format.as_str()) {
                ("preferences", "md") => print!("{}", render_preferences(&entries, now)),
                ("projects", "md") => print!("{}", render_projects(&entries, now)),
                ("history", "md") => print!("{}", render_history(&read_history(&dir), now, since_d)),
                ("preferences", "json") => print_json(&crate::memverbs::snapshot(&dir, &entries, None)["preferences"])?,
                ("projects", "json") => print_json(&crate::memverbs::snapshot(&dir, &entries, None)["projects"])?,
                ("history", "json") => {
                    print_json(&crate::memverbs::snapshot(&dir, &entries, since_d)["history"])?
                }
                (l, f) => bail!("unknown layer/format `{l}`/`{f}` (layers: preferences, projects, history; formats: md, json)"),
            }
        }
        MemoryExtCmd::Stats { store } => {
            let st = named_store(base, store.as_deref())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&stats_json(&st, Utc::now())?)?
            );
        }
        MemoryExtCmd::Export {
            file,
            include_markdown,
            store,
        } => {
            let st = named_store(base, store.as_deref())?;
            let mut v = export_json(&st)?;
            if include_markdown {
                v["markdown"] = crate::memverbs::snapshot(&dir_of(&st), &st.list()?, None);
            }
            let s = serde_json::to_string_pretty(&v)?;
            match file {
                Some(f) => {
                    std::fs::write(&f, s)?;
                    eprintln!("exported to {}", f.display());
                }
                None => println!("{s}"),
            }
        }
        MemoryExtCmd::Import { file, store } => {
            let st = named_store(base, store.as_deref())?;
            let v: Value = serde_json::from_str(
                &std::fs::read_to_string(&file)
                    .with_context(|| format!("read {}", file.display()))?,
            )
            .context("not valid JSON")?;
            let (a, s) = import_json(&st, &v)?;
            println!("imported {a}, skipped {s} duplicate(s)");
        }
        MemoryExtCmd::Audit { store } => crate::memverbs::audit(
            base,
            &crate::store::lessons::LessonStore::default_location(),
            store.as_deref(),
        )?,
        MemoryExtCmd::ImportText {
            file,
            yes,
            dry_run,
            store,
        } => crate::memverbs::import_text(
            base,
            &crate::store::lessons::LessonStore::default_location(),
            &file,
            yes,
            dry_run,
            store.as_deref(),
        )?,
        MemoryExtCmd::Migrate { store } => {
            let (a, s) = crate::memverbs::migrate(base, store.as_deref())?;
            println!("Migration complete:\n  Added:   {a}\n  Skipped: {s}");
        }
        MemoryExtCmd::Backup {
            list,
            restore,
            keep,
        } => {
            let home = crate::paths::home();
            if list {
                for p in crate::membackup::list(&home) {
                    println!(
                        "{}",
                        p.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default()
                    );
                }
            } else if let Some(name) = restore {
                restore_backup(&home, &name, &dir_of(base))?;
                println!("restored {name}");
            } else {
                match crate::membackup::backup(&home, keep, Utc::now())? {
                    Some(p) => println!("{}", p.display()),
                    None => println!("nothing to back up"),
                }
            }
        }
        MemoryExtCmd::Rebuild { store } => {
            let st = named_store(base, store.as_deref())?;
            rebuild(&dir_of(&st), &st.list()?)?;
            println!(
                "pruned {} history file(s)",
                prune_history(&dir_of(&st), Utc::now())
            );
        }
    }
    Ok(())
}

fn print_json<T: serde::Serialize>(v: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

/// Restore a backup directory over the memory dir. The current memory dir is first moved to a
/// `superseded-<stamp>` sibling so nothing is lost; the name must be a backup under `<home>/backups`.
pub fn restore_backup(home: &Path, name: &str, mem_dir: &Path) -> Result<()> {
    if name.contains('/') || name.contains("..") || !name.starts_with(crate::membackup::PREFIX) {
        bail!("invalid backup name {name:?}");
    }
    let src = crate::membackup::backups_dir(home).join(name);
    if !src.is_dir() {
        bail!("no such backup {name:?}");
    }
    // backups hold a copy of the memory dir at their root (memory.jsonl, ...)
    let payload = if src.join("memory").is_dir() {
        src.join("memory")
    } else {
        src.clone()
    };
    if !payload.join("memory.jsonl").exists() {
        bail!("backup {name:?} has no memory.jsonl");
    }
    if mem_dir.exists() {
        let sup = mem_dir.with_file_name(format!(
            "{}.superseded-{}",
            mem_dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            Utc::now().format("%Y%m%dT%H%M%S")
        ));
        std::fs::rename(mem_dir, sup)?;
    }
    copy_tree(&payload, mem_dir)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let (f, t) = (e.path(), dst.join(e.file_name()));
        if e.file_type()?.is_dir() {
            copy_tree(&f, &t)?;
        } else {
            std::fs::copy(&f, &t)?;
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn _opts_used(_: AddOpts) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(n: i64, lines: usize) -> DayEntries {
        DayEntries {
            date: (Utc::now() - Duration::days(n)).date_naive(),
            lines: (0..lines)
                .map(|i| format!("- 10:0{i} note {n}-{i}"))
                .collect(),
        }
    }

    #[test]
    fn history_decays_by_age_and_prunes() {
        let now = Utc::now();
        let out = render_history(
            &[day(200, 3), day(120, 3), day(40, 3), day(2, 3)],
            now,
            None,
        );
        assert!(out.contains("note 2-0") && out.contains("note 2-1") && out.contains("note 2-2"));
        assert!(
            out.contains("note 40-0") && !out.contains("note 40-1") && out.contains("(+2 more)")
        );
        assert!(out.contains("3 entries") && !out.contains("note 120-0"));
        assert!(
            !out.contains(&day(200, 1).date.to_string()),
            "181+ days are not returned"
        );
        // tier edges: day 13 full, day 14 first-only, day 60 first-only, day 61 count-only
        let edge = |n| render_history(&[day(n, 2)], now, None);
        assert!(edge(13).contains("note 13-1"));
        assert!(!edge(14).contains("note 14-1") && edge(14).contains("(+1 more)"));
        assert!(edge(60).contains("(+1 more)") && edge(61).contains("2 entries"));
        assert!(edge(180).contains("2 entries") && edge(181).is_empty());
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(history_dir(d.path())).unwrap();
        for n in [400, 380, 5] {
            let dt = (now - Duration::days(n)).date_naive();
            std::fs::write(history_dir(d.path()).join(format!("{dt}.md")), "- x\n").unwrap();
        }
        assert_eq!(prune_history(d.path(), now), 2);
        assert_eq!(read_history(d.path()).len(), 1);
    }

    #[test]
    fn record_and_activity_block() {
        let d = tempfile::tempdir().unwrap();
        record_history(d.path(), Utc::now(), "sess: 2 fact(s)").unwrap();
        assert!(activity_block_with(d.path(), Utc::now(), false, 3).is_empty());
        let b = activity_block_with(d.path(), Utc::now(), true, 3);
        assert!(
            b.starts_with("\n[Memory activity]\n") && b.contains("sess: 2 fact(s)"),
            "{b}"
        );
    }

    #[test]
    fn layers_render_live_entries_only() {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path().join("m"));
        let mk = |kind: &str, text: &str, key: Option<&str>| AddOpts {
            kind: kind.into(),
            text: text.into(),
            key: key.map(String::from),
            ..Default::default()
        };
        m.add_with(mk("preference", "uses vim", Some("pref.editor")))
            .unwrap();
        m.add_with(mk("preference", "uses helix", Some("pref.editor")))
            .unwrap();
        m.add_with(mk("project", "api is in go", None)).unwrap();
        let es = m.list().unwrap();
        let p = render_preferences(&es, Utc::now());
        assert!(
            p.contains("uses helix (pref.editor)") && !p.contains("vim"),
            "{p}"
        );
        assert!(render_projects(&es, Utc::now()).contains("## Global\n- api is in go"));
        rebuild(&dir_of(&m), &es).unwrap();
        assert!(
            dir_of(&m).join("preferences.md").exists() && dir_of(&m).join("projects.md").exists()
        );
    }

    #[test]
    fn export_import_roundtrip_validates() {
        let d = tempfile::tempdir().unwrap();
        let a = MemoryStore::new(d.path().join("a"));
        a.add("fact", "alpha fact", vec!["t".into()], None).unwrap();
        let b = MemoryStore::new(d.path().join("b"));
        let v = export_json(&a).unwrap();
        assert_eq!(import_json(&b, &v).unwrap(), (1, 0));
        assert_eq!(import_json(&b, &v).unwrap(), (0, 1));
        assert!(import_json(&b, &json!({"version": 9, "entries": []})).is_err());
        let mut bad = v.clone();
        bad["entries"][0]["key"] = json!("nope.key");
        assert!(import_json(&MemoryStore::new(d.path().join("c")), &bad).is_err());
        assert_eq!(
            MemoryStore::new(d.path().join("c")).list().unwrap().len(),
            0
        );
        let s = stats_json(&b, Utc::now()).unwrap();
        assert_eq!(s["entries"], 1);
    }

    #[test]
    fn named_stores_and_restore() {
        let d = tempfile::tempdir().unwrap();
        let base = MemoryStore::new(d.path().join("memory"));
        assert!(named_store(&base, Some("../x")).is_err());
        let n = named_store(&base, Some("work")).unwrap();
        assert!(n.path().ends_with("memory/stores/work/memory.jsonl"));
        // restore
        base.add("fact", "before", vec![], None).unwrap();
        let home = d.path().join("home");
        let bk = crate::membackup::backups_dir(&home).join("memory-20250101T000000");
        std::fs::create_dir_all(&bk).unwrap();
        std::fs::write(bk.join("memory.jsonl"), "").unwrap();
        assert!(restore_backup(&home, "../evil", &dir_of(&base)).is_err());
        assert!(restore_backup(&home, "memory-missing", &dir_of(&base)).is_err());
        restore_backup(&home, "memory-20250101T000000", &dir_of(&base)).unwrap();
        assert_eq!(base.list().unwrap().len(), 0);
        let sup: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("superseded"))
            .collect();
        assert_eq!(sup.len(), 1);
    }
}
