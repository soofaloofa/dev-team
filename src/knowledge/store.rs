//! SQLite storage: sources -> items -> chunks (+FTS5), entity graph, embeddings.
use super::embed::{from_blob, to_blob};
use super::graph::Extraction;
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

/// `(item_id, source_id, label, hash, full text)` of an item, for the dedup sweep.
pub type DedupRow = (i64, i64, String, String, String);

pub struct Store {
    conn: Mutex<Connection>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SourceInfo {
    pub id: i64,
    pub kind: String,
    pub uri: String,
    pub title: String,
    pub items: i64,
    pub chunks: i64,
    pub added_at: String,
    pub synced_at: Option<String>,
}

/// Per-file scan state for folder sources. `status`: done | skipped | failed | deduped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
    pub mtime_ns: i64,
    pub size: i64,
    pub sha: String,
    pub status: String,
    pub error: Option<String>,
}

pub struct PreparedChunk {
    /// Stored with fallback (regex) extraction; the LLM backfill should redo it.
    pub pending_extraction: bool,
    pub text: String,
    pub extraction: Extraction,
    pub embedding: Option<(String, Vec<f32>)>,
}

#[derive(Debug, Clone)]
pub struct ChunkRow {
    pub id: i64,
    pub text: String,
    pub item_label: String,
    pub item_title: String,
    pub source_kind: String,
    pub source_uri: String,
    pub source_id: i64,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Stats {
    pub sources: i64,
    pub items: i64,
    pub chunks: i64,
    pub entities: i64,
    pub edges: i64,
    pub embedded: i64,
    pub embedding_sigs: BTreeMap<String, i64>,
}

/// One row of the per-source breakdown; `id: None` is the sourceless bucket.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SourceCount {
    pub id: Option<i64>,
    pub name: String,
    pub documents: i64,
    pub items: i64,
}

/// Library totals with a per-source breakdown that reconciles exactly to them. A document is a
/// distinct `(source, content hash)`; an item is one retrievable chunk.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct AggStats {
    pub sources: i64,
    pub documents: i64,
    pub items: i64,
    pub per_source: Vec<SourceCount>,
}

const SCHEMA: &str = "
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS sources(
  id INTEGER PRIMARY KEY, kind TEXT NOT NULL, uri TEXT NOT NULL, title TEXT NOT NULL,
  added_at TEXT NOT NULL, synced_at TEXT, UNIQUE(kind, uri));
CREATE TABLE IF NOT EXISTS items(
  id INTEGER PRIMARY KEY, source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
  label TEXT NOT NULL, title TEXT NOT NULL, hash TEXT NOT NULL, indexed_at TEXT NOT NULL,
  UNIQUE(source_id, label));
CREATE TABLE IF NOT EXISTS chunks(
  id INTEGER PRIMARY KEY, item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  ord INTEGER NOT NULL, text TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS chunks_item ON chunks(item_id);
CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
  text, content='chunks', content_rowid='id', tokenize='porter unicode61');
CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
  INSERT INTO chunks_fts(rowid, text) VALUES (new.id, new.text); END;
CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
  INSERT INTO chunks_fts(chunks_fts, rowid, text) VALUES('delete', old.id, old.text); END;
