//! The snapshot store: content-addressed directory nodes in SQLite.
//!
//! * `nodes` holds each distinct directory listing once, keyed by its hash,
//!   with a reference count: how many stored parents (and scans, for roots)
//!   point at it.
//! * `scans` holds one row per scan with its root hash and totals.
//!
//! Saving a scan inserts only nodes whose hash is not stored yet. Deleting a
//! scan releases its root; a node whose count drops to zero is deleted and
//! releases its children in turn, so the work is proportional to what that one
//! scan owned exclusively, never to the size of the tree.

use crate::node::{self, Hash, Node};
use crate::retention::{PruneOutcome, PrunePlan, RetentionPolicy, plan_prune};
use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SCHEMA_VERSION: i64 = 2;

#[derive(Clone, Debug, Default)]
pub struct ScanInfo {
    pub id: i64,
    /// Absolute path that was scanned.
    pub root: String,
    /// Unix seconds.
    pub started_at: i64,
    pub finished_at: i64,
    pub root_hash: Hash,
    pub size: u64,
    pub files: u64,
    pub dirs: u64,
    /// Capacity and free space of the volume holding `root`, at scan time.
    pub disk_total: u64,
    pub disk_free: u64,
    /// Directories that could not be read.
    pub unreadable: u64,
    /// Bytes this scan added to the store when it was saved.
    pub added_bytes: u64,
    /// Whether the scan ran with full disk access (macOS) / elevated (Windows).
    pub full_access: bool,
    /// A one-off scan, not part of any history; deleted on the next launch.
    pub temporary: bool,
    /// Protected from automatic retention pruning.
    pub pinned: bool,
    /// Created by the background scheduler rather than a manual click.
    pub scheduled: bool,
    pub note: String,
}

impl ScanInfo {
    pub fn disk_used(&self) -> u64 {
        self.disk_total.saturating_sub(self.disk_free)
    }
}

#[derive(Clone, Debug)]
pub struct LargeFile {
    /// Path relative to the scan root, `/`-separated. Don't join it onto a
    /// path directly (Windows would show `C:\Disk\Downloads/film.mp4`); use
    /// [`LargeFile::abs`].
    pub path: String,
    pub size: u64,
}

impl LargeFile {
    /// The absolute path under `root`, built part by part so it uses the
    /// platform's own separator.
    pub fn abs(&self, root: &Path) -> PathBuf {
        let mut p = root.to_owned();
        p.extend(self.path.split('/').filter(|s| !s.is_empty()));
        p
    }
}

#[derive(Clone, Debug, Default)]
pub struct StoreStats {
    pub file_bytes: u64,
    pub nodes: u64,
    pub node_bytes: u64,
    pub scans: u64,
}

pub struct Store {
    path: PathBuf,
    conn: Mutex<Connection>,
    cache: Mutex<NodeCache>,
}

impl Store {
    /// Opens the store as the app does: temporary scans left over from an
    /// earlier session are deleted, since they only live for one session.
    /// If another process (e.g. a background scheduled scan) currently holds
    /// the write lock, startup still succeeds and leaves cleanup for later.
    pub fn open(path: &Path) -> Result<Store> {
        let store = Store::open_shared(path)?;
        if let Ok(leftovers) = store.temporary_ids()
            && !leftovers.is_empty()
        {
            if let Err(e) = store.delete_scans(&leftovers) {
                eprintln!("diskdiff: deferred temporary scan cleanup: {e:#}");
            }
        }
        Ok(store)
    }

    /// Opens the store alongside another process that may already have it
    /// open (the app, while an agent's server reads it). Unlike [`Store::open`]
    /// this leaves temporary scans alone: one may be on screen in the app.
    pub fn open_shared(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = open_conn(path)?;
        migrate(&conn)?;
        Ok(Store { path: path.to_owned(), conn: Mutex::new(conn), cache: Mutex::new(NodeCache::new(4096)) })
    }

