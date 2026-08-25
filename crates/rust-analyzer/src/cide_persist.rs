//! cide: the disk index's LSP lifecycle — snapshot layout, validity key, save, restore.
//!
//! Two files under the directory cide names in `initializationOptions`
//! (`cide.diskIndex.dir`, read into [`crate::config::Config::cide_disk_index_dir`]):
//!
//! * `snapshot.meta.json` — the validity key and the VFS id→path table, small.
//! * `snapshot.db`       — the salsa database, `RootDatabase::serialize_to_vec`'s output
//!   (named MessagePack since format 3; the `.json` name died with the JSON).
//!
//! Split so validity is decided by reading kilobytes, not 200 MB. Both are written
//! temp-and-rename, and any failure anywhere on the restore path — mismatched key,
//! unparsable JSON, a panic inside salsa's deserializer — converges on the same answer: the
//! snapshot files are deleted and the server starts cold. **A broken cache must never be
//! worse than no cache.**
//!
//! # Why the VFS table is part of the snapshot
//!
//! `FileId` is nothing but VFS interner insertion order, and every persisted salsa value
//! that mentions a file holds one. A fresh process's disk scan would number files in its own
//! order, so the restore replays the saved paths into the fresh `Vfs` first — existing files
//! seeded with the restored `FileText` contents, dead slots interned bare to keep the
//! numbering — and the ids line up by construction. The scan that follows then hash-compares
//! disk bytes against the seeded contents and records changes only for files that really
//! moved while the server was down; `GlobalState::handle_vfs_msg` carries the matching
//! restore-window relaxation, and the `Finished` hook turns paths the scan never mentioned
//! into deletions.
//!
//! One known coarseness: `FileText` holds line-ending-*normalized* text, the VFS hashes raw
//! disk bytes, so a CRLF file always reads as changed on restore and recomputes. Linux —
//! cide's platform — makes that a rounding error; fixing it means carrying the raw bytes or
//! the per-file line-ending table in the meta file.

use std::time::{Duration, Instant};

use ide::{AnalysisHost, RootDatabase};
use ide_db::base_db::SourceDatabase as _;
use ide_db::base_db::salsa;
use paths::AbsPathBuf;
use rustc_hash::FxHashSet;
use vfs::{Vfs, VfsPath};

use crate::config::Config;

/// Bump on ANY change to what the snapshot contains — a new `persist` attribute anywhere in
/// the workspace shifts salsa's positional ingredient indices, and a stale file then maps
/// data onto the wrong ingredient with no error anywhere. The build stamp below catches
/// rebuilds; this constant is for the human moving the schema deliberately.
///
/// 2: Phase 3 — `block_item_tree_query` joined the persist set (it had been left behind by
///    an edit that missed its `pub(crate)`), and the four heavy queries gained `lru` caps.
/// 3: the snapshot body and the memo store's values moved from JSON to named MessagePack
///    (`serialize_to_vec` and salsa's store codec moved together — they must agree), and
///    the body file dropped its `.json` name.
const FORMAT_VERSION: u32 = 3;

const META_FILE: &str = "snapshot.meta.json";
const DB_FILE: &str = "snapshot.db";
/// Format 2's body file, deleted alongside the current names so a format bump does not
/// strand a 400 MB orphan in the cache directory for ever.
const OLD_DB_FILE: &str = "snapshot.db.json";

/// Idle saves at most this often. A save blocks the main loop for seconds (salsa's
/// serializer needs exclusivity — a background clone is unsound, see `serialize_to_vec`'s
/// doc), so it runs on the quiescent tick like GC does, and rarely.
const SAVE_EVERY: Duration = Duration::from_secs(300);

