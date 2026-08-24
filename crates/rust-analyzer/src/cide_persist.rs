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

        let db_bytes = std::fs::read(self.dir.join(DB_FILE))
            .map_err(|e| format!("reading {DB_FILE}: {e}"))?;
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
            vfs: vfs
                .iter_all()
                .map(|(_, path, exists)| (path.clone(), exists))
                .collect(),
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

struct RedbMemoStore {
    db: redb::Database,
}

const MEMO_TABLE: redb::TableDefinition<'static, (u32, u64), &[u8]> =
    redb::TableDefinition::new("memos");

impl salsa::MemoStore for RedbMemoStore {
    fn get(&self, ingredient: u32, key: u64) -> Option<Vec<u8>> {
        let txn = self.db.begin_read().ok()?;
        let table = txn.open_table(MEMO_TABLE).ok()?;
        table.get((ingredient, key)).ok()?.map(|guard| guard.value().to_vec())
    }

    fn put(&self, ingredient: u32, key: u64, bytes: &[u8]) {
        let Ok(mut txn) = self.db.begin_write() else { return };
        // A cache, not a database: losing entries on a crash costs a recompute, while an
        // fsync per evicted memo would make every LRU sweep a disk-bound stall.
        txn.set_durability(redb::Durability::None);
        {
            let Ok(mut table) = txn.open_table(MEMO_TABLE) else { return };
            let _ = table.insert((ingredient, key), bytes);
        }
        let _ = txn.commit();
    }
}

impl DiskIndex {
    /// Open the memo store, valid only against a restored (or brand-new) snapshot — see the
    /// stamp constant above. Failures are logged and mean "no disk tier", never a broken
    /// server; a mismatched or unopenable store is deleted and recreated fresh.
    pub(crate) fn install_memo_store(&self, restored: bool) {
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
                if salsa::set_global_memo_store(std::sync::Arc::new(RedbMemoStore { db }))
                    .is_err()
                {
                    tracing::warn!("memo store already installed; keeping the existing one");
                } else {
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
