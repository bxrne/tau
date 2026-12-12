use crate::model::{Layer, LayerId, Timestamp};
use crate::services::store::{Store, Wal, WalEntry, wal::Codec, wal::WalRefresh};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Number of in-memory compactions to absorb between checkpoints.
///
/// Compaction collapses a lens's layers down to one, so for a steady stream
/// of appends it fires roughly every `compact_threshold` appends - far more
/// often than the WAL actually needs rotating. Checkpointing on every
/// compaction means `Store::checkpoint_flush` (flushing the memtable to a new
/// run for `Sstable`) runs at that same high frequency, which dominates write
/// cost for the disk backend. Only checkpointing every
/// `CHECKPOINT_COMPACTION_INTERVAL`th compaction amortises that cost while
/// still bounding WAL growth.
const CHECKPOINT_COMPACTION_INTERVAL: usize = 8;

/// Registry + orchestration layer.
///
/// `Database` owns a pluggable `Store` behind an `Arc<RwLock<…>>` so it is
/// cheap to clone and safe to share across threads.  All public API lives here;
/// `model` and `storage` are internal implementation details.
///
/// An optional WAL provides durability: every `append` is written to disk
/// before the in-memory store is updated.  Use `Database::with_wal` to enable
/// it, or `Database::open` to replay an existing log on startup.
pub struct Database<V>
where
    V: Clone + Send + Sync + 'static,
{
    store: Arc<RwLock<Box<dyn Store<V>>>>,
    wal: Option<Arc<Mutex<Wal>>>,
    /// Serializes `append`, `append_schema`, and `checkpoint` against each
    /// other. Without this, a `checkpoint` can snapshot the store *before* a
    /// concurrent `append`'s store-write lands, then rotate the WAL to a file
    /// that omits that append's WAL entry — the layer ends up in the
    /// in-memory store and reported as durably written, but is unrecoverable
    /// after a crash. Holding this mutex for each operation's full duration
    /// makes "WAL write + store write" and "snapshot store + rotate WAL"
    /// mutually exclusive. Query paths (`at_name`, range/reduce reads) do not
    /// take this lock and remain fully concurrent.
    write_lock: Arc<Mutex<()>>,
    /// Compactions since the last checkpoint. Reset to 0 whenever a
    /// checkpoint runs; once it reaches [`CHECKPOINT_COMPACTION_INTERVAL`]
    /// a compaction-triggered checkpoint fires.
    compactions_since_checkpoint: AtomicUsize,
    /// Schema op texts tailed from the WAL by append or checkpoint paths.
    /// Drained by `refresh_external`. The schema maps live in `DbState`.
    pending_schemas: Arc<std::sync::Mutex<Vec<String>>>,
}

fn max_layer_id_of<V>(store: &dyn Store<V>) -> LayerId
where
    V: Clone + Send + Sync + 'static,
{
    store
        .lens_names()
        .iter()
        .filter_map(|name| store.layers(name))
        .filter_map(|layers| layers.iter().map(|l| l.id).max())
        .max()
        .unwrap_or(0)
}

impl<V> Clone for Database<V>
where
    V: Clone + Send + Sync + 'static,
{
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            wal: self.wal.clone(),
            write_lock: self.write_lock.clone(),
            compactions_since_checkpoint: AtomicUsize::new(
                self.compactions_since_checkpoint.load(Ordering::Relaxed),
            ),
            pending_schemas: self.pending_schemas.clone(),
        }
    }
}