#[derive(serde_derive::Serialize, serde_derive::Deserialize)]
struct Meta {
    format_version: u32,
    /// The building binary's identity. Positional ingredient indices make a snapshot
    /// binary-specific; see [`FORMAT_VERSION`]. For a dev build `RA_COMMIT_HASH` is the
    /// checkout's HEAD and does not move with uncommitted edits — a dev build that changes
    /// salsa structs without committing must bump [`FORMAT_VERSION`] or delete the dir.
    build: String,
    /// What workspace this snapshot describes — the linked-projects set, fingerprinted. A
    /// different project layout under the same directory is a different database.
    workspace_key: String,
    /// The VFS table, in id order: `(path, existed)`.
    vfs: Vec<(VfsPath, bool)>,
}

/// The lifecycle state `GlobalState` carries when the disk index is on.
pub(crate) struct DiskIndex {
    dir: AbsPathBuf,
    /// `Some` from a successful restore until the first full scan finishes; see
    /// [`RestoreInFlight`].
    pub(crate) restore: Option<RestoreInFlight>,
    pub(crate) last_save_revision: salsa::Revision,
    last_save_at: Instant,
    /// The disk tier, when `install_memo_store` opened one — the same `Arc` that sits in
    /// salsa's global slot, held here so the save can run the sweep.
    store: Option<std::sync::Arc<RedbMemoStore>>,
}

/// The window between "database restored, VFS pre-seeded" and "the disk scan confirmed it".
///
/// While this exists, `handle_vfs_msg` lets the initial `Loaded` batches through to
/// `set_file_contents` even for files the VFS already knows (the hash compare makes that
/// cheap and records only real changes), and every path a batch covers lands in `seen`.
/// When the scan finishes, `seeded - seen` is the set of files that existed at save time
/// and exist nowhere the loader looked now — deletions the watcher never got to report.
pub(crate) struct RestoreInFlight {
    /// The paths seeded as *existing*. Bare-interned dead slots are not here: a slot that
    /// was already dead needs no deletion event.
    pub(crate) seeded: FxHashSet<VfsPath>,
    pub(crate) seen: FxHashSet<VfsPath>,
}

impl DiskIndex {
    /// Restore from `dir`, or explain in the log and start cold.
    ///
    /// Returns the host and the pre-seeded VFS to build `GlobalState` from. On any failure
    /// the snapshot files are deleted — see the module docs — and the returned pieces are a
    /// plain cold start.
    pub(crate) fn start(config: &Config) -> (Option<DiskIndex>, AnalysisHost, Vfs) {
        let Some(dir) = config.cide_disk_index_dir() else {
            return (None, AnalysisHost::new(config.lru_parse_query_capacity()), Vfs::default());
        };
        let mut index = DiskIndex {
            dir: dir.clone(),
            restore: None,
            // `max()` because `Revision::start()` is crate-private and this only needs to be
            // *unequal* to any real revision until the first save records one — which also
            // makes the very first idle tick save-eligible, the right first move for a
            // database that has no snapshot yet.
            last_save_revision: salsa::Revision::max(),
            last_save_at: Instant::now(),
            store: None,
        };
        match index.try_restore(config) {
            Ok(Some((host, vfs, in_flight))) => {
                index.restore = Some(in_flight);
                index.last_save_revision = host.raw_database().nonce_and_revision().1;
                index.install_memo_store(true);
                (Some(index), host, vfs)
            }
            Ok(None) => {
                // No snapshot yet — the ordinary first run. The store starts fresh with it:
                // its entries would carry revisions from an epoch this database never lived.
                index.install_memo_store(false);
                (Some(index), AnalysisHost::new(config.lru_parse_query_capacity()), Vfs::default())
            }
            Err(reason) => {
                tracing::warn!(%reason, dir = %index.dir, "disk index unusable; starting cold");
                index.discard();
                index.install_memo_store(false);
                (Some(index), AnalysisHost::new(config.lru_parse_query_capacity()), Vfs::default())
            }
        }
    }