CREATE TABLE IF NOT EXISTS entities(
  id INTEGER PRIMARY KEY, norm TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS mentions(
  entity_id INTEGER NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
  chunk_id INTEGER NOT NULL REFERENCES chunks(id) ON DELETE CASCADE,
  PRIMARY KEY(entity_id, chunk_id));
CREATE INDEX IF NOT EXISTS mentions_chunk ON mentions(chunk_id);
CREATE TABLE IF NOT EXISTS edges(
  src INTEGER NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
  dst INTEGER NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
  relation TEXT NOT NULL,
  chunk_id INTEGER NOT NULL REFERENCES chunks(id) ON DELETE CASCADE);
CREATE INDEX IF NOT EXISTS edges_src ON edges(src);
CREATE INDEX IF NOT EXISTS edges_dst ON edges(dst);
CREATE TABLE IF NOT EXISTS source_locations(
  item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  source_id INTEGER NOT NULL, label TEXT NOT NULL,
  PRIMARY KEY(item_id, source_id, label));
CREATE TABLE IF NOT EXISTS folder_files(
  source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
  rel TEXT NOT NULL, mtime_ns INTEGER NOT NULL, size INTEGER NOT NULL, sha TEXT NOT NULL,
  status TEXT NOT NULL, error TEXT, updated_at TEXT NOT NULL,
  PRIMARY KEY(source_id, rel));
CREATE TABLE IF NOT EXISTS embeddings(
  chunk_id INTEGER PRIMARY KEY REFERENCES chunks(id) ON DELETE CASCADE,
  sig TEXT NOT NULL, dim INTEGER NOT NULL, vec BLOB NOT NULL);
";

/// `ALTER TABLE .. ADD COLUMN` that tolerates another process adding the same column between
/// the existence check and the ALTER (watcher daemon and CLI opening an old DB together).
fn add_column(c: &Connection, table: &str, col: &str, ddl: &str) -> Result<()> {
    let has: bool = c
        .prepare(&format!(
            "SELECT 1 FROM pragma_table_info('{table}') WHERE name='{col}'"
        ))?
        .exists([])?;
    if has {
        return Ok(());
    }
    match c.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {ddl}"), []) {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("duplicate column name") => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Build a safe FTS5 MATCH expression: quoted tokens OR-ed together.
pub fn fts_query(q: &str) -> Option<String> {
    let toks: Vec<String> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .take(24)
        .map(|t| format!("\"{}\"", t.to_lowercase()))
        .collect();
    (!toks.is_empty()).then(|| toks.join(" OR "))
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let c = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        c.busy_timeout(std::time::Duration::from_secs(10))?;
        Self::init(c)
    }
    /// Open an existing library without creating or migrating it (`knowledge stats`).
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let c = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("open {} read-only", path.display()))?;
        c.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(Self {
            conn: Mutex::new(c),
        })
    }

    /// True when the database lacks tables or columns this build expects (needs a normal open
    /// to migrate).
    pub fn schema_behind(&self) -> bool {
        let c = self.c();
        let has = |t: &str, col: &str| {
            c.prepare(&format!(
                "SELECT 1 FROM pragma_table_info('{t}') WHERE name='{col}'"
            ))
            .and_then(|mut s| s.exists([]))
            .unwrap_or(false)
        };
        !(has("sources", "props")
            && has("items", "hash")
            && has("chunks", "x_pending")
            && has("embeddings", "sig"))
    }

    /// Totals plus per-source rows; every registered source is listed even at zero, and chunks
    /// owned by no source fall into an `id: None` bucket, so the rows sum to the totals.
    pub fn aggregate_stats(&self) -> Result<AggStats> {
        let c = self.c();
        let mut per: Vec<SourceCount> = vec![];
        {
            let mut st = c.prepare(
                "SELECT s.id, s.title,
                   (SELECT COUNT(DISTINCT i.hash) FROM items i WHERE i.source_id=s.id),
                   (SELECT COUNT(*) FROM chunks ch JOIN items i ON i.id=ch.item_id WHERE i.source_id=s.id)
                 FROM sources s ORDER BY s.id",
            )?;
            for r in st.query_map([], |r| {
                Ok(SourceCount {
                    id: Some(r.get(0)?),
                    name: r.get(1)?,
                    documents: r.get(2)?,
                    items: r.get(3)?,
                })
            })? {
                per.push(r?);
            }
        }
        let orphan_items: i64 = c.query_row(
            "SELECT COUNT(*) FROM chunks ch LEFT JOIN items i ON i.id=ch.item_id
             LEFT JOIN sources s ON s.id=i.source_id WHERE s.id IS NULL",
            [],
            |r| r.get(0),
        )?;
        if orphan_items > 0 {
            per.push(SourceCount {
                id: None,
                name: String::new(),
                documents: 0,
                items: orphan_items,
            });
        }
        Ok(AggStats {
            sources: c.query_row("SELECT COUNT(*) FROM sources", [], |r| r.get(0))?,
            documents: per.iter().map(|p| p.documents).sum(),
            items: per.iter().map(|p| p.items).sum(),
            per_source: per,
        })
    }

    pub fn open_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }
    fn init(c: Connection) -> Result<Self> {
        c.execute_batch(SCHEMA)?;
        // Additive migrations: per-source JSON properties; chunks stored with local-only
        // extraction that an LLM should redo.
        add_column(&c, "sources", "props", "TEXT")?;
        add_column(&c, "chunks", "x_pending", "INTEGER NOT NULL DEFAULT 0")?;
        Ok(Self {
            conn: Mutex::new(c),
        })
    }
    fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add_source(&self, kind: &str, uri: &str, title: &str) -> Result<i64> {
        let c = self.c();
        c.execute(
            "INSERT INTO sources(kind,uri,title,added_at) VALUES(?,?,?,?)
             ON CONFLICT(kind,uri) DO UPDATE SET title=excluded.title",
            params![kind, uri, title, now()],
        )?;
        Ok(c.query_row(
            "SELECT id FROM sources WHERE kind=? AND uri=?",
            params![kind, uri],
            |r| r.get(0),
        )?)
    }

    /// Per-source properties (ignore_patterns, include_extensions, namespace), `{}` when unset.
    pub fn source_props(&self, id: i64) -> Result<serde_json::Value> {
        let raw: Option<String> = self
            .c()
            .query_row("SELECT props FROM sources WHERE id=?", [id], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(raw
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::json!({})))
    }

    pub fn set_source_props(&self, id: i64, props: &serde_json::Value) -> Result<()> {
        self.c().execute(
            "UPDATE sources SET props=? WHERE id=?",
            params![props.to_string(), id],
        )?;
        Ok(())
    }

    /// Label of an item in ANOTHER source holding exactly this whole-text hash (duplicate gate).
    pub fn duplicate_elsewhere(&self, source_id: i64, hash: &str) -> Result<Option<(i64, String)>> {
        Ok(self
            .c()
            .query_row(
                "SELECT source_id, label FROM items WHERE hash=? AND source_id != ? ORDER BY id LIMIT 1",
                params![hash, source_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn file_state(&self, source_id: i64, rel: &str) -> Result<Option<FileState>> {
        Ok(self
            .c()
            .query_row(
                "SELECT mtime_ns,size,sha,status,error FROM folder_files WHERE source_id=? AND rel=?",
                params![source_id, rel],
                |r| {
                    Ok(FileState {
                        mtime_ns: r.get(0)?,
                        size: r.get(1)?,
                        sha: r.get(2)?,
                        status: r.get(3)?,
                        error: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn set_file_state(&self, source_id: i64, rel: &str, st: &FileState) -> Result<()> {
        self.c().execute(
            "INSERT INTO folder_files(source_id,rel,mtime_ns,size,sha,status,error,updated_at) VALUES(?,?,?,?,?,?,?,?)
             ON CONFLICT(source_id,rel) DO UPDATE SET mtime_ns=excluded.mtime_ns,size=excluded.size,
               sha=excluded.sha,status=excluded.status,error=excluded.error,updated_at=excluded.updated_at",
            params![source_id, rel, st.mtime_ns, st.size, st.sha, st.status, st.error, now()],
        )?;
        Ok(())
    }

    pub fn drop_file_state(&self, source_id: i64, rel: &str) -> Result<()> {
        self.c().execute(
            "DELETE FROM folder_files WHERE source_id=? AND rel=?",
            params![source_id, rel],
        )?;
        Ok(())
    }

    /// `(item_id, source_id, label, hash, full text)` of every item, for the dedup sweep.
    pub fn items_for_dedup(&self, limit: usize) -> Result<Vec<DedupRow>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT i.id, i.source_id, i.label, i.hash,
                    (SELECT group_concat(text, ' ') FROM (SELECT text FROM chunks WHERE item_id=i.id ORDER BY ord))
             FROM items i ORDER BY i.id LIMIT ?",
        )?;
        let v = st
            .query_map([limit as i64], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
    }

    /// Fold `drop` into `keep`: `drop`'s location becomes a location of `keep`, and the duplicate
    /// item (with its chunks) is deleted.
    pub fn merge_item(&self, keep: i64, drop: i64) -> Result<()> {
        let c = self.c();
        c.execute(
            "INSERT OR IGNORE INTO source_locations(item_id, source_id, label)
             SELECT ?1, source_id, label FROM items WHERE id=?2",
            params![keep, drop],
        )?;
        c.execute(
            "UPDATE OR IGNORE source_locations SET item_id=?1 WHERE item_id=?2",
            params![keep, drop],
        )?;
        c.execute("DELETE FROM items WHERE id=?", [drop])?;
        Self::gc_entities(&c)?;
        Ok(())
    }

    pub fn locations(&self, item_id: i64) -> Result<Vec<(i64, String)>> {
        let c = self.c();
        let mut st = c.prepare("SELECT source_id, label FROM source_locations WHERE item_id=? ORDER BY source_id,label")?;
        let v = st
            .query_map([item_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
    }

    pub fn item_id(&self, source_id: i64, label: &str) -> Result<Option<i64>> {
        Ok(self
            .c()
            .query_row(
                "SELECT id FROM items WHERE source_id=? AND label=?",
                params![source_id, label],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn file_state_rels(&self, source_id: i64) -> Result<Vec<String>> {
        let c = self.c();
        let mut st = c.prepare("SELECT rel FROM folder_files WHERE source_id=? ORDER BY rel")?;
        let v = st
            .query_map([source_id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
    }

    /// Count of tracked files per status for a source.
    pub fn file_status_counts(&self, source_id: i64) -> Result<BTreeMap<String, i64>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT status, COUNT(*) FROM folder_files WHERE source_id=? GROUP BY status",
        )?;
        let mut m = BTreeMap::new();
        for r in st.query_map([source_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (k, v) = r?;
            m.insert(k, v);
        }
        Ok(m)
    }

    pub fn source(&self, id: i64) -> Result<Option<SourceInfo>> {
        Ok(self.list_sources()?.into_iter().find(|s| s.id == id))
    }

    pub fn touch_synced(&self, id: i64) -> Result<()> {
        self.c().execute(
            "UPDATE sources SET synced_at=? WHERE id=?",
            params![now(), id],
        )?;
        Ok(())
    }

    pub fn list_sources(&self) -> Result<Vec<SourceInfo>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT s.id,s.kind,s.uri,s.title,s.added_at,s.synced_at,
                    (SELECT COUNT(*) FROM items i WHERE i.source_id=s.id),
                    (SELECT COUNT(*) FROM chunks ch JOIN items i ON ch.item_id=i.id WHERE i.source_id=s.id)
             FROM sources s ORDER BY s.id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(SourceInfo {
                id: r.get(0)?,
                kind: r.get(1)?,
                uri: r.get(2)?,
                title: r.get(3)?,
                added_at: r.get(4)?,
                synced_at: r.get(5)?,
                items: r.get(6)?,
                chunks: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Delete a source and everything derived from it. Returns (items, chunks) removed.
    pub fn remove_source(&self, id: i64) -> Result<Option<(i64, i64)>> {
        let Some(info) = self.source(id)? else {
            return Ok(None);
        };
        let c = self.c();
        // Locations inside the removed source are gone with it; items it owns that other sources
        // still reach are re-homed rather than deleted.
        c.execute("DELETE FROM source_locations WHERE source_id=?", [id])?;
        let labels: Vec<String> = {
            let mut st = c.prepare("SELECT label FROM items WHERE source_id=?")?;
            let v = st
                .query_map([id], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            v
        };
        for l in &labels {
            Self::detach_item(&c, id, l)?;
        }
        c.execute("DELETE FROM sources WHERE id=?", [id])?;
        Self::gc_entities(&c)?;
        Ok(Some((info.items, info.chunks)))
    }

    pub fn find_source(&self, kind: &str, uri: &str) -> Result<Option<i64>> {
        Ok(self
            .c()
            .query_row(
                "SELECT id FROM sources WHERE kind=? AND uri=?",
                params![kind, uri],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn item_hash(&self, source_id: i64, label: &str) -> Result<Option<String>> {
        Ok(self
            .c()
            .query_row(
                "SELECT hash FROM items WHERE source_id=? AND label=?",
                params![source_id, label],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn item_labels(&self, source_id: i64) -> Result<Vec<String>> {
        let c = self.c();
        let mut st = c.prepare("SELECT label FROM items WHERE source_id=? ORDER BY label")?;
        let v = st
            .query_map([source_id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
    }

    pub fn remove_item(&self, source_id: i64, label: &str) -> Result<bool> {
        let c = self.c();
        let existed = c
            .prepare("SELECT 1 FROM items WHERE source_id=? AND label=?")?
            .exists(params![source_id, label])?;
        Self::detach_item(&c, source_id, label)?;
        Self::gc_entities(&c)?;
        Ok(existed)
    }

    /// Take the item at (`source_id`, `label`) out of that slot. When other sources still reach
    /// its content through `source_locations` (a dedup merge folded their copy into it), the item
    /// is re-homed to the first such location instead of deleted, so that content is not lost.
    fn detach_item(c: &Connection, source_id: i64, label: &str) -> Result<()> {
        let Some(id) = c
            .query_row(
                "SELECT id FROM items WHERE source_id=? AND label=?",
                params![source_id, label],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok(());
        };
        let home: Option<(i64, String)> = c
            .query_row(
                "SELECT l.source_id, l.label FROM source_locations l
                 WHERE l.item_id=?1 AND l.source_id != ?2
                   AND EXISTS (SELECT 1 FROM sources s WHERE s.id=l.source_id)
                   AND NOT EXISTS (SELECT 1 FROM items i WHERE i.source_id=l.source_id AND i.label=l.label)
                 ORDER BY l.source_id, l.label LIMIT 1",
                params![id, source_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match home {
            Some((s, l)) => {
                c.execute(
                    "UPDATE items SET source_id=?, label=? WHERE id=?",
                    params![s, l, id],
                )?;
                c.execute(
                    "DELETE FROM source_locations WHERE item_id=? AND source_id=? AND label=?",
                    params![id, s, l],
                )?;
            }
            None => {
                c.execute("DELETE FROM items WHERE id=?", [id])?;
            }
        }
        Ok(())
    }

    fn gc_entities(c: &Connection) -> Result<()> {
        c.execute(
            "DELETE FROM entities WHERE id NOT IN (SELECT entity_id FROM mentions)",
            [],
        )?;
        Ok(())
    }

    /// Replace (or create) an item with freshly prepared chunks, in one transaction.
    pub fn replace_item(
        &self,
        source_id: i64,
        label: &str,
        title: &str,
        hash: &str,
        chunks: &[PreparedChunk],
    ) -> Result<i64> {
        let mut c = self.c();
        let tx = c.transaction()?;
        Self::detach_item(&tx, source_id, label)?;
        tx.execute(
            "INSERT INTO items(source_id,label,title,hash,indexed_at) VALUES(?,?,?,?,?)",
            params![source_id, label, title, hash, now()],
        )?;
        let item_id = tx.last_insert_rowid();
        for (ord, ch) in chunks.iter().enumerate() {
            tx.execute(
                "INSERT INTO chunks(item_id,ord,text,x_pending) VALUES(?,?,?,?)",
                params![item_id, ord as i64, ch.text, ch.pending_extraction as i64],
            )?;
            let cid = tx.last_insert_rowid();
            let mut ids: HashMap<&str, i64> = HashMap::new();
            for (norm, e) in &ch.extraction.entities {
                tx.execute(
                    "INSERT INTO entities(norm,name,kind) VALUES(?,?,?) ON CONFLICT(norm) DO NOTHING",
                    params![norm, e.name, e.kind],
                )?;
                let eid: i64 =
                    tx.query_row("SELECT id FROM entities WHERE norm=?", [norm], |r| r.get(0))?;
                tx.execute(
                    "INSERT OR IGNORE INTO mentions(entity_id,chunk_id) VALUES(?,?)",
                    params![eid, cid],
                )?;
                ids.insert(norm.as_str(), eid);
            }
            for r in &ch.extraction.relations {
                if let (Some(a), Some(b)) = (ids.get(r.src.as_str()), ids.get(r.dst.as_str())) {
                    tx.execute(
                        "INSERT INTO edges(src,dst,relation,chunk_id) VALUES(?,?,?,?)",
                        params![a, b, r.relation, cid],
                    )?;
                }
            }
            if let Some((sig, v)) = &ch.embedding {
                tx.execute(
                    "INSERT INTO embeddings(chunk_id,sig,dim,vec) VALUES(?,?,?,?)",
                    params![cid, sig, v.len() as i64, to_blob(v)],
                )?;
            }
        }
        Self::gc_entities(&tx)?;
        tx.commit()?;
        Ok(item_id)
    }

    /// Chunks awaiting LLM extraction (stored with fallback extraction), oldest first.
    pub fn chunks_pending_extraction(&self, limit: usize) -> Result<Vec<(i64, String)>> {
        let c = self.c();
        let mut st =
            c.prepare("SELECT id, text FROM chunks WHERE x_pending=1 ORDER BY id LIMIT ?")?;
        let v = st
            .query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
    }

    pub fn pending_extraction_count(&self) -> Result<i64> {
        Ok(self
            .c()
            .query_row("SELECT COUNT(*) FROM chunks WHERE x_pending=1", [], |r| {
                r.get(0)
            })?)
    }

    /// Replace one chunk's entities/mentions/edges with `ex` and clear its pending flag.
    pub fn set_chunk_extraction(&self, chunk_id: i64, ex: &Extraction) -> Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM mentions WHERE chunk_id=?", [chunk_id])?;
        tx.execute("DELETE FROM edges WHERE chunk_id=?", [chunk_id])?;
        let mut ids: HashMap<&str, i64> = HashMap::new();
        for (norm, e) in &ex.entities {
            tx.execute(
                "INSERT INTO entities(norm,name,kind) VALUES(?,?,?) ON CONFLICT(norm) DO NOTHING",
                params![norm, e.name, e.kind],
            )?;
            let eid: i64 =
                tx.query_row("SELECT id FROM entities WHERE norm=?", [norm], |r| r.get(0))?;
            tx.execute(
                "INSERT OR IGNORE INTO mentions(entity_id,chunk_id) VALUES(?,?)",
                params![eid, chunk_id],
            )?;
            ids.insert(norm.as_str(), eid);
        }
        for r in &ex.relations {
            if let (Some(a), Some(b)) = (ids.get(r.src.as_str()), ids.get(r.dst.as_str())) {
                tx.execute(
                    "INSERT INTO edges(src,dst,relation,chunk_id) VALUES(?,?,?,?)",
                    params![a, b, r.relation, chunk_id],
                )?;
            }
        }
        tx.execute("UPDATE chunks SET x_pending=0 WHERE id=?", [chunk_id])?;
        Self::gc_entities(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_embedding(&self, chunk_id: i64, sig: &str, v: &[f32]) -> Result<()> {
        self.c().execute(
            "INSERT INTO embeddings(chunk_id,sig,dim,vec) VALUES(?,?,?,?)
             ON CONFLICT(chunk_id) DO UPDATE SET sig=excluded.sig, dim=excluded.dim, vec=excluded.vec",
            params![chunk_id, sig, v.len() as i64, to_blob(v)],
        )?;
        Ok(())
    }

    /// Chunks lacking an embedding for `sig` (never embedded, or embedded in another space).
    pub fn chunks_needing_embedding(&self, sig: &str, limit: usize) -> Result<Vec<(i64, String)>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT ch.id, ch.text FROM chunks ch LEFT JOIN embeddings e ON e.chunk_id=ch.id
             WHERE e.chunk_id IS NULL OR e.sig != ? LIMIT ?",
        )?;
        let v = st
            .query_map(params![sig, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
    }

    pub fn stats(&self) -> Result<Stats> {
        let c = self.c();
        let n = |q: &str| -> Result<i64> { Ok(c.query_row(q, [], |r| r.get(0))?) };
        let mut s = Stats {
            sources: n("SELECT COUNT(*) FROM sources")?,
            items: n("SELECT COUNT(*) FROM items")?,
            chunks: n("SELECT COUNT(*) FROM chunks")?,
            entities: n("SELECT COUNT(*) FROM entities")?,
            edges: n("SELECT COUNT(*) FROM edges")?,
            embedded: n("SELECT COUNT(*) FROM embeddings")?,
            ..Default::default()
        };
        let mut st = c.prepare("SELECT sig, COUNT(*) FROM embeddings GROUP BY sig")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (k, v) = r?;
            s.embedding_sigs.insert(k, v);
        }
        Ok(s)
    }

    // ---- retrieval legs: each returns chunk ids best-first ----

    pub fn fts_leg(&self, q: &str, limit: usize) -> Result<Vec<i64>> {
        let Some(m) = fts_query(q) else {
            return Ok(vec![]);
        };
        let c = self.c();
        let mut st = c.prepare("SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH ? ORDER BY bm25(chunks_fts) LIMIT ?")?;
        let v = st
            .query_map(params![m, limit as i64], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
    }

    /// Chunks mentioning entities named by the query (weight 1) or linked to them by an edge
    /// (weight 0.5), best score first.
    pub fn graph_leg(&self, q: &str, limit: usize) -> Result<Vec<i64>> {
        let words: Vec<String> = q
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.to_lowercase())
            .collect();
        let mut keys = std::collections::BTreeSet::new();
        for n in 1..=3usize {
            for w in words.windows(n) {
                let k = super::graph::norm_key(&w.join(" "));
                if k.len() >= 2 {
                    keys.insert(k.replace(' ', ""));
                }
            }
        }
        if keys.is_empty() {
            return Ok(vec![]);
        }
        let c = self.c();
        let mut ents: Vec<i64> = Vec::new();
        {
            let mut st = c.prepare("SELECT id FROM entities WHERE replace(norm,' ','') = ?")?;
            for k in &keys {
                for r in st.query_map([k], |r| r.get::<_, i64>(0))? {
                    ents.push(r?);
                }
            }
        }
        if ents.is_empty() {
            return Ok(vec![]);
        }
        let mut score: HashMap<i64, f64> = HashMap::new();
        let mut direct = c.prepare("SELECT chunk_id FROM mentions WHERE entity_id=?")?;
        let mut nbrs = c.prepare(
            "SELECT m.chunk_id FROM edges e JOIN mentions m ON m.entity_id = CASE WHEN e.src=?1 THEN e.dst ELSE e.src END
             WHERE e.src=?1 OR e.dst=?1",
        )?;
        for e in &ents {
            for r in direct.query_map([e], |r| r.get::<_, i64>(0))? {
                *score.entry(r?).or_default() += 1.0;
            }
            for r in nbrs.query_map([e], |r| r.get::<_, i64>(0))? {
                *score.entry(r?).or_default() += 0.5;
            }
        }
        let mut v: Vec<(i64, f64)> = score.into_iter().collect();
        v.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        Ok(v.into_iter().take(limit).map(|x| x.0).collect())
    }

    pub fn vector_leg(
        &self,
        sig: &str,
        query: &[f32],
        limit: usize,
        min_sim: f32,
    ) -> Result<Vec<i64>> {
        let c = self.c();
        let mut st = c.prepare("SELECT chunk_id, vec FROM embeddings WHERE sig=?")?;
        let mut scored: Vec<(i64, f32)> = Vec::new();
        for r in st.query_map([sig], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })? {
            let (id, b) = r?;
            let s = super::embed::cosine(query, &from_blob(&b));
            if s >= min_sim {
                scored.push((id, s));
            }
        }
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        Ok(scored.into_iter().take(limit).map(|x| x.0).collect())
    }

    pub fn hydrate(&self, ids: &[i64]) -> Result<HashMap<i64, ChunkRow>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT ch.id, ch.text, i.label, i.title, s.kind, s.uri, s.id
             FROM chunks ch JOIN items i ON ch.item_id=i.id JOIN sources s ON i.source_id=s.id WHERE ch.id=?",
        )?;
        let mut out = HashMap::new();
        for id in ids {
            if let Some(r) = st
                .query_row([id], |r| {
                    Ok(ChunkRow {
                        id: r.get(0)?,
                        text: r.get(1)?,
                        item_label: r.get(2)?,
                        item_title: r.get(3)?,
                        source_kind: r.get(4)?,
                        source_uri: r.get(5)?,
                        source_id: r.get(6)?,
                    })
                })
                .optional()?
            {
                out.insert(*id, r);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(text: &str) -> PreparedChunk {
        PreparedChunk {
            pending_extraction: false,
            text: text.into(),
            extraction: Extraction::default(),
            embedding: None,
        }
    }

    /// Source 1 holds A; B (source 2) was folded into A by the dedup sweep.
    fn merged() -> (Store, i64, i64, i64) {
        let st = Store::open_memory().unwrap();
        let s1 = st.add_source("folder", "/one", "one").unwrap();
        let s2 = st.add_source("folder", "/two", "two").unwrap();
        let a = st
            .replace_item(s1, "a.md", "A", "h", &[chunk("shared body text")])
            .unwrap();
        let b = st
            .replace_item(s2, "b.md", "B", "h", &[chunk("shared body text")])
            .unwrap();
        st.merge_item(a, b).unwrap();
        (st, s1, s2, a)
    }

    #[test]
    fn replacing_a_merged_item_keeps_the_other_sources_content() {
        let (st, s1, s2, a) = merged();
        assert_eq!(st.locations(a).unwrap(), vec![(s2, "b.md".to_string())]);
        st.replace_item(s1, "a.md", "A", "h2", &[chunk("completely new text")])
            .unwrap();
        // B's file is still reachable: the old content now lives at (source 2, b.md).
        let id = st.item_id(s2, "b.md").unwrap().expect("b re-homed");
        assert_ne!(id, st.item_id(s1, "a.md").unwrap().unwrap());
        assert_eq!(st.item_hash(s2, "b.md").unwrap().as_deref(), Some("h"));
    }

    #[test]
    fn removing_a_merged_item_or_source_keeps_the_other_sources_content() {
        let (st, s1, s2, _) = merged();
        assert!(st.remove_item(s1, "a.md").unwrap());
        assert!(st.item_id(s2, "b.md").unwrap().is_some());
        let (st, s1, s2, _) = merged();
        st.remove_source(s1).unwrap();
        assert!(st.item_id(s2, "b.md").unwrap().is_some());
        assert_eq!(st.stats().unwrap().chunks, 1);
        let a = st.aggregate_stats().unwrap();
        assert_eq!(a.items, 1);
        assert_eq!(
            a.documents,
            a.per_source.iter().map(|p| p.documents).sum::<i64>()
        );
        assert_eq!(a.items, a.per_source.iter().map(|p| p.items).sum::<i64>());
    }

    #[test]
    fn add_column_tolerates_a_concurrent_migration() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE t(id INTEGER)").unwrap();
        add_column(&c, "t", "x", "TEXT").unwrap();
        // The loser of the race sees the column appear after its check: the raw ALTER fails.
        let e = c
            .execute("ALTER TABLE t ADD COLUMN x TEXT", [])
            .unwrap_err();
        assert!(e.to_string().contains("duplicate column name"));
        add_column(&c, "t", "x", "TEXT").unwrap();
        assert!(add_column(&c, "missing_table", "x", "TEXT").is_err());
    }
}