impl<V> Database<V>
where
    V: Clone + Send + Sync + 'static,
{
    /// Create an in-memory-only database (no durability).
    pub fn new(store: impl Store<V> + 'static) -> Self {
        Self {
            store: Arc::new(RwLock::new(Box::new(store))),
            wal: None,
            write_lock: Arc::new(Mutex::new(())),
            compactions_since_checkpoint: AtomicUsize::new(0),
            pending_schemas: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Attach a WAL for durability.  Every subsequent `append` is written to
    /// the log before the store is updated.
    pub fn with_wal(store: impl Store<V> + 'static, wal: Wal) -> Self {
        Self {
            store: Arc::new(RwLock::new(Box::new(store))),
            wal: Some(Arc::new(Mutex::new(wal))),
            write_lock: Arc::new(Mutex::new(())),
            compactions_since_checkpoint: AtomicUsize::new(0),
            pending_schemas: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Control per-record `flush + sync_data` on the WAL.  When `false` the
    /// WAL buffers writes for throughput; call `Wal::flush` explicitly for
    /// periodic group-commit durability.  No-op when no WAL is configured.
    pub fn set_wal_fsync_each(&self, on: bool) {
        if let Some(wal) = &self.wal {
            wal.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_fsync_each(on);
        }
    }

    /// Set a soft WAL file-size cap.  Once the WAL reaches `bytes` on disk,
    /// `append` will trigger a checkpoint (rewrite) to compact it, even when
    /// no compaction fired.  No-op when no WAL is configured.
    pub fn set_wal_max_bytes(&self, bytes: u64) {
        if let Some(wal) = &self.wal {
            wal.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_max_bytes(bytes);
        }
    }

    /// Attach an engine-owned fault injector to this database's WAL (no-op
    /// without a WAL).  Injected write failures then surface as clean
    /// `io::Error`s from `append`/`append_schema`.
    pub fn set_wal_fault_injector(&self, injector: Arc<crate::services::store::FaultInjector>) {
        if let Some(wal) = &self.wal {
            wal.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_fault_injector(injector);
        }
    }

    /// Flush and fsync the WAL explicitly.  Used for group-commit: after
    /// `set_wal_fsync_each(false)`, call this periodically to enforce a
    /// durability boundary without syncing on every record.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the flush or the sync.
    pub fn wal_flush(&self) -> io::Result<()> {
        if let Some(wal) = &self.wal {
            wal.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sync()?;
        }
        Ok(())
    }

    /// Open an existing WAL, replay it into `store`, then return a live
    /// `Database` with durability enabled.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of opening or replaying the WAL.
    pub fn open(mut store: impl Store<V> + 'static, path: impl AsRef<Path>) -> io::Result<Self>
    where
        V: Codec,
    {
        let mut wal = Wal::open(path)?;
        {
            let _guard = wal.lock_exclusive()?;
            let (offset, _, state) = wal.replay_range_stateful(&mut store, 0)?;
            wal.adopt_replay_state(state);
            wal.set_accounted(offset)?;
        }
        Ok(Self::with_wal(store, wal))
    }

    /// Open a signed WAL for writing. Replay verifies every signature and
    /// the hash chain before the database serves reads.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of opening or replaying the WAL, or an
    /// invalid-data error on verification failure or key mismatch.
    #[cfg(feature = "signing")]
    pub fn open_signed(
        mut store: impl Store<V> + 'static,
        path: impl AsRef<Path>,
        key: crate::signing::HybridSigningKey,
    ) -> io::Result<Self>
    where
        V: Codec,
    {
        let mut wal = Wal::open_signed(path, key)?;
        {
            let _guard = wal.lock_exclusive()?;
            let (offset, _, state) = wal.replay_range_stateful(&mut store, 0)?;
            wal.adopt_replay_state(state);
            wal.set_accounted(offset)?;
        }
        Ok(Self::with_wal(store, wal))
    }

    /// Open a signed WAL read-only. Verification uses the genesis key
    /// embedded in the file.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of opening or replaying the WAL, or an
    /// invalid-data error on verification failure.
    #[cfg(feature = "signing")]
    pub fn open_verifying(
        mut store: impl Store<V> + 'static,
        path: impl AsRef<Path>,
    ) -> io::Result<Self>
    where
        V: Codec,
    {
        let mut wal = Wal::open_verifying(path)?;
        {
            let _guard = wal.lock_exclusive()?;
            let (offset, _, state) = wal.replay_range_stateful(&mut store, 0)?;
            wal.adopt_replay_state(state);
            wal.set_accounted(offset)?;
        }
        Ok(Self::with_wal(store, wal))
    }

    /// Signing key of the attached WAL, if it is a signed writer WAL.
    #[cfg(feature = "signing")]
    #[must_use]
    pub fn wal_signer_key(&self) -> Option<Arc<crate::signing::HybridSigningKey>> {
        self.wal.as_ref().and_then(|wal| {
            wal.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .signer_key()
        })
    }

    /// Cheap fingerprint check. True when the WAL may have changed on disk.
    pub(crate) fn wal_changed(&self) -> bool {
        self.wal.as_ref().is_some_and(|wal| {
            let guard = wal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.changed()
        })
    }

    pub(crate) fn has_pending_schemas(&self) -> bool {
        !self
            .pending_schemas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Refresh the store from the WAL file. Caller holds `write_lock`, the
    /// WAL mutex, the flock and a store write guard via the parameters.
    /// Schema texts found are parked in `pending_schemas` for `DbState`.
    fn refresh_store_locked(
        &self,
        wal: &mut Wal,
        store: &mut dyn Store<V>,
    ) -> io::Result<WalRefresh>
    where
        V: Codec,
    {
        let outcome = wal.refresh_store(store)?;
        let mut pending = self
            .pending_schemas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match outcome {
            WalRefresh::Unchanged => {
                if pending.is_empty() {
                    Ok(WalRefresh::Unchanged)
                } else {
                    Ok(WalRefresh::Appended(std::mem::take(&mut *pending)))
                }
            }
            WalRefresh::Appended(schemas) => {
                pending.extend(schemas);
                Ok(WalRefresh::Appended(std::mem::take(&mut *pending)))
            }
            WalRefresh::Rebuilt(schemas) => {
                // A rebuilt file carries the full schema history. Older
                // parked texts are superseded by it.
                *pending = schemas;
                Ok(WalRefresh::Rebuilt(std::mem::take(&mut *pending)))
            }
        }
    }

    /// Replay any WAL tail written by another engine sharing this file.
    /// Append-only growth replays the tail. Rotation rebuilds the store.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading or applying the WAL tail, and a
    /// poisoned lock error.
    pub(crate) fn refresh_external(&self) -> io::Result<WalRefresh>
    where
        V: Codec,
    {
        let Some(wal) = &self.wal else {
            return Ok(WalRefresh::Unchanged);
        };
        let _write_guard = self
            .write_lock
            .lock()
            .map_err(|_| io::Error::other("write lock poisoned"))?;
        let mut wal_guard = wal
            .lock()
            .map_err(|_| io::Error::other("WAL mutex poisoned"))?;
        let _flock = wal_guard.lock_exclusive()?;
        let mut store = self
            .store
            .write()
            .map_err(|_| io::Error::other("store lock poisoned"))?;
        self.refresh_store_locked(&mut wal_guard, &mut **store)
    }

    /// Append a `Layer` to a named base lens.
    ///
    /// Write-ahead semantics: the entry is fsynced to the WAL (if enabled)
    /// before the in-memory store is updated. Returns an error if the WAL
    /// write fails; the in-memory store is **not** updated in that case.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the WAL write or the store write, and a
    /// poisoned lock error.
    pub fn append(&self, name: &str, mut layer: Layer<V>) -> io::Result<()>
    where
        V: Codec,
    {
        let _write_guard = self
            .write_lock
            .lock()
            .map_err(|_| io::Error::other("write lock poisoned"))?;

        // WAL first - do not update in-memory state if this fails.
        // Refresh under the flock first. Another engine may have appended
        // since our last operation. Remap the layer id past any external
        // layers so ids stay unique in the shared file.
        let wal_needs_rotation = if let Some(wal) = &self.wal {
            let mut guard = wal
                .lock()
                .map_err(|_| io::Error::other("WAL mutex poisoned"))?;
            let _flock = guard.lock_exclusive()?;
            {
                let mut store = self
                    .store
                    .write()
                    .map_err(|_| io::Error::other("store lock poisoned"))?;
                self.refresh_store_locked(&mut guard, &mut **store)?;
                let max_id = max_layer_id_of(&**store);
                if layer.id <= max_id {
                    layer.id = max_id.saturating_add(1);
                }
            }
            guard.append_layer_unlocked(name, &layer)?;
            guard.needs_rotation()
        } else {
            false
        };

        // Then store - append returns whether compaction fired.
        let did_compact = {
            let mut store = self
                .store
                .write()
                .map_err(|_| io::Error::other("store lock poisoned"))?;
            store.append(name, layer)?
        };

        let mut checkpoint_due = wal_needs_rotation;
        if did_compact {
            let prev = self
                .compactions_since_checkpoint
                .fetch_add(1, Ordering::Relaxed);
            if prev.saturating_add(1) >= CHECKPOINT_COMPACTION_INTERVAL {
                checkpoint_due = true;
            }
        }
        if checkpoint_due {
            self.checkpoint_locked()?;
        }

        Ok(())
    }

    /// Remove all stored layers for `lens`.
    ///
    /// Called by the executor when `DROP LENS` is processed so that a
    /// subsequent `CREATE LENS` with the same name starts from a clean state.
    ///
    /// Takes `write_lock` for the whole operation, matching the
    /// lock order of `append`/`append_schema`/`checkpoint_locked`
    /// (write lock, then the store lock). Without it, a concurrent
    /// checkpoint could rotate the WAL to a file that keeps the stale
    /// `CREATE` schema line while the store has already dropped the lens
    /// data, or vice versa. Locking makes "remove store data" and
    /// "snapshot store + rotate WAL" mutually exclusive.
    pub fn drop_lens(&self, lens: &str) {
        // Same ordering as append/append_schema: write_lock, then the store
        // lock, so a concurrent checkpoint cannot interleave.
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Ok(mut store) = self.store.write() {
            store.drop_lens(lens);
        }
    }

    /// Override the compaction threshold for a single lens.  Forwards to
    /// the underlying store.
    ///
    /// # Errors
    ///
    /// Returns a poisoned store lock error.
    pub fn set_lens_compact_threshold(
        &self,
        lens: &str,
        threshold: Option<usize>,
    ) -> io::Result<()> {
        let mut store = self
            .store
            .write()
            .map_err(|_| io::Error::other("store lock poisoned"))?;
        store.set_lens_compact_threshold(lens, threshold);
        Ok(())
    }

    /// Write a schema DDL statement (e.g. `CREATE LENS temp int`) to durable
    /// storage.  Persisted in the WAL when one is attached, otherwise in the
    /// store's own file (the disk backend).  No-op for a pure in-memory store.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the WAL write or the store write, and a
    /// poisoned lock error.
    pub fn append_schema(&self, stmt_text: &str) -> io::Result<()> {
        let _write_guard = self
            .write_lock
            .lock()
            .map_err(|_| io::Error::other("write lock poisoned"))?;

        if let Some(wal) = &self.wal {
            wal.lock()
                .map_err(|_| io::Error::other("WAL mutex poisoned"))?
                .append_schema(stmt_text)?;
        } else {
            self.store
                .write()
                .map_err(|_| io::Error::other("store lock poisoned"))?
                .append_schema(stmt_text)?;
        }
        Ok(())
    }

    /// Return the persisted schema DDL statements in write order, from the WAL
    /// when attached, otherwise from the store's own file.  Empty for a pure
    /// in-memory store.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading the WAL or the store, and a poisoned
    /// lock error.
    pub fn schema_stmts(&self) -> io::Result<Vec<String>> {
        match &self.wal {
            Some(wal) => wal
                .lock()
                .map_err(|_| io::Error::other("WAL mutex poisoned"))?
                .replay_schemas(),
            None => Ok(self
                .store
                .read()
                .map_err(|_| io::Error::other("store lock poisoned"))?
                .schema_stmts()),
        }
    }

    /// Highest layer ID currently in the store across all lenses.
    ///
    /// Used during WAL-replay startup to restore `next_layer_id` so new
    /// layers never collide with replayed ones.
    pub fn max_layer_id(&self) -> LayerId {
        let store = self
            .store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store
            .lens_names()
            .iter()
            .filter_map(|name| store.layers(name))
            .filter_map(|layers| layers.iter().map(|l| l.id).max())
            .max()
            .unwrap_or(0)
    }

    /// Rotate the WAL to contain only the current live layers plus any
    /// previously written schema lines, discarding entries superseded by
    /// auto-compaction.
    ///
    /// # Locking
    ///
    /// Caller must hold `self.write_lock` for the duration of this call.
    /// This is private precisely so that invariant can be enforced by its
    /// two callers (`append`'s internal calls, and the public `checkpoint`
    /// wrapper below).
    fn checkpoint_locked(&self) -> io::Result<()>
    where
        V: Codec,
    {
        self.compactions_since_checkpoint
            .store(0, Ordering::Relaxed);

        let Some(wal) = &self.wal else {
            return Ok(());
        };

        let mut wal_guard = wal
            .lock()
            .map_err(|_| io::Error::other("WAL mutex poisoned"))?;
        let _flock = wal_guard.lock_exclusive()?;
        {
            let mut store = self
                .store
                .write()
                .map_err(|_| io::Error::other("store lock poisoned"))?;
            self.refresh_store_locked(&mut wal_guard, &mut **store)?;
        }
        let (entries, flushed): (Vec<WalEntry<V>>, bool) = {
            let store = self
                .store
                .read()
                .map_err(|_| io::Error::other("store lock poisoned"))?;
            let entries = store
                .lens_names()
                .into_iter()
                .flat_map(|name| {
                    store
                        .layers(&name)
                        .map(|layers| {
                            layers
                                .iter()
                                .map(|l| WalEntry::from_layer(&name, l))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                })
                .collect();
            let flushed = store.checkpoint_flush()?;
            (entries, flushed)
        }; // store read-lock released

        let schema_lines = wal_guard.raw_schema_lines()?;
        if flushed {
            wal_guard.rotate_unlocked::<V>(&schema_lines, &[])?;
        } else {
            wal_guard.rotate_unlocked(&schema_lines, &entries)?;
        }
        Ok(())
    }

    /// Rotate the WAL to contain only the current live layers plus any
    /// previously written schema lines, discarding entries superseded by
    /// auto-compaction.
    ///
    /// Safe to call concurrently with `append`/`append_schema`: this method
    /// and those serialize on an internal write lock so a checkpoint can
    /// never rotate the WAL to a file that omits a layer/schema line that a
    /// concurrent `append`/`append_schema` has already (or is about to)
    /// write.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the checkpoint or a poisoned lock error.
    pub fn checkpoint(&self) -> io::Result<()>
    where
        V: Codec,
    {
        let _write_guard = self
            .write_lock
            .lock()
            .map_err(|_| io::Error::other("write lock poisoned"))?;
        self.checkpoint_locked()
    }

    /// Point lookup for a base lens at timestamp `t`. Newest layer wins.
    #[inline]
    pub fn at_name(&self, name: &str, t: Timestamp) -> Option<V> {
        self.store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .at(name, t)
    }

    /// N-dimensional point lookup (MVCC, `as_of`-scoped when `Some`) pushed to
    /// the store, so an on-disk backend answers without materialising layers.
    #[inline]
    pub fn get(&self, name: &str, coords: &[Timestamp], as_of: Option<i64>) -> Option<V> {
        self.store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name, coords, as_of)
    }

    /// Valid-axis range scan with non-valid axes fixed, resolved into merged
    /// segments by the store (MVCC, `as_of`-scoped when `Some`).
    #[inline]
    pub fn scan(
        &self,
        name: &str,
        start: Timestamp,
        end: Timestamp,
        fixed: &[Timestamp],
        as_of: Option<i64>,
    ) -> Vec<(Timestamp, Timestamp, V)>
    where
        V: PartialEq,
    {
        self.store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scan(name, start, end, fixed, as_of)
    }

    /// Per-layer metadata for `HISTORY`, from the store.
    #[inline]
    pub fn layer_infos(&self, name: &str) -> Vec<crate::services::store::store::LayerInfoTuple> {
        self.store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .layer_infos(name)
    }

    /// Snapshot of the layer stack for `lens` as a shared `Arc<[Layer]>` so all
    /// query phases (bounds collection, segment building, etc.) share one
    /// allocation. The snapshot is a single pointer bump — no vector clone — and
    /// the RCU append path leaves it valid for its whole lifetime. Returns
    /// `None` if the lens has never been appended to.
    pub fn layers(&self, lens: &str) -> Option<Arc<[Layer<V>]>> {
        self.store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .layers(lens)
    }

    /// Export all layers for every lens as owned data.
    ///
    /// Returns a vec of `(lens_name, layers)` pairs in arbitrary order.
    /// Layers are cheap to clone because their tau slices are `Arc`-backed.
    /// Used by the executor's `BACKUP DATABASE` handler.
    pub fn export_layers(&self) -> Vec<(String, Vec<Layer<V>>)>
    where
        V: Clone,
    {
        let store = self
            .store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store
            .lens_names()
            .into_iter()
            .filter_map(|name| store.layers(&name).map(|layers| (name, layers.to_vec())))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::cast_lossless,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        clippy::float_cmp
    )]
    use super::*;
    use crate::model::Tau;
    use crate::services::store::InMemory;

    fn db() -> Database<i64> {
        Database::new(InMemory::new())
    }

    use hegel::TestCase;
    use hegel::generators as gs;
    use hegel::generators::Generator;
    use pretty_assertions::assert_eq;

    fn layer(id: u64, items: &[(i64, i64, i64)]) -> Layer<i64> {
        // Pin `written_at` so every layer shares one transaction-time generation:
        // compaction then collapses them to a single canonical layer
        // deterministically, independent of wall-clock timing during the test.
        Layer::new_at(
            id,
            items.iter().map(|&(s, e, v)| Tau::new(s, e, v)).collect(),
            0,
        )
    }

    /// Sorted, non-overlapping taus for a `Layer<i64>`.
    fn taus_gen() -> impl Generator<Vec<Tau<i64>>> {
        gs::vecs(
            gs::integers::<i64>()
                .min_value(1)
                .max_value(20)
                .flat_map(|width| {
                    gs::integers::<i64>()
                        .min_value(0)
                        .max_value(10)
                        .flat_map(move |gap| gs::integers::<i64>().map(move |v| (width, gap, v)))
                }),
        )
        .max_size(10)
        .map(|specs| {
            let mut taus = Vec::with_capacity(specs.len());
            let mut cursor: i64 = 0;
            for (width, gap, v) in specs {
                let s = cursor + gap;
                let e = s + width;
                taus.push(Tau::new(s, e, v));
                cursor = e;
            }
            taus
        })
    }

    #[test]
    fn shared_wal_checkpoint_by_one_writer_preserves_other_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.wal");
        let a = Database::open(InMemory::<i64>::new(), &path).unwrap();
        let b = Database::open(InMemory::<i64>::new(), &path).unwrap();
        a.append("x", layer(1, &[(0, 10, 1)])).unwrap();
        // B tails A's layer on append and remaps its colliding id 1 to 2.
        b.append("x", layer(1, &[(0, 10, 2)])).unwrap();
        assert_eq!(b.at_name("x", 5), Some(2));
        a.refresh_external().unwrap();
        assert_eq!(a.at_name("x", 5), Some(2));
        // A rotates the WAL. B's writer still points at the old inode.
        // B's next append must detect the mismatch and rebuild first.
        a.checkpoint().unwrap();
        b.append("x", layer(1, &[(20, 30, 3)])).unwrap();
        assert_eq!(b.at_name("x", 25), Some(3));
        assert_eq!(b.at_name("x", 5), Some(2));
        drop(a);
        drop(b);
        let c = Database::open(InMemory::<i64>::new(), &path).unwrap();
        assert_eq!(c.at_name("x", 5), Some(2));
        assert_eq!(c.at_name("x", 25), Some(3));
    }

    #[hegel::test]
    fn pbt_shared_wal_two_writers_converge(tc: TestCase) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.wal");
        let a = Database::open(InMemory::<i64>::new(), &path).unwrap();
        let b = Database::open(InMemory::<i64>::new(), &path).unwrap();
        let ops = tc.draw(gs::integers::<usize>().min_value(1).max_value(24));
        for _ in 0..ops {
            let choice = tc.draw(gs::integers::<i64>().min_value(0).max_value(4));
            match choice {
                0 => {
                    let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
                    a.append("x", Layer::new_at(1, taus, 0)).unwrap();
                }
                1 => {
                    let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
                    b.append("x", Layer::new_at(1, taus, 0)).unwrap();
                }
                2 => a.checkpoint().unwrap(),
                3 => b.checkpoint().unwrap(),
                _ => {
                    let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
                    a.append("y", Layer::new_at(1, taus, 0)).unwrap();
                }
            }
        }
        a.refresh_external().unwrap();
        b.refresh_external().unwrap();
        let c = Database::open(InMemory::<i64>::new(), &path).unwrap();
        let probe = tc.draw(gs::integers::<i64>().min_value(-10).max_value(500));
        assert_eq!(a.at_name("x", probe), b.at_name("x", probe));
        assert_eq!(a.at_name("x", probe), c.at_name("x", probe));
        assert_eq!(a.at_name("y", probe), c.at_name("y", probe));
        let mut ids: Vec<u64> = a
            .layer_infos("x")
            .iter()
            .chain(a.layer_infos("y").iter())
            .map(|info| info.0)
            .collect();
        ids.sort_unstable();
        let total = ids.len();
        ids.dedup();
        assert_eq!(
            ids.len(),
            total,
            "layer ids must stay unique across writers"
        );
    }

    #[test]
    fn shared_wal_concurrent_handles_preserve_all_appends() {
        use std::thread;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.wal");
        let a = Database::open(InMemory::<i64>::with_threshold(usize::MAX), &path).unwrap();
        let b = Database::open(InMemory::<i64>::with_threshold(usize::MAX), &path).unwrap();
        let path_a = path.clone();
        let path_b = path.clone();
        let ta = thread::spawn(move || {
            let db = Database::open(InMemory::<i64>::with_threshold(usize::MAX), &path_a).unwrap();
            for i in 0..16 {
                db.append("x", layer(1, &[(i * 10, i * 10 + 10, i)]))
                    .unwrap();
            }
            db
        });
        let tb = thread::spawn(move || {
            let db = Database::open(InMemory::<i64>::with_threshold(usize::MAX), &path_b).unwrap();
            for i in 0..16 {
                db.append("x", layer(1, &[(1000 + i * 10, 1010 + i * 10, 100 + i)]))
                    .unwrap();
            }
            db
        });
        let da = ta.join().unwrap();
        let db2 = tb.join().unwrap();
        drop(a);
        drop(b);
        let c = Database::open(InMemory::<i64>::with_threshold(usize::MAX), &path).unwrap();
        for i in 0..16 {
            assert_eq!(c.at_name("x", i * 10), Some(i));
            assert_eq!(c.at_name("x", 1000 + i * 10), Some(100 + i));
        }
        let ids: Vec<u64> = c.layer_infos("x").iter().map(|info| info.0).collect();
        assert_eq!(ids, (1..=32).collect::<Vec<u64>>());
        da.refresh_external().unwrap();
        assert_eq!(da.at_name("x", 1000), Some(100));
        db2.refresh_external().unwrap();
        assert_eq!(db2.at_name("x", 0), Some(0));
    }

    #[test]
    fn sstable_database_tails_external_wal_appends() {
        use crate::services::store::Sstable;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("db");
        let walpath = base.with_extension("wal");
        let store: Sstable<i64> = Sstable::open(&base).unwrap();
        let db = Database::open(store, &walpath).unwrap();
        db.append("x", layer(1, &[(0, 10, 1)])).unwrap();
        {
            let mut wal = Wal::open(&walpath).unwrap();
            let entry = WalEntry::from_layer("x", &layer(77, &[(0, 10, 2)]));
            wal.append(&entry).unwrap();
        }
        db.refresh_external().unwrap();
        assert_eq!(db.at_name("x", 5), Some(2));
        db.checkpoint().unwrap();
        assert_eq!(db.at_name("x", 5), Some(2));
        {
            let mut wal = Wal::open(&walpath).unwrap();
            let entry = WalEntry::from_layer("x", &layer(78, &[(10, 20, 3)]));
            wal.append(&entry).unwrap();
        }
        db.refresh_external().unwrap();
        assert_eq!(db.at_name("x", 15), Some(3));
        assert_eq!(db.at_name("x", 5), Some(2));
        drop(db);
        let store2: Sstable<i64> = Sstable::open(&base).unwrap();
        let db2 = Database::open(store2, &walpath).unwrap();
        assert_eq!(db2.at_name("x", 5), Some(2));
        assert_eq!(db2.at_name("x", 15), Some(3));
    }

    #[hegel::test]
    fn pbt_base_lookup_matches_layer_lookup(tc: TestCase) {
        let taus = tc.draw(taus_gen());
        let probe = tc.draw(gs::integers::<i64>().min_value(-5).max_value(500));
        let db = db();
        if !taus.is_empty() {
            db.append("x", Layer::new(1, taus.clone())).unwrap();
        }
        let expected = taus.iter().find(|t| t.contains(probe)).map(|t| t.value);
        assert_eq!(db.at_name("x", probe), expected);
    }

    #[hegel::test]
    fn pbt_newest_layer_wins_after_multiple_appends(tc: TestCase) {
        let taus_a = tc.draw(taus_gen().filter(|v| !v.is_empty()));
        let taus_b = tc.draw(taus_gen().filter(|v| !v.is_empty()));
        let probe = tc.draw(gs::integers::<i64>().min_value(-5).max_value(500));
        let db = db();
        db.append("x", Layer::new(1, taus_a.clone())).unwrap();
        db.append("x", Layer::new(2, taus_b.clone())).unwrap();

        let expected = taus_b
            .iter()
            .find(|t| t.contains(probe))
            .map(|t| t.value)
            .or_else(|| taus_a.iter().find(|t| t.contains(probe)).map(|t| t.value));
        assert_eq!(db.at_name("x", probe), expected);
    }

    #[hegel::test]
    fn pbt_database_clone_shares_store(tc: TestCase) {
        let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
        let probe = tc.draw(gs::integers::<i64>().min_value(-5).max_value(500));
        let db1 = db();
        let db2 = db1.clone();
        db1.append("x", Layer::new(1, taus.clone())).unwrap();
        let expected = taus.iter().find(|t| t.contains(probe)).map(|t| t.value);
        assert_eq!(db2.at_name("x", probe), expected);
    }

    #[hegel::test]
    fn pbt_concurrent_append_and_checkpoint_preserve_all_layers(tc: TestCase) {
        use std::thread;

        let runs = tc.draw(gs::integers::<i64>().min_value(1).max_value(50));
        let tmp_dir = tempfile::tempdir().unwrap();
        let wal_path = tmp_dir.path().join("test.wal");

        let store = InMemory::<i64>::new();
        let db = Database::open(store, &wal_path).unwrap();

        let n = runs;
        let db_appender = db.clone();
        let appender = thread::spawn(move || {
            for i in 0..n {
                db_appender
                    .append("x", layer((i + 1) as u64, &[(i * 10, i * 10 + 10, i)]))
                    .unwrap();
            }
        });

        let db_checkpointer = db.clone();
        let checkpointer = thread::spawn(move || {
            for _ in 0..n {
                db_checkpointer.checkpoint().unwrap();
            }
        });

        appender.join().unwrap();
        checkpointer.join().unwrap();
        db.checkpoint().unwrap(); // final checkpoint to settle the WAL

        // Every appended layer must be queryable...
        for i in 0..n {
            assert_eq!(
                db.at_name("x", i * 10),
                Some(i),
                "layer for t={} missing from in-memory store",
                i * 10
            );
        }

        // ...and recoverable from the WAL after a fresh open (simulated restart).
        drop(db);
        let store2 = InMemory::<i64>::new();
        let db2 = Database::open(store2, &wal_path).unwrap();
        for i in 0..n {
            assert_eq!(
                db2.at_name("x", i * 10),
                Some(i),
                "layer for t={} not recovered from WAL after restart",
                i * 10
            );
        }
    }
}