    fn try_restore(
        &self,
        config: &Config,
    ) -> Result<Option<(AnalysisHost, Vfs, RestoreInFlight)>, String> {
        let meta_path = self.dir.join(META_FILE);
        let meta_bytes = match std::fs::read(&meta_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("reading {meta_path}: {error}")),
        };
        let meta: Meta =
            serde_json::from_slice(&meta_bytes).map_err(|e| format!("parsing meta: {e}"))?;
        if meta.format_version != FORMAT_VERSION {
            return Err(format!(
                "snapshot format {} != this build's {FORMAT_VERSION}",
                meta.format_version
            ));
        }
        if meta.build != build_stamp() {
            return Err(format!(
                "snapshot from build `{}`, this is `{}` — ingredient indices are positional, \
                 so a snapshot never crosses builds",
                meta.build,
                build_stamp()
            ));
        }
        if meta.workspace_key != workspace_key(config) {
            return Err("the workspace's linked projects changed".to_owned());
        }

        let db_bytes =
            std::fs::read(self.dir.join(DB_FILE)).map_err(|e| format!("reading {DB_FILE}: {e}"))?;
        // Salsa's deserializer asserts on malformed id sequences rather than erroring, and a
        // corrupt snapshot must start us cold, not abort the server. The half-restored
        // database inside is dropped whole, so no torn state survives the unwind.
        let lru = config.lru_parse_query_capacity();
        let restored = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            RootDatabase::from_persisted(&db_bytes, lru)
        }))
        .map_err(|_| "salsa panicked deserializing the snapshot".to_owned())?
        .map_err(|e| format!("deserializing the snapshot: {e}"))?;

        // Replay the id→path table into a fresh VFS, in saved order — ids are interner
        // insertion order, so this is what makes every FileId in the restored database mean
        // the same file. Existing slots get the restored text (the scan's hash compare then
        // flags only real changes); dead slots are interned bare to keep the numbering.
        let texts: rustc_hash::FxHashMap<vfs::FileId, triomphe::Arc<str>> =
            restored.restored_file_texts().into_iter().collect();
        let mut vfs = Vfs::default();
        let mut seeded = FxHashSet::default();
        for (index, (path, existed)) in meta.vfs.iter().enumerate() {
            let expected = vfs::FileId::from_raw(index as u32);
            let contents = existed
                .then(|| texts.get(&expected).map(|text| text.as_bytes().to_vec()))
                .flatten();
            if contents.is_some() {
                seeded.insert(path.clone());
            }
            vfs.set_file_contents(path.clone(), contents);
            // The one invariant everything above rests on. A duplicate path in a corrupt
            // meta file would silently shift every later id; better to notice here.
            let (allocated, _) = vfs
                .file_id(path)
                .map(|(id, excluded)| (id, excluded))
                .unwrap_or((expected, vfs::FileExcluded::No));
            if allocated != expected {
                return Err(format!(
                    "meta file replays `{path}` to id {allocated:?}, expected {expected:?}"
                ));
            }
        }
        // Drain the replay's change log: these "changes" are the snapshot itself, and
        // letting them reach `process_changes` would re-set every file text under a new
        // revision — precisely the invalidation the restore exists to avoid.
        let _ = vfs.take_changes();

        let host = AnalysisHost::with_database(restored);
        let in_flight = RestoreInFlight { seeded, seen: FxHashSet::default() };
        tracing::info!(files = meta.vfs.len(), "disk index restored");
        Ok(Some((host, vfs, in_flight)))
    }

    /// Serialize everything to disk. Blocks — callers are the shutdown handler and the
    /// quiescent tick, both of which have already decided blocking is acceptable.
    pub(crate) fn save(&mut self, host: &mut AnalysisHost, vfs: &Vfs, config: &Config) {
        let started = Instant::now();
        let db = match host.raw_database_mut().serialize_to_vec() {
            Ok(db) => db,
            Err(error) => {
                tracing::warn!(%error, "disk index: serialize failed; keeping the old snapshot");
                return;
            }
        };
        let meta = Meta {
            format_version: FORMAT_VERSION,
            build: build_stamp(),
            workspace_key: workspace_key(config),
            vfs: vfs.iter_all().map(|(_, path, exists)| (path.clone(), exists)).collect(),
        };
        let meta = match serde_json::to_vec(&meta) {
            Ok(meta) => meta,
            Err(error) => {
                tracing::warn!(%error, "disk index: meta serialize failed");
                return;
            }
        };
        if let Err(error) = self.write_both(&meta, &db) {
            tracing::warn!(%error, dir = %self.dir, "disk index: write failed");
            return;
        }
        self.last_save_revision = host.raw_database().nonce_and_revision().1;
        self.last_save_at = Instant::now();
        tracing::info!(
            bytes = db.len(),
            elapsed = ?started.elapsed(),
            "disk index saved",
        );
        // The store's housekeeping rides the save: same quiescence (no query thread can be
        // inside a `get`), same blocking-is-accepted moment, and one epoch per snapshot
        // generation is exactly the clock the expiry rule wants.
        if let Some(store) = &self.store {
            store.sweep(&self.dir.join(STORE_FILE), KEEP_EPOCHS, COMPACT_MIN_BYTES);
        }
    }

    /// Is an idle save due? The revision guard is the same shape as the GC block's; the
    /// interval is what keeps a multi-second save from riding every pause in typing.
    pub(crate) fn idle_save_due(&self, current_revision: salsa::Revision) -> bool {
        self.restore.is_none()
            && current_revision != self.last_save_revision
            && self.last_save_at.elapsed() >= SAVE_EVERY
    }

    fn write_both(&self, meta: &[u8], db: &[u8]) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        // The db lands before the meta, and both via temp-and-rename: the meta file is the
        // thing that says "a snapshot exists", so it must never point at bytes that are not
        // all there.
        for (name, bytes) in [(DB_FILE, db), (META_FILE, meta)] {
            let path = self.dir.join(name);
            let tmp = self.dir.join(format!("{name}.tmp"));
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, &path)?;
        }
        Ok(())
    }

    fn discard(&self) {
        for name in [META_FILE, DB_FILE, OLD_DB_FILE] {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
    }
}

