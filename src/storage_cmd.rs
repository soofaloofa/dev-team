//! `dev-team sessions {inventory,trash,trash-list,restore,empty-trash,prune,close,revive}`.
use crate::engine::Engine;
use crate::store::trash::human_bytes;
use anyhow::{bail, Result};

fn is_live(id: &str) -> bool {
    crate::lifecycle::global().is_live(id)
}

pub fn inventory(eng: &Engine) -> Result<()> {
    let rows = eng.sessions().inventory(&is_live)?;
    let total: u64 = rows.iter().map(|r| r.bytes).sum();
    for r in &rows {
        println!(
            "{}\t{}\t{} msgs\t{}\t{}{}{}",
            r.meta.id,
            human_bytes(r.bytes),
            r.messages,
            r.meta.updated.format("%Y-%m-%d %H:%M"),
            crate::redact::redact(&r.meta.title),
            if r.live { "\t[live]" } else { "" },
            if r.meta.closed { "\t[closed]" } else { "" },
        );
    }
    println!("{} session(s), {}", rows.len(), human_bytes(total));
    Ok(())
}

pub fn trash(eng: &Engine, ids: &[String]) -> Result<()> {
    let mut full = vec![];
    for p in ids {
        full.push(eng.sessions().resolve(p)?);
    }
    let out = eng.sessions().trash(&full, &is_live)?;
    for id in &out.moved {
        println!("trashed {id}");
    }
    for (id, why) in &out.refused {
        println!("refused {id}: {why}");
    }
    if let Some(b) = out.batch {
        println!("batch {b} (restore with `sessions restore {b}`)");
    }
    if out.moved.is_empty() {
        bail!("nothing was trashed");
    }
    Ok(())
}

pub fn trash_list(eng: &Engine) -> Result<()> {
    for b in eng.sessions().list_trash()? {
        println!(
            "{}\t{}\t{} session(s)\t{}",
            b.batch,
            b.created.format("%Y-%m-%d %H:%M"),
            b.entries.len(),
            human_bytes(b.bytes)
        );
        for e in &b.entries {
            println!("  {}\t{}", e.id, crate::redact::redact(&e.title));
        }
    }
    Ok(())
}

pub fn restore(eng: &Engine, selector: &str) -> Result<()> {
    let out = eng.sessions().restore(selector)?;
    for id in &out.restored {
        println!("restored {id}");
    }
    for (id, why) in &out.refused {
        println!("refused {id}: {why}");
    }
    if out.restored.is_empty() {
        bail!("nothing was restored");
    }
    Ok(())
}

pub fn empty_trash(eng: &Engine, batch: Option<&str>, older_than: Option<i64>) -> Result<()> {
    let freed = match (batch, older_than) {
        (_, Some(d)) => eng.sessions().empty_trash_older_than(d)?,
        (b, None) => eng.sessions().empty_trash(b)?,
    };
    println!("freed {}", human_bytes(freed));
    Ok(())
}

/// Move sessions untouched for `days` to the trash (dry run unless `yes`).
pub fn prune(eng: &Engine, days: i64, yes: bool) -> Result<()> {
    if yes {
        let ad = crate::memcfg::SessionStorageSettings::load().archive_retention_days;
        let n = eng.sessions().cleanup_old_archives(ad).unwrap_or(0);
        if n > 0 {
            println!("removed {n} expired archive segment(s)");
        }
    }
    let c = eng.sessions().prune_candidates(days, &is_live)?;
    for m in &c {
        println!("{}\t{}\t{}", m.id, m.updated.format("%Y-%m-%d"), m.title);
    }
    if !yes {
        println!(
            "{} session(s) idle for {days}+ days; rerun with --yes to move them to the trash",
            c.len()
        );
        return Ok(());
    }
    if c.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = c.into_iter().map(|m| m.id).collect();
    let out = eng.sessions().trash(&ids, &is_live)?;
    println!("trashed {} session(s)", out.moved.len());
    Ok(())
}

pub fn set_closed(eng: &Engine, id: &str, closed: bool) -> Result<()> {
    let id = eng.sessions().resolve(id)?;
    if closed {
        crate::lifecycle::global().stop(&id, "cli");
    }
    eng.sessions().set_closed(&id, closed)?;
    println!("{} {id}", if closed { "closed" } else { "revived" });
    Ok(())
}