    pub fn temporary_ids(&self) -> Result<Vec<i64>> {
        let conn = self.conn.lock();
        let mut st = conn.prepare("SELECT id FROM scans WHERE temporary = 1")?;
        let ids = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
        Ok(ids)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A second connection for a scan's writer thread.
    pub(crate) fn writer(&self) -> Result<NodeWriter> {
        let conn = open_conn(&self.path)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(NodeWriter { conn, added: 0, inserted: 0, done: false })
    }

    pub fn scans(&self) -> Result<Vec<ScanInfo>> {
        Self::read_scans(&self.conn.lock())
    }

    fn read_scans(conn: &Connection) -> Result<Vec<ScanInfo>> {
        let mut st = conn.prepare(
            "SELECT id, root, started_at, finished_at, root_hash, size, files, dirs, disk_total, disk_free,
                    unreadable, added_bytes, full_access, temporary, pinned, scheduled, note
             FROM scans ORDER BY started_at, id",
        )?;
        let rows = st.query_map([], |r| {
            let h: Vec<u8> = r.get(4)?;
            Ok(ScanInfo {
                id: r.get(0)?,
                root: r.get(1)?,
                started_at: r.get(2)?,
                finished_at: r.get(3)?,
                root_hash: h.try_into().unwrap_or([0; 16]),
                size: r.get::<_, i64>(5)? as u64,
                files: r.get::<_, i64>(6)? as u64,
                dirs: r.get::<_, i64>(7)? as u64,
                disk_total: r.get::<_, i64>(8)? as u64,
                disk_free: r.get::<_, i64>(9)? as u64,
                unreadable: r.get::<_, i64>(10)? as u64,
                added_bytes: r.get::<_, i64>(11)? as u64,
                full_access: r.get(12)?,
                temporary: r.get(13)?,
                pinned: r.get(14)?,
                scheduled: r.get(15)?,
                note: r.get(16)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Cheap read-only fingerprint of the `scans` table so a running GUI can
    /// notice scans added or deleted by another process (CLI / scheduler).
    pub fn signature(&self) -> Result<(u64, i64, u64)> {
        let conn = self.conn.lock();
        let (count, max_id, pinned): (i64, i64, i64) = conn.query_row(
            "SELECT count(*), coalesce(max(id), 0), coalesce(sum(pinned), 0) FROM scans",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok((count as u64, max_id, pinned as u64))
    }

    pub fn set_pinned(&self, scan: i64, pinned: bool) -> Result<()> {
        self.conn.lock().execute("UPDATE scans SET pinned = ?2 WHERE id = ?1", params![scan, pinned])?;
        Ok(())
    }

    pub fn largest_files(&self, scan: i64) -> Result<Vec<LargeFile>> {
        let conn = self.conn.lock();
        let blob: Option<Vec<u8>> =
            conn.query_row("SELECT largest FROM scans WHERE id = ?1", [scan], |r| r.get(0)).optional()?;
        let Some(blob) = blob else { return Ok(Vec::new()) };
        let raw = node::decompress(&blob)?;
        Ok(decode_largest(&raw))
    }

    pub fn set_note(&self, scan: i64, note: &str) -> Result<()> {
        self.conn.lock().execute("UPDATE scans SET note = ?2 WHERE id = ?1", params![scan, note])?;
        Ok(())
    }

    /// Loads a node by hash, through a small LRU cache.
    pub fn node(&self, hash: &Hash) -> Result<Arc<Node>> {
        if let Some(n) = self.cache.lock().get(hash) {
            return Ok(n);
        }
        let raw = self.raw(hash)?;
        let n = match node::index_chunks(&raw)? {
            Some(chunks) => {
                let parts = chunks.iter().map(|c| Node::decode(&self.raw(c)?)).collect::<Result<Vec<_>>>()?;
                Arc::new(node::join(raw[0], parts))
            }
            None => Arc::new(Node::decode(&raw)?),
        };
        self.cache.lock().put(*hash, n.clone());
        Ok(n)
    }

    fn raw(&self, hash: &Hash) -> Result<Vec<u8>> {
        let blob: Vec<u8> = self
            .conn
            .lock()
            .query_row("SELECT data FROM nodes WHERE hash = ?1", [&hash[..]], |r| r.get(0))
            .optional()?
            .context("node missing from store")?;
        node::decompress(&blob)
    }

    /// Resolves a `/`-separated path relative to a root node. `""` is the root.
    /// Returns `None` when the path does not exist in that tree.
    pub fn resolve(&self, root: &Hash, rel: &str) -> Result<Option<(Hash, Arc<Node>)>> {
        let mut hash = *root;
        let mut n = self.node(&hash)?;
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            let Some(d) = n.dir(part) else { return Ok(None) };
            hash = d.hash;
            n = self.node(&hash)?;
        }
        Ok(Some((hash, n)))
    }

    /// Deletes scans and every node no remaining scan references.
    /// Returns the number of nodes freed.
    pub fn delete_scans(&self, ids: &[i64]) -> Result<u64> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let freed = Self::release_scans(&tx, ids)?;
        tx.commit()?;
        self.reclaim_scan_space(&conn);
        Ok(freed)
    }

    /// Runs automatic cleanup if it is still enabled when the database is ready to write.
    pub fn prune_automatically(&self, now: i64, read_policy: impl FnOnce() -> RetentionPolicy) -> Result<PruneOutcome> {
        self.apply_retention(
            now,
            || {
                let policy = read_policy();
                policy.enabled.then_some(policy)
            },
            None,
        )
    }

    /// Applies the policy only if the deletion plan still matches the user's preview.
    pub fn prune_confirmed(&self, policy: RetentionPolicy, now: i64, confirmed: &PrunePlan) -> Result<PruneOutcome> {
        self.apply_retention(now, || Some(policy), Some(confirmed))
    }

    fn apply_retention(
        &self,
        now: i64,
        read_policy: impl FnOnce() -> Option<RetentionPolicy>,
        confirmed: Option<&PrunePlan>,
    ) -> Result<PruneOutcome> {
        let mut conn = self.conn.lock();
        // Read pins, scan history, and the current automatic setting after taking
        // the write lock so they cannot go stale while cleanup waits to write.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(policy) = read_policy() else { return Ok(PruneOutcome::default()) };
        let plan = plan_prune(&Self::read_scans(&tx)?, &policy, now);
        if confirmed.is_some_and(|expected| expected != &plan) {
            bail!("Scan history changed. Review the updated cleanup preview and try again.");
        }
        if plan.delete.is_empty() {
            return Ok(PruneOutcome::default());
        }
        let freed_nodes = Self::release_scans(&tx, &plan.delete)?;
        tx.commit()?;
        self.reclaim_scan_space(&conn);
        Ok(PruneOutcome { deleted_scans: plan.delete.len(), freed_nodes })
    }

    fn release_scans(tx: &Transaction<'_>, ids: &[i64]) -> Result<u64> {
        let mut freed = 0u64;
        {
            let mut get_root = tx.prepare("SELECT root_hash FROM scans WHERE id = ?1")?;
            let mut del_scan = tx.prepare("DELETE FROM scans WHERE id = ?1")?;
            let mut dec = tx.prepare("UPDATE nodes SET refs = refs - 1 WHERE hash = ?1 RETURNING refs, data")?;
            let mut del_node = tx.prepare("DELETE FROM nodes WHERE hash = ?1")?;
            for &id in ids {
                let Some(root): Option<Vec<u8>> = get_root.query_row([id], |r| r.get(0)).optional()? else {
                    continue;
                };
                del_scan.execute([id])?;
                let mut stack: Vec<Hash> = vec![root.try_into().unwrap_or([0; 16])];
                while let Some(h) = stack.pop() {
                    let row: Option<(i64, Vec<u8>)> =
                        dec.query_row([&h[..]], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
                    let Some((refs, data)) = row else { continue };
                    if refs <= 0 {
                        stack.extend(Node::child_hashes(&node::decompress(&data)?)?);
                        del_node.execute([&h[..]])?;
                        freed += 1;
                    }
                }
            }
        }
        Ok(freed)
    }

    fn reclaim_scan_space(&self, conn: &Connection) {
        self.cache.lock().clear();
        // Hand the freed pages back to the file system a slice at a time; the
        // rest is reused by later scans either way.
        let _ = conn.execute_batch("PRAGMA incremental_vacuum(20000)");
    }

    /// Bytes deleting this scan would free: the nodes reachable only through it.
    pub fn exclusive_bytes(&self, scan: i64) -> Result<u64> {
        let conn = self.conn.lock();
        let root: Vec<u8> = conn.query_row("SELECT root_hash FROM scans WHERE id = ?1", [scan], |r| r.get(0))?;
        let mut st = conn.prepare_cached("SELECT refs, length(data), data FROM nodes WHERE hash = ?1")?;
        // Simulate the release in memory.
        let mut pending: HashMap<Hash, i64> = HashMap::new();
        let mut stack: Vec<Hash> = vec![root.try_into().unwrap_or([0; 16])];
        let mut bytes = 0u64;
        while let Some(h) = stack.pop() {
            let row: Option<(i64, i64, Vec<u8>)> =
                st.query_row([&h[..]], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            let Some((refs, len, data)) = row else { continue };
            let left = pending.entry(h).or_insert(refs);
            *left -= 1;
            if *left == 0 {
                bytes += len as u64 + 40;
                stack.extend(Node::child_hashes(&node::decompress(&data)?)?);
            }
        }
        Ok(bytes)
    }

    pub fn stats(&self) -> Result<StoreStats> {
        let conn = self.conn.lock();
        let (nodes, node_bytes): (i64, i64) =
            conn.query_row("SELECT count(*), coalesce(sum(length(data)), 0) FROM nodes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let scans: i64 = conn.query_row("SELECT count(*) FROM scans", [], |r| r.get(0))?;
        let mut file_bytes = 0;
        for suffix in ["", "-wal"] {
            let mut p = self.path.clone().into_os_string();
            p.push(suffix);
            file_bytes += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        }
        Ok(StoreStats { file_bytes, nodes: nodes as u64, node_bytes: node_bytes as u64, scans: scans as u64 })
    }

    /// Rewrites the file to its minimum size. Slow on big stores; only on request.
    pub fn compact(&self) -> Result<()> {
        self.conn.lock().execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
        Ok(())
    }
}

fn open_conn(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    // auto_vacuum only takes effect before the first table is created.
    conn.execute_batch(
        "PRAGMA auto_vacuum = INCREMENTAL;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA cache_size = -32000;
         PRAGMA busy_timeout = 10000;",
    )?;
    Ok(conn)
}

fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS nodes (
             id INTEGER PRIMARY KEY,
             hash BLOB NOT NULL UNIQUE,
             refs INTEGER NOT NULL,
             data BLOB NOT NULL
         );
         CREATE TABLE IF NOT EXISTS scans (
             id INTEGER PRIMARY KEY,
             root TEXT NOT NULL,
             started_at INTEGER NOT NULL,
             finished_at INTEGER NOT NULL,
             root_hash BLOB NOT NULL,
             size INTEGER NOT NULL,
             files INTEGER NOT NULL,
             dirs INTEGER NOT NULL,
             disk_total INTEGER NOT NULL,
             disk_free INTEGER NOT NULL,
             unreadable INTEGER NOT NULL DEFAULT 0,
             added_bytes INTEGER NOT NULL DEFAULT 0,
             full_access INTEGER NOT NULL DEFAULT 1,
             temporary INTEGER NOT NULL DEFAULT 0,
             pinned INTEGER NOT NULL DEFAULT 0,
             scheduled INTEGER NOT NULL DEFAULT 0,
             note TEXT NOT NULL DEFAULT '',
             largest BLOB
         );",
    )?;
    // Only an upgrade takes the write lock: a running scan holds it, and that
    // mustn't keep others from opening the store.
    if schema_version(conn)? == Some(SCHEMA_VERSION) {
        return Ok(());
    }
    // One transaction, so an interrupted upgrade leaves the old schema intact.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // Read again: another process may have upgraded it while we waited.
    match schema_version(&tx)? {
        None => {
            tx.execute("INSERT INTO meta (key, value) VALUES ('schema', ?1)", [SCHEMA_VERSION.to_string()])?;
        }
        Some(1) => {
            tx.execute_batch(
                "ALTER TABLE scans ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE scans ADD COLUMN scheduled INTEGER NOT NULL DEFAULT 0;
                 UPDATE meta SET value = '2' WHERE key = 'schema';",
            )?;
        }
        Some(SCHEMA_VERSION) => {}
        Some(other) => bail!("snapshot store has schema {other}, this build understands {SCHEMA_VERSION}"),
    }
    tx.commit()?;
    Ok(())
}

fn schema_version(conn: &Connection) -> Result<Option<i64>> {
    let v: Option<String> =
        conn.query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| r.get(0)).optional()?;
    Ok(v.map(|s| s.parse().unwrap_or(0)))
}

/// Writes one scan's nodes inside a single transaction, so a cancelled or
/// failed scan leaves nothing behind.
pub(crate) struct NodeWriter {
    conn: Connection,
    pub added: u64,
    pub inserted: u64,
    done: bool,
}

pub(crate) struct NewScan {
    pub root: String,
    pub started_at: i64,
    pub finished_at: i64,
    pub summary: node::Summary,
    pub disk_total: u64,
    pub disk_free: u64,
    pub unreadable: u64,
    pub full_access: bool,
    pub temporary: bool,
    pub scheduled: bool,
    pub largest: Vec<LargeFile>,
}

impl NodeWriter {
    /// Stores a node unless an identical one exists. Children must be written
    /// before their parent.
    pub fn put(&mut self, hash: &Hash, raw: &[u8]) -> Result<()> {
        let exists = self
            .conn
            .prepare_cached("SELECT 1 FROM nodes WHERE hash = ?1")?
            .exists([&hash[..]])?;
        if exists {
            return Ok(());
        }
        let stored = node::compress(raw);
        self.conn
            .prepare_cached("INSERT INTO nodes (hash, refs, data) VALUES (?1, 0, ?2)")?
            .execute(params![&hash[..], stored])?;
        self.added += stored.len() as u64 + 40;
        self.inserted += 1;
        let mut inc = self.conn.prepare_cached("UPDATE nodes SET refs = refs + 1 WHERE hash = ?1")?;
        for child in Node::child_hashes(raw)? {
            inc.execute([&child[..]])?;
        }
        Ok(())
    }

    pub fn finish(mut self, scan: NewScan) -> Result<i64> {
        let s = &scan.summary;
        self.conn.execute("UPDATE nodes SET refs = refs + 1 WHERE hash = ?1", [&s.hash[..]])?;
        let largest = node::compress(&encode_largest(&scan.largest));
        self.conn.execute(
            "INSERT INTO scans (root, started_at, finished_at, root_hash, size, files, dirs, disk_total,
                                disk_free, unreadable, added_bytes, full_access, largest, temporary, scheduled)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                scan.root,
                scan.started_at,
                scan.finished_at,
                &s.hash[..],
                s.size as i64,
                s.files as i64,
                s.dirs as i64,
                scan.disk_total as i64,
                scan.disk_free as i64,
                scan.unreadable as i64,
                self.added as i64,
                scan.full_access,
                largest,
                scan.temporary,
                scan.scheduled,
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.conn.execute_batch("COMMIT")?;
        self.done = true;
        Ok(id)
    }
}

impl Drop for NodeWriter {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

fn encode_largest(files: &[LargeFile]) -> Vec<u8> {
    let mut out = Vec::new();
    for f in files {
        out.extend_from_slice(&f.size.to_le_bytes());
        out.extend_from_slice(&(f.path.len() as u32).to_le_bytes());
        out.extend_from_slice(f.path.as_bytes());
    }
    out
}

fn decode_largest(mut b: &[u8]) -> Vec<LargeFile> {
    let mut out = Vec::new();
    while b.len() >= 12 {
        let size = u64::from_le_bytes(b[..8].try_into().unwrap());
        let n = u32::from_le_bytes(b[8..12].try_into().unwrap()) as usize;
        let Some(p) = b.get(12..12 + n) else { break };
        out.push(LargeFile { path: String::from_utf8_lossy(p).into_owned(), size });
        b = &b[12 + n..];
    }
    out
}

/// A tiny LRU for decoded nodes; browsing re-reads the same few constantly.
struct NodeCache {
    cap: usize,
    tick: u64,
    map: HashMap<Hash, (u64, Arc<Node>)>,
}

impl NodeCache {
    fn new(cap: usize) -> Self {
        NodeCache { cap, tick: 0, map: HashMap::new() }
    }
    fn get(&mut self, h: &Hash) -> Option<Arc<Node>> {
        self.tick += 1;
        let t = self.tick;
        self.map.get_mut(h).map(|e| {
            e.0 = t;
            e.1.clone()
        })
    }
    fn put(&mut self, h: Hash, n: Arc<Node>) {
        if self.map.len() >= self.cap {
            // Evict the older half in one pass instead of tracking order.
            let mut ticks: Vec<u64> = self.map.values().map(|e| e.0).collect();
            ticks.sort_unstable();
            let cut = ticks[ticks.len() / 2];
            self.map.retain(|_, e| e.0 > cut);
        }
        self.tick += 1;
        self.map.insert(h, (self.tick, n));
    }
    fn clear(&mut self) {
        self.map.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{LargeFile, RetentionPolicy, Store, plan_prune};
    use std::path::Path;

    #[test]
    fn large_file_paths_use_the_platform_separator() {
        let f = LargeFile { path: "Downloads/media/film.mp4".into(), size: 1 };
        let abs = f.abs(Path::new("base"));
        assert_eq!(abs, Path::new("base").join("Downloads").join("media").join("film.mp4"));
        // The text form matters too: it's shown, written to JSON and compared.
        let other = if cfg!(windows) { '/' } else { '\\' };
        assert!(!abs.to_string_lossy().contains(other), "{}", abs.display());
    }

    #[test]
    fn cleanup_respects_opt_in_and_rejects_a_changed_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Project");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("notes.txt");
        std::fs::write(&file, "Notes").unwrap();
        let store = Store::open(&tmp.path().join("scans.db")).unwrap();
        let now = 1_800_000_000i64;
        let [old, other_old, newest] = [500, 499, 1].map(|age| {
            let id = crate::scan::scan(&store, &root, false, &crate::Progress::default()).unwrap().scan_id;
            let at = now - age * 86_400;
            store.conn.lock()
                .execute(
                    "UPDATE scans SET started_at = ?2, finished_at = ?2 WHERE id = ?1",
                    rusqlite::params![id, at],
                )
                .unwrap();
            id
        });

        let root = std::path::PathBuf::from(&store.scans().unwrap()[0].root);
        let policy = RetentionPolicy { locations: vec![(root, crate::KeepLimits::default())], ..Default::default() };
        let plan = plan_prune(&store.scans().unwrap(), &policy, now);
        assert_eq!(plan.delete, [old, other_old]);
        assert_eq!(store.prune_automatically(now, || policy.clone()).unwrap().deleted_scans, 0);

        store.set_pinned(old, true).unwrap();
        assert!(store.prune_confirmed(policy.clone(), now, &plan).is_err());
        assert_eq!(store.scans().unwrap().len(), 3);

        let updated_plan = plan_prune(&store.scans().unwrap(), &policy, now);
        assert_eq!(updated_plan.delete, [other_old]);
        assert_eq!(store.prune_confirmed(policy.clone(), now, &updated_plan).unwrap().deleted_scans, 1);
        assert_eq!(store.scans().unwrap().len(), 2);
        store.set_pinned(old, false).unwrap();
        let enabled = RetentionPolicy { enabled: true, ..policy };
        assert_eq!(store.prune_automatically(now, || enabled).unwrap().deleted_scans, 1);
        let remaining = store.scans().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, newest);
        assert_eq!(std::fs::read_to_string(file).unwrap(), "Notes");
    }

    /// Builds a v1 store by hand, without `pinned` or `scheduled`.
    fn v1_store(db: &Path) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta (key, value) VALUES ('schema', '1');
                 CREATE TABLE nodes (id INTEGER PRIMARY KEY, hash BLOB NOT NULL UNIQUE, refs INTEGER NOT NULL, data BLOB NOT NULL);
                 CREATE TABLE scans (
                     id INTEGER PRIMARY KEY, root TEXT NOT NULL, started_at INTEGER NOT NULL, finished_at INTEGER NOT NULL,
                     root_hash BLOB NOT NULL, size INTEGER NOT NULL, files INTEGER NOT NULL, dirs INTEGER NOT NULL,
                     disk_total INTEGER NOT NULL, disk_free INTEGER NOT NULL, unreadable INTEGER NOT NULL DEFAULT 0,
                     added_bytes INTEGER NOT NULL DEFAULT 0, full_access INTEGER NOT NULL DEFAULT 1,
                     temporary INTEGER NOT NULL DEFAULT 0, note TEXT NOT NULL DEFAULT '', largest BLOB
                 );
                 INSERT INTO scans (root, started_at, finished_at, root_hash, size, files, dirs, disk_total, disk_free)
                 VALUES ('/Project', 100, 105, X'00000000000000000000000000000000', 42, 1, 0, 1000, 500);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn interrupted_upgrade_leaves_the_old_schema_and_can_be_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("v1.db");
        let conn = v1_store(&db);
        // Makes the upgrade fail halfway, after `pinned` was added.
        conn.execute_batch("ALTER TABLE scans ADD COLUMN scheduled INTEGER NOT NULL DEFAULT 0").unwrap();
        assert!(Store::open(&db).is_err());
        assert!(conn.prepare("SELECT pinned FROM scans").is_err(), "the half-done upgrade was kept");

        conn.execute_batch("ALTER TABLE scans DROP COLUMN scheduled").unwrap();
        assert_eq!(Store::open(&db).unwrap().scans().unwrap().len(), 1);
    }

    #[test]
    fn several_processes_can_upgrade_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        for round in 0..10 {
            let db = tmp.path().join(format!("v1-{round}.db"));
            drop(v1_store(&db));
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| {
                        start.wait();
                        assert_eq!(Store::open_shared(&db).unwrap().scans().unwrap().len(), 1);
                    });
                }
            });
        }
    }

    #[test]
    fn migrates_v1_schema_and_tracks_pinned_and_signature() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("v1.db");
        drop(v1_store(&db));
        let store = super::Store::open(&db).unwrap();
        let scans = store.scans().unwrap();
        assert_eq!(scans.len(), 1);
        assert!(!scans[0].pinned);
        assert!(!scans[0].scheduled);
        let sig1 = store.signature().unwrap();
        assert_eq!(sig1, (1, scans[0].id, 0));

        store.set_pinned(scans[0].id, true).unwrap();
        let scans = store.scans().unwrap();
        assert!(scans[0].pinned);
        assert_eq!(store.signature().unwrap(), (1, scans[0].id, 1));
    }
}