fn build_stamp() -> String {
    crate::version().to_string()
}

/// The linked-projects set, fingerprinted through its `Debug` form — deterministic, and it
/// carries every manifest path, which is the identity that matters. Cargo config that
/// reshapes the crate graph (cfg overrides, `set_test`) changes analysis without changing
/// this key; the cost of missing it is stale-looking memos recomputing after the graph is
/// rebuilt, not wrong answers, because `set_in_db` re-states every crate input on load.
fn workspace_key(config: &Config) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = rustc_hash::FxHasher::default();
    format!("{:?}", config.linked_or_discovered_projects()).hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

// --- the disk tier (phase 3) ---------------------------------------------------------------

/// The memo store's sidecar stamp. The store's keys are positional ingredient indices, and
/// its values carry revisions that only mean anything against the snapshot's restored
/// revision counters — so the store is valid under exactly two conditions: same build, and
/// the snapshot it grew up with actually restored. `install_memo_store` enforces both.
const STORE_FILE: &str = "memos.redb";
const STORE_STAMP_FILE: &str = "memos.stamp";

/// How many save generations an entry survives untouched before the sweep drops it. Saves
/// are at least [`SAVE_EVERY`] apart (plus one per shutdown), so with the 300 s cadence this
/// is roughly an hour of active use in which nobody asked for the memo — and dropping it is
/// always sound, the store being a cache: the cost of sweeping a memo somebody wanted is
/// one recompute, the cost of never sweeping was the 2.1 GB store that motivated this.
const KEEP_EPOCHS: u64 = 12;

/// Below this the file is not worth rewriting: `Database::compact` copies every live page,
/// and reclaiming a few MB is not worth blocking the idle save for.
const COMPACT_MIN_BYTES: u64 = 64 * 1024 * 1024;

/// Buffered writes flush to redb once this many bytes accumulate. Eviction happens at
/// revision boundaries **on the write path** — the main loop's own thread, mid-keystroke —
/// and the first sweep after a warm start evicts everything the caps cannot hold at once,
/// thousands of memos. A redb write transaction per memo there (even at
/// `Durability::None`) is what made the server stop answering while the status bar showed
/// a progress token frozen mid-word; one transaction per this many bytes is not.
const FLUSH_BYTES: usize = 32 * 1024 * 1024;

struct RedbMemoStore {
    /// `RwLock` for one reason: `Database::compact` is `&mut self`. Reads and writes both
    /// go through redb's own `&self` transactions under the read half (redb serialises its
    /// single writer internally); only the sweep's compaction takes the write half, which
    /// also guarantees the no-open-transactions state compaction needs.
    db: std::sync::RwLock<redb::Database>,
    /// The current save generation, monotonic per store file, persisted in [`META_TABLE`].
    epoch: std::sync::atomic::AtomicU64,
    /// Keys served from the store since the last sweep. `get` must not pay a write
    /// transaction per hit (hits burst in the tens of thousands on a warm start, and redb's
    /// writer is single), so touches are recorded here and flushed to [`TOUCH_TABLE`]
    /// during the sweep, which is already in a write transaction.
    touched: std::sync::Mutex<FxHashSet<(u32, u64)>>,
    /// Writes waiting for a flush — the same single-writer argument as `touched`, but for
    /// `put`: eviction calls it from the main loop's write path, so it must cost a map
    /// insert, not a transaction. Flushed in one transaction when [`FLUSH_BYTES`] accumulate
    /// and at every sweep; `get` consults this map before the file, so a memo evicted and
    /// re-fetched between flushes is a hit, not a recompute. Lost on a crash — a cache, and
    /// losing a flush's worth costs recomputes, not correctness.
    pending: std::sync::Mutex<PendingWrites>,
}

#[derive(Default)]
struct PendingWrites {
    map: rustc_hash::FxHashMap<(u32, u64), Vec<u8>>,
    bytes: usize,
}

const MEMO_TABLE: redb::TableDefinition<'static, (u32, u64), &[u8]> =
    redb::TableDefinition::new("memos");
/// (ingredient, key) → the epoch it was last written or served. Written at `put` (same
/// transaction as the value) and at sweep time (the drained `touched` set).
const TOUCH_TABLE: redb::TableDefinition<'static, (u32, u64), u64> =
    redb::TableDefinition::new("touch");
/// Store-wide counters; today only `"epoch"`.
const STORE_META_TABLE: redb::TableDefinition<'static, &str, u64> =
    redb::TableDefinition::new("meta");

/// Is an entry stale at sweep time? Saturating, because a `touch` written by a *later* life
/// of the same store than the epoch counter remembers (a crash between the value commit and
/// the epoch commit) must read as fresh, not as underflow-ancient.
fn stale(current_epoch: u64, last_touch: u64, keep: u64) -> bool {
    current_epoch.saturating_sub(last_touch) > keep
}

/// Rewrite the file only when the sweep actually freed pages and the file is big enough
/// for the blocking rewrite to buy anything.
fn worth_compacting(file_len: u64, deleted: usize, min_bytes: u64) -> bool {
    deleted > 0 && file_len >= min_bytes
}

impl salsa::MemoStore for RedbMemoStore {
    fn get(&self, ingredient: u32, key: u64) -> Option<Vec<u8>> {
        if let Ok(pending) = self.pending.lock()
            && let Some(bytes) = pending.map.get(&(ingredient, key))
        {
            return Some(bytes.clone());
        }
        let db = self.db.read().ok()?;
        let txn = db.begin_read().ok()?;
        let table = txn.open_table(MEMO_TABLE).ok()?;
        let hit = table.get((ingredient, key)).ok()?.map(|guard| guard.value().to_vec());
        if hit.is_some()
            && let Ok(mut touched) = self.touched.lock()
        {
            touched.insert((ingredient, key));
        }
        hit
    }

    fn put(&self, ingredient: u32, key: u64, bytes: &[u8]) {
        let flush_due = {
            let Ok(mut pending) = self.pending.lock() else { return };
            if let Some(old) = pending.map.insert((ingredient, key), bytes.to_vec()) {
                pending.bytes -= old.len();
            }
            pending.bytes += bytes.len();
            pending.bytes >= FLUSH_BYTES
        };
        if flush_due {
            self.flush_pending();
        }
    }
}

impl RedbMemoStore {
    /// Drain the pending buffer into the file, one transaction for all of it. The buffer is
    /// taken quickly and the lock released before redb is touched — a `put` racing this
    /// lands in the next flush, and `get` keeps its buffer-then-file order either way.
    fn flush_pending(&self) {
        let drained = match self.pending.lock() {
            Ok(mut pending) => std::mem::take(&mut *pending),
            Err(_) => return,
        };
        if drained.map.is_empty() {
            return;
        }
        let Ok(db) = self.db.read() else { return };
        let Ok(mut txn) = db.begin_write() else { return };
        // A cache, not a database: losing entries on a crash costs a recompute, while an
        // fsync per flush would make eviction disk-bound again.
        txn.set_durability(redb::Durability::None);
        {
            let Ok(mut table) = txn.open_table(MEMO_TABLE) else { return };
            let Ok(mut touch) = txn.open_table(TOUCH_TABLE) else { return };
            let epoch = self.epoch.load(std::sync::atomic::Ordering::Relaxed);
            for ((ingredient, key), bytes) in &drained.map {
                let _ = table.insert((*ingredient, *key), bytes.as_slice());
                let _ = touch.insert((*ingredient, *key), epoch);
            }
        }
        let _ = txn.commit();
    }

    fn open(db: redb::Database) -> Self {
        let epoch = (|| {
            let txn = db.begin_read().ok()?;
            let table = txn.open_table(STORE_META_TABLE).ok()?;
            Some(table.get("epoch").ok()??.value())
        })()
        .unwrap_or(0);
        RedbMemoStore {
            db: std::sync::RwLock::new(db),
            epoch: std::sync::atomic::AtomicU64::new(epoch),
            touched: std::sync::Mutex::new(FxHashSet::default()),
            pending: std::sync::Mutex::new(PendingWrites::default()),
        }
    }

    /// One save generation's worth of housekeeping, called from [`DiskIndex::save`] after
    /// the snapshot lands (the same quiescence that makes the serializer's exclusivity real
    /// means no query thread is inside `get` here): advance the epoch, flush the touches,
    /// drop entries nothing has asked for in [`KEEP_EPOCHS`] generations, and rewrite the
    /// file when that freed enough to matter. `keep_epochs`/`compact_min` are parameters so
    /// the tests can drive the mechanics with real files; production passes the constants.
    fn sweep(&self, store_path: &AbsPathBuf, keep_epochs: u64, compact_min: u64) -> SweepStats {
        use redb::{ReadableTable as _, ReadableTableMetadata as _};
        use std::sync::atomic::Ordering;
        let mut stats = SweepStats::default();
        // Land the buffer first: the sweep reasons over the file, and an entry still in
        // memory would otherwise be invisible to it (and lost to the reopen path, which
        // reads only the file).
        self.flush_pending();
        let epoch = self.epoch.load(Ordering::Relaxed) + 1;
        self.epoch.store(epoch, Ordering::Relaxed);
        let touched = match self.touched.lock() {
            Ok(mut touched) => std::mem::take(&mut *touched),
            Err(_) => FxHashSet::default(),
        };

        let mut deleted = 0usize;
        let mut kept = 0usize;
        {
            let Ok(db) = self.db.read() else { return stats };
            let Ok(txn) = db.begin_write() else { return stats };
            // Durable, unlike the puts: redb pins every `Durability::None` commit as a live
            // transaction until a durable one lands, and a pinned transaction makes
            // `compact` below refuse with `TransactionInProgress`. One fsync per save is
            // nothing next to the snapshot write that just happened.
            let ok = (|| -> Result<(), redb::Error> {
                let mut memos = txn.open_table(MEMO_TABLE)?;
                let mut touch = txn.open_table(TOUCH_TABLE)?;
                let mut meta = txn.open_table(STORE_META_TABLE)?;
                meta.insert("epoch", epoch)?;
                for key in touched {
                    touch.insert(key, epoch)?;
                }
                // An entry with no touch row predates the touch table (or lost a race to a
                // crash); epoch 0 means it ages out rather than living for ever.
                let doomed: Vec<(u32, u64)> = memos
                    .iter()?
                    .filter_map(|entry| entry.ok())
                    .map(|(key, _)| key.value())
                    .filter(|key| {
                        let last = touch.get(key).ok().flatten().map_or(0, |guard| guard.value());
                        stale(epoch, last, keep_epochs)
                    })
                    .collect();
                for key in &doomed {
                    memos.remove(key)?;
                    touch.remove(key)?;
                    deleted += 1;
                }
                kept = memos.len()? as usize;
                Ok(())
            })();
            if ok.is_err() {
                return stats;
            }
            if txn.commit().is_err() {
                return stats;
            }
        }
        stats.deleted = deleted;
        stats.kept = kept;

        let file_len = std::fs::metadata(store_path.as_path()).map_or(0, |m| m.len());
        if worth_compacting(file_len, deleted, compact_min) {
            // The write half excludes new `get`/`put` transactions, which is exactly the
            // exclusive access `compact` needs; a failure (e.g. a transaction we somehow
            // raced) is logged and costs nothing — the free pages stay reusable in place.
            if let Ok(mut db) = self.db.write() {
                match db.compact() {
                    Ok(did) => {
                        let after = std::fs::metadata(store_path.as_path()).map_or(0, |m| m.len());
                        stats.compacted = Some(Ok(did));
                        tracing::info!(before = file_len, after, "memo store compacted");
                    }
                    Err(error) => {
                        stats.compacted = Some(Err(error.to_string()));
                        tracing::warn!(%error, "memo store compaction failed");
                    }
                }
            }
        }
        if deleted > 0 {
            tracing::info!(epoch, deleted, kept, "memo store swept");
        }
        stats
    }
}

/// What a sweep did — read by the tests, ignored by the idle save (the log lines carry the
/// same facts for a human).
#[derive(Default)]
struct SweepStats {
    deleted: usize,
    kept: usize,
    /// `None`: compaction not attempted. `Some(Ok(did))`: redb ran, `did` says whether any
    /// page moved. `Some(Err)`: redb refused (e.g. a live transaction).
    compacted: Option<Result<bool, String>>,
}

impl DiskIndex {
    /// Open the memo store, valid only against a restored (or brand-new) snapshot — see the
    /// stamp constant above. Failures are logged and mean "no disk tier", never a broken
    /// server; a mismatched or unopenable store is deleted and recreated fresh.
    pub(crate) fn install_memo_store(&mut self, restored: bool) {
        let store_path = self.dir.join(STORE_FILE);
        let stamp_path = self.dir.join(STORE_STAMP_FILE);
        let stamp = format!("{FORMAT_VERSION}|{}", build_stamp());
        let coherent = restored
            && std::fs::read_to_string(&stamp_path).is_ok_and(|existing| existing == stamp);
        if !coherent {
            // Without its snapshot (or from another build) the store's revisions are from an
            // epoch this process cannot verify against — worse than empty.
            let _ = std::fs::remove_file(&store_path);
        }
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        match redb::Database::create(&store_path) {
            Ok(db) => {
                if std::fs::write(&stamp_path, &stamp).is_err() {
                    return;
                }
                let store = std::sync::Arc::new(RedbMemoStore::open(db));
                if salsa::set_global_memo_store(store.clone()).is_err() {
                    tracing::warn!("memo store already installed; keeping the existing one");
                } else {
                    // The same `Arc` twice on purpose: salsa's global is how eviction and
                    // fetch reach the store, this field is how `save` reaches the sweep.
                    self.store = Some(store);
                    tracing::info!(path = %store_path, coherent, "disk tier open");
                }
            }
            Err(error) => {
                tracing::warn!(%error, path = %store_path, "disk tier unavailable");
                let _ = std::fs::remove_file(&store_path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ide_db::base_db::salsa::MemoStore as _;

    #[test]
    fn staleness_is_a_strict_window_and_never_underflows() {
        // Fresh at the boundary, stale one past it.
        assert!(!stale(12, 0, 12));
        assert!(stale(13, 0, 12));
        assert!(!stale(5, 5, 0));
        assert!(stale(6, 5, 0));
        // A touch from ahead of the epoch counter (crash between the value commit and the
        // epoch commit) reads as fresh, not as u64::MAX generations old.
        assert!(!stale(3, 7, 2));
    }

    #[test]
    fn compaction_needs_both_a_deletion_and_a_file_worth_rewriting() {
        assert!(!worth_compacting(1 << 30, 0, 64));
        assert!(!worth_compacting(63, 10, 64));
        assert!(worth_compacting(64, 1, 64));
    }

    /// The sweep against a real file: untouched entries age out after `keep` generations, a
    /// served entry is re-stamped and survives, the epoch survives reopening, and the
    /// compaction actually shrinks the file.
    #[test]
    fn a_swept_store_forgets_the_untouched_and_shrinks() {
        let dir = std::env::temp_dir().join(format!("cide-store-gc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store_path = AbsPathBuf::assert_utf8(dir.join(STORE_FILE));

        let store = RedbMemoStore::open(redb::Database::create(store_path.as_path()).unwrap());
        // Bulky values so the file has real pages to give back.
        let bytes = vec![0xABu8; 64 * 1024];
        for key in 0..64u64 {
            store.put(7, key, &bytes);
        }
        // 4 MiB of puts is under FLUSH_BYTES, so nothing has reached the file yet — and a
        // memo evicted and re-fetched before any flush must still be a hit, out of the
        // buffer. Key 0, deliberately: it is the one the loop below keeps warm anyway, so
        // this get does not disturb the staleness arithmetic the sweep assertions pin.
        assert!(store.get(7, 0).is_some(), "a buffered write must be readable before any flush");
        store.flush_pending();
        let before = std::fs::metadata(store_path.as_path()).unwrap().len();

        // Keep key 0 warm through every generation; never ask for the rest.
        let mut last = SweepStats::default();
        for _ in 0..3 {
            assert!(store.get(7, 0).is_some());
            last = store.sweep(&store_path, 2, 1);
        }
        assert_eq!(last.deleted, 63, "the third sweep is the one that finds them stale");
        assert_eq!(last.kept, 1);
        match &last.compacted {
            Some(Ok(true)) => {}
            other => panic!("compaction should have run and moved pages: {other:?}"),
        }
        assert!(store.get(7, 0).is_some(), "the touched entry must survive the sweeps");
        assert!(store.get(7, 1).is_none(), "an untouched entry must age out");
        let after = std::fs::metadata(store_path.as_path()).unwrap().len();
        assert!(
            after < before / 2,
            "compaction should give most of the file back: {before} -> {after}"
        );

        // The epoch is the store's clock; reopening must not rewind it, or everything
        // written before a restart would instantly look `KEEP_EPOCHS` old — or ever-fresh.
        drop(store);
        let reopened = RedbMemoStore::open(redb::Database::create(store_path.as_path()).unwrap());
        assert_eq!(reopened.epoch.load(std::sync::atomic::Ordering::Relaxed), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Hand freed pages back to the kernel, after the sweeps that free them.
///
/// glibc's allocator almost never returns memory to the OS on its own: after a GC tick or
/// the post-priming sweep frees hundreds of megabytes of memos, RSS stays at the peak and
/// every process monitor reports the *high-water mark* as if it were the working set — the
/// exact number the LRU caps exist to shrink. `malloc_trim(0)` walks the arenas and
/// releases what is actually free; it costs milliseconds next to the GC it follows, and it
/// runs only where the sweeps run, never on a hot path. Linux-only by construction —
/// other platforms' allocators behave differently and cide only ships this fork on Linux.
pub(crate) fn return_freed_pages() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0);
    }
}
