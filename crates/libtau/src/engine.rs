//! The embeddable Tau time-series database engine.
//!
//! Pure synchronous Rust with zero external runtime dependencies.
//!
//! Every engine method returns a [`Result`] whose error is [`ExecError`].
//! The engine is shared behind an `Arc`, so every method takes `&self` and
//! the engine is safe to use from many threads at once.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::clock::Clock;
use crate::expr::{AggFunc, Expr, Type};
use crate::model::Timestamp;
use crate::services::db::{DbService, ExecError, LayerInfo, LensOp, StorageBackend};
use crate::services::query::QueryService;
use crate::services::store::{COMPACT_THRESHOLD, FaultInjector};
use crate::value::Value;

/// Embeddable bitemporal time-series database engine.
///
/// Use [`Tau::in_memory`] (or [`Tau::open_wal`] / [`Tau::open_disk`]) for
/// single-database `SQLite`-style embedding, or [`Tau::new`] for multi-database
/// management.
pub struct Tau {
    clock: Arc<Clock>,
    faults: Arc<FaultInjector>,
    db: DbService,
    query: QueryService,
}

impl Tau {
    /// Empty multi-database in-memory engine (no active database until
    /// [`Tau::create_database`] is called).
    #[must_use]
    pub fn new() -> Self {
        Self::with_threshold(COMPACT_THRESHOLD)
    }

    /// Empty multi-database in-memory engine with a custom compaction threshold.
    #[must_use]
    pub fn with_threshold(compact_threshold: usize) -> Self {
        Self::with_backend(StorageBackend::Memory, compact_threshold)
    }

    /// Ready-to-use in-memory engine with a `"default"` database created and active.
    ///
    /// # Panics
    ///
    /// Panics only if creating the `"default"` database fails, which a fresh
    /// engine cannot do.
    #[must_use]
    pub fn in_memory() -> Self {
        let engine = Self::new();
        let created = engine.create_database("default");
        assert!(
            created.is_ok(),
            "fresh engine cannot have duplicate default"
        );
        engine
    }

    /// Engine configured with an explicit storage backend for newly created databases.
    #[must_use]
    pub fn with_backend(backend: StorageBackend, compact_threshold: usize) -> Self {
        let clock = Arc::new(Clock::system());
        let faults = Arc::new(FaultInjector::new());
        let db = DbService::new(backend, compact_threshold, clock.clone(), faults.clone());
        let query = QueryService::new(db.registry());
        Self {
            clock,
            faults,
            db,
            query,
        }
    }

    /// Single-file WAL-backed database with a `"default"` database created and
    /// replayed on open.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of opening or replaying the WAL file.
    pub fn open_wal(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_wal_threshold(path, COMPACT_THRESHOLD)
    }

    /// Single-file WAL-backed database with a custom compaction threshold.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of opening or replaying the WAL file.
    pub fn open_wal_threshold(
        path: impl AsRef<Path>,
        compact_threshold: usize,
    ) -> io::Result<Self> {
        let engine = Self::with_threshold(compact_threshold);
        engine.db.open_wal_default(path)?;
        Ok(engine)
    }

    /// Disk-backed multi-database engine using `SSTable` runs and a
    /// per-database WAL under `dir`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of creating the directory.
    pub fn open_disk(dir: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_disk_options(dir, COMPACT_THRESHOLD, true, None)
    }

    /// Disk-backed engine with explicit compaction and WAL options.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of creating the directory.
    pub fn open_disk_options(
        dir: impl AsRef<Path>,
        compact_threshold: usize,
        wal_fsync_each: bool,
        wal_max_bytes: Option<u64>,
    ) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        Ok(Self::with_backend(
            StorageBackend::Disk {
                dir,
                wal_fsync_each,
                wal_max_bytes,
            },
            compact_threshold,
        ))
    }

    /// Create a named database. If no database is active yet, it becomes active.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::DuplicateDatabase`] when the name exists, and
    /// [`ExecError::Io`] when the disk backend cannot open its files.
    pub fn create_database(&self, name: &str) -> Result<(), ExecError> {
        self.db.create_database(name)
    }

    /// Drop a named database. Clears the active cursor if it was active.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownDatabase`] when the name does not exist.
    pub fn drop_database(&self, name: &str) -> Result<(), ExecError> {
        self.db.drop_database(name)
    }

    /// Select the active database.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownDatabase`] when the name does not exist.
    pub fn use_database(&self, name: &str) -> Result<(), ExecError> {
        self.db.use_database(name)
    }

    /// Name of the active database, if any.
    #[must_use]
    pub fn active(&self) -> Option<String> {
        self.db.active()
    }

    /// Sorted list of all database names.
    #[must_use]
    pub fn databases(&self) -> Vec<String> {
        self.query.databases()
    }

    /// Sorted list of all lens names (base + derived) in the active database.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::NoActiveDatabase`] when no database is active.
    pub fn lenses(&self) -> Result<Vec<String>, ExecError> {
        self.query.lenses()
    }

    /// Back up `db_name` to a self-contained WAL file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownDatabase`] for an unknown name, and
    /// [`ExecError::Io`] when the file cannot be written.
    pub fn backup(&self, db_name: &str, path: impl AsRef<Path>) -> Result<(), ExecError> {
        self.db.backup_database(db_name, path.as_ref())
    }

    /// Restore a database from a backup WAL file at `path` under `db_name`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::DuplicateDatabase`] when the name exists, and
    /// [`ExecError::Io`] when the file cannot be read.
    pub fn restore(&self, db_name: &str, path: impl AsRef<Path>) -> Result<(), ExecError> {
        self.db.restore_database(db_name, path.as_ref())
    }

    /// Begin a transaction. Subsequent lens mutations buffer until [`Tau::commit`]
    /// or [`Tau::rollback`].
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::TransactionAlreadyActive`] when one is open.
    pub fn begin(&self) -> Result<(), ExecError> {
        self.db.start_transaction()
    }

    /// Commit the active transaction atomically.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::NoActiveTransaction`] when none is open, and the
    /// error of the first buffered operation that fails.
    pub fn commit(&self) -> Result<(), ExecError> {
        self.db.commit()
    }

    /// Discard all buffered mutations in the active transaction.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::NoActiveTransaction`] when none is open.
    pub fn rollback(&self) -> Result<(), ExecError> {
        self.db.rollback()
    }

    /// Whether a transaction is currently active.
    #[must_use]
    pub fn is_in_transaction(&self) -> bool {
        self.db.is_in_transaction()
    }

    /// Run `f` inside a transaction: commits if `f` returns `Ok`, rolls back
    /// automatically if `f` returns `Err`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::TransactionAlreadyActive`] when one is open, the
    /// error of `f`, or the error of the commit.
    pub fn transaction<F, R>(&self, f: F) -> Result<R, ExecError>
    where
        F: FnOnce(&Self) -> Result<R, ExecError>,
    {
        self.begin()?;
        match f(self) {
            Ok(res) => {
                self.commit()?;
                Ok(res)
            }
            Err(e) => {
                drop(self.rollback());
                Err(e)
            }
        }
    }

    /// Borrow a fluent handle to the lens named `name`.
    #[must_use]
    pub const fn lens<'a>(&'a self, name: &'a str) -> Lens<'a> {
        Lens { engine: self, name }
    }

    /// Create a 1-D base lens and return a fluent handle to it.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::DuplicateLens`] when the name is used.
    pub fn create_lens<'a>(&'a self, name: &'a str, ty: Type) -> Result<BaseLens<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::CreateLens {
            name: name.into(),
            ty,
            axes: vec![],
        })?;
        Ok(BaseLens {
            lens: self.lens(name),
            _kind: std::marker::PhantomData,
        })
    }

    /// Create a multi-axis (N-D) base lens and return a fluent handle to it.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::DuplicateLens`] when the name is used, and
    /// [`ExecError::InvalidExpr`] when two axis names are equal.
    pub fn create_lens_nd<'a>(
        &'a self,
        name: &'a str,
        ty: Type,
        axes: &[&str],
    ) -> Result<BaseLens<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::CreateLens {
            name: name.into(),
            ty,
            axes: axes.iter().map(|s| (*s).to_string()).collect(),
        })?;
        Ok(BaseLens {
            lens: self.lens(name),
            _kind: std::marker::PhantomData,
        })
    }

    /// Create a lazy derived lens computed on read from `expr`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::DuplicateLens`], [`ExecError::CycleDetected`] or
    /// [`ExecError::UnknownLens`].
    pub fn derive<'a>(
        &'a self,
        name: &'a str,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<DerivedLens<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::Derive {
            name: name.into(),
            expr,
            range,
        })?;
        Ok(DerivedLens {
            lens: self.lens(name),
            _kind: std::marker::PhantomData,
        })
    }

    /// Create a materialised derived lens (`xderive`) auto-refreshed on source writes.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::DuplicateLens`], [`ExecError::CycleDetected`] or
    /// [`ExecError::UnknownLens`].
    pub fn xderive<'a>(
        &'a self,
        name: &'a str,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<MaterialisedLens<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::Xderive {
            name: name.into(),
            expr,
            range,
        })?;
        Ok(MaterialisedLens {
            lens: self.lens(name),
            _kind: std::marker::PhantomData,
        })
    }

    /// Drop a lens (base or derived).
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] when the name does not exist.
    pub fn drop_lens(&self, name: &str) -> Result<(), ExecError> {
        self.db
            .apply_lens_op(LensOp::DropLens { name: name.into() })
    }

    /// Set a time-to-live in seconds for a lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn set_ttl(&self, name: &str, secs: i64) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::SetTtl {
            name: name.into(),
            secs,
        })
    }

    /// Remove the time-to-live of a lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn unset_ttl(&self, name: &str) -> Result<(), ExecError> {
        self.db
            .apply_lens_op(LensOp::UnsetTtl { name: name.into() })
    }

    /// Set a compaction threshold override for a lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn set_compact(&self, name: &str, threshold: usize) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::SetCompact {
            name: name.into(),
            threshold,
        })
    }

    /// Remove the compaction threshold override of a lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn unset_compact(&self, name: &str) -> Result<(), ExecError> {
        self.db
            .apply_lens_op(LensOp::UnsetCompact { name: name.into() })
    }

    /// Append a single interval `[start, end) -> value` as a new layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`], [`ExecError::InvalidRange`] or
    /// [`ExecError::TypeMismatch`].
    pub fn append(
        &self,
        lens: &str,
        start: Timestamp,
        end: Timestamp,
        value: impl Into<Value>,
    ) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::Append {
            name: lens.into(),
            taus: vec![(start, end, value.into())],
        })
    }

    /// Append multiple non-overlapping intervals atomically as one layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`], [`ExecError::InvalidRange`] or
    /// [`ExecError::TypeMismatch`].
    pub fn append_batch(
        &self,
        lens: &str,
        taus: Vec<(Timestamp, Timestamp, Value)>,
    ) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::Append {
            name: lens.into(),
            taus,
        })
    }

    /// Append N-dimensional orthotope intervals atomically as one layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`], [`ExecError::InvalidRange`] or
    /// [`ExecError::TypeMismatch`].
    pub fn append_nd(
        &self,
        lens: &str,
        taus: Vec<(Vec<(Timestamp, Timestamp)>, Value)>,
    ) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::AppendNd {
            name: lens.into(),
            taus,
        })
    }

    /// Bulk-load `start,end,value` rows from a CSV file into a single layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::Io`] when the file cannot be read or parsed, and
    /// [`ExecError::InvalidRange`] for overlapping rows.
    pub fn copy_csv(&self, lens: &str, path: impl AsRef<Path>) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::CopyCsv {
            name: lens.into(),
            path: path.as_ref().to_string_lossy().into_owned(),
        })
    }

    /// Point lookup at valid timestamp `t` (newest layer wins).
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`].
    pub fn at(&self, lens: &str, t: Timestamp) -> Result<Option<Value>, ExecError> {
        self.query.at(lens, t)
    }

    /// Bitemporal point lookup at valid time `t` as of transaction time `as_of` (ms).
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn at_as_of(
        &self,
        lens: &str,
        t: Timestamp,
        as_of: i64,
    ) -> Result<Option<Value>, ExecError> {
        self.query.at_as_of(lens, t, as_of)
    }

    /// Point lookup pinned to a specific physical layer id.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn at_layer(
        &self,
        lens: &str,
        t: Timestamp,
        layer_id: u64,
    ) -> Result<Option<Value>, ExecError> {
        self.query.at_layer(lens, t, layer_id)
    }

    /// N-dimensional point lookup across all declared axes, optionally scoped by `as_of`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`] on an
    /// arity mismatch.
    pub fn at_nd(
        &self,
        lens: &str,
        coords: &[Timestamp],
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.query.at_nd(lens, coords, as_of)
    }

    /// Build a composable range query over `[start, end)`.
    #[must_use]
    pub const fn range<'a>(
        &'a self,
        lens: &'a str,
        start: Timestamp,
        end: Timestamp,
    ) -> RangeQuery<'a> {
        RangeQuery {
            engine: self,
            lens,
            start,
            end,
            filter: None,
            limit: None,
            offset: None,
        }
    }

    /// N-dimensional range scan along valid time `[start, end)` with remaining axes fixed.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] for an empty range, and
    /// [`ExecError::InvalidExpr`] on an arity mismatch.
    pub fn range_nd(
        &self,
        lens: &str,
        start: Timestamp,
        end: Timestamp,
        fixed: &[Timestamp],
    ) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        self.query.range_nd(lens, start, end, fixed)
    }

    /// Aggregate `lens` over `[start, end)` using `func`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] for an empty range, and
    /// [`ExecError::UnknownLens`] for an unknown name.
    pub fn reduce(
        &self,
        lens: &str,
        start: Timestamp,
        end: Timestamp,
        func: AggFunc,
    ) -> Result<Option<Value>, ExecError> {
        self.query.reduce(lens, start, end, func)
    }

    /// Layer history metadata for `lens`, optionally filtered to layers overlapping `range`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn history(
        &self,
        lens: &str,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Vec<LayerInfo>, ExecError> {
        self.query.history(lens, range)
    }

    /// The engine's virtual clock (for deterministic simulation).
    #[must_use]
    pub fn clock(&self) -> Arc<Clock> {
        self.clock.clone()
    }

    /// The engine's WAL fault injector (for deterministic testing).
    #[must_use]
    pub fn faults(&self) -> Arc<FaultInjector> {
        self.faults.clone()
    }

    /// Disable or enable per-record WAL fsync across all databases.
    pub fn set_wal_fsync_each(&self, on: bool) {
        self.db.set_wal_fsync_each(on);
    }

    /// Set a soft WAL file-size cap (bytes) across all databases.
    pub fn set_wal_max_bytes(&self, bytes: u64) {
        self.db.set_wal_max_bytes(bytes);
    }

    /// Flush and sync WAL files for all databases.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the flush or the sync.
    pub fn flush_wal(&self) -> io::Result<()> {
        self.db.flush_wal()
    }
}

impl Default for Tau {
    fn default() -> Self {
        Self::new()
    }
}

/// Marker for a base lens: writable, storage-backed.
pub struct Base;

/// Marker for a lazy derived lens: read-only.
pub struct Derived;

/// Marker for a materialised lens: read-only, engine-maintained.
pub struct Materialised;

/// Fluent handle to a named lens on a [`Tau`] engine.
#[derive(Clone, Copy)]
pub struct Lens<'a> {
    engine: &'a Tau,
    name: &'a str,
}

/// Writable handle to a base lens.
pub type BaseLens<'a> = TypedLens<'a, Base>;

/// Read-only handle to a lazy derived lens.
pub type DerivedLens<'a> = TypedLens<'a, Derived>;

/// Read-only handle to a materialised lens.
pub type MaterialisedLens<'a> = TypedLens<'a, Materialised>;

/// A lens handle tagged with its kind. The tag decides which methods exist:
/// only a [`Base`] handle can write.
#[derive(Clone, Copy)]
pub struct TypedLens<'a, Kind> {
    lens: Lens<'a>,
    _kind: std::marker::PhantomData<Kind>,
}

impl<'a> Lens<'a> {
    /// The lens name.
    #[must_use]
    pub const fn name(&self) -> &'a str {
        self.name
    }

    /// Build an expression that references this lens.
    #[must_use]
    pub fn expr(&self) -> Expr {
        crate::expr::lens(self.name)
    }

    /// Point lookup at valid time `t`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`].
    pub fn at(&self, t: Timestamp) -> Result<Option<Value>, ExecError> {
        self.engine.at(self.name, t)
    }

    /// Point lookup at valid time `t` as of transaction time `as_of`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn at_as_of(&self, t: Timestamp, as_of: i64) -> Result<Option<Value>, ExecError> {
        self.engine.at_as_of(self.name, t, as_of)
    }

    /// Point lookup pinned to one layer id.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn at_layer(&self, t: Timestamp, layer_id: u64) -> Result<Option<Value>, ExecError> {
        self.engine.at_layer(self.name, t, layer_id)
    }

    /// N-dimensional point lookup.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`].
    pub fn at_nd(
        &self,
        coords: &[Timestamp],
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.engine.at_nd(self.name, coords, as_of)
    }

    /// Range query over `[start, end)`.
    #[must_use]
    pub const fn range(&self, start: Timestamp, end: Timestamp) -> RangeQuery<'_> {
        self.engine.range(self.name, start, end)
    }

    /// N-dimensional range scan.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::InvalidExpr`].
    pub fn range_nd(
        &self,
        start: Timestamp,
        end: Timestamp,
        fixed: &[Timestamp],
    ) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        self.engine.range_nd(self.name, start, end, fixed)
    }

    /// Aggregate over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn reduce(
        &self,
        start: Timestamp,
        end: Timestamp,
        func: AggFunc,
    ) -> Result<Option<Value>, ExecError> {
        self.engine.reduce(self.name, start, end, func)
    }

    /// Minimum value over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn min(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Min)
    }

    /// Maximum value over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn max(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Max)
    }

    /// Time-weighted mean over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn avg(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Avg)
    }

    /// Sum of values over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn sum(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Sum)
    }

    /// Number of segments over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn count(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Count)
    }

    /// Layer history, optionally filtered to layers overlapping `range`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn history(
        &self,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Vec<LayerInfo>, ExecError> {
        self.engine.history(self.name, range)
    }

    /// Set the time-to-live of this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn set_ttl(&self, secs: i64) -> Result<Self, ExecError> {
        self.engine.set_ttl(self.name, secs)?;
        Ok(*self)
    }

    /// Remove the time-to-live of this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn unset_ttl(&self) -> Result<Self, ExecError> {
        self.engine.unset_ttl(self.name)?;
        Ok(*self)
    }

    /// Set the compaction threshold override of this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn set_compact(&self, threshold: usize) -> Result<Self, ExecError> {
        self.engine.set_compact(self.name, threshold)?;
        Ok(*self)
    }

    /// Remove the compaction threshold override of this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn unset_compact(&self) -> Result<Self, ExecError> {
        self.engine.unset_compact(self.name)?;
        Ok(*self)
    }

    /// Drop this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] when the name does not exist.
    pub fn drop(self) -> Result<(), ExecError> {
        self.engine.drop_lens(self.name)
    }
}

impl<Kind> TypedLens<'_, Kind> {
    /// The inner untagged handle.
    #[must_use]
    pub const fn lens(&self) -> Lens<'_> {
        self.lens
    }

    /// The lens name.
    #[must_use]
    pub const fn name(&self) -> &str {
        self.lens.name()
    }

    /// Build an expression that references this lens.
    #[must_use]
    pub fn expr(&self) -> Expr {
        self.lens.expr()
    }

    /// Point lookup at valid time `t`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`].
    pub fn at(&self, t: Timestamp) -> Result<Option<Value>, ExecError> {
        self.lens.at(t)
    }

    /// Range query over `[start, end)`.
    #[must_use]
    pub const fn range(&self, start: Timestamp, end: Timestamp) -> RangeQuery<'_> {
        self.lens.range(start, end)
    }

    /// Aggregate over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn reduce(
        &self,
        start: Timestamp,
        end: Timestamp,
        func: AggFunc,
    ) -> Result<Option<Value>, ExecError> {
        self.lens.reduce(start, end, func)
    }

    /// Layer history, optionally filtered to layers overlapping `range`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn history(
        &self,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Vec<LayerInfo>, ExecError> {
        self.lens.history(range)
    }

    /// Drop this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] when the name does not exist.
    pub fn drop(self) -> Result<(), ExecError> {
        self.lens.drop()
    }
}

impl TypedLens<'_, Base> {
    /// Append one interval as a new layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`], [`ExecError::InvalidRange`] or
    /// [`ExecError::TypeMismatch`].
    pub fn append(
        &self,
        start: Timestamp,
        end: Timestamp,
        value: impl Into<Value>,
    ) -> Result<(), ExecError> {
        self.lens.engine.append(self.lens.name, start, end, value)
    }

    /// Append several non-overlapping intervals as one layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`], [`ExecError::InvalidRange`] or
    /// [`ExecError::TypeMismatch`].
    pub fn append_batch(&self, taus: Vec<(Timestamp, Timestamp, Value)>) -> Result<(), ExecError> {
        self.lens.engine.append_batch(self.lens.name, taus)
    }

    /// Append N-dimensional orthotopes as one layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`], [`ExecError::InvalidRange`] or
    /// [`ExecError::TypeMismatch`].
    pub fn append_nd(
        &self,
        taus: Vec<(Vec<(Timestamp, Timestamp)>, Value)>,
    ) -> Result<(), ExecError> {
        self.lens.engine.append_nd(self.lens.name, taus)
    }

    /// Bulk-load a CSV file into this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::Io`] or [`ExecError::InvalidRange`].
    pub fn copy_csv(&self, path: impl AsRef<Path>) -> Result<(), ExecError> {
        self.lens.engine.copy_csv(self.lens.name, path)
    }
}

impl TypedLens<'_, Derived> {
    /// N-dimensional range scan.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::InvalidExpr`].
    pub fn range_nd(
        &self,
        start: Timestamp,
        end: Timestamp,
        fixed: &[Timestamp],
    ) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        self.lens.range_nd(start, end, fixed)
    }
}

impl TypedLens<'_, Materialised> {
    /// Point lookup as of transaction time `as_of`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn at_as_of(&self, t: Timestamp, as_of: i64) -> Result<Option<Value>, ExecError> {
        self.lens.at_as_of(t, as_of)
    }

    /// Point lookup pinned to one layer id.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn at_layer(&self, t: Timestamp, layer_id: u64) -> Result<Option<Value>, ExecError> {
        self.lens.at_layer(t, layer_id)
    }
}

/// Composable range query builder over `[start, end)`.
pub struct RangeQuery<'a> {
    engine: &'a Tau,
    lens: &'a str,
    start: Timestamp,
    end: Timestamp,
    filter: Option<Expr>,
    limit: Option<usize>,
    offset: Option<usize>,
}

impl RangeQuery<'_> {
    /// Keep only segments where `expr` evaluates to `true`.
    #[must_use]
    pub fn filter(mut self, expr: Expr) -> Self {
        self.filter = Some(expr);
        self
    }

    /// Return at most `n` segments.
    #[must_use]
    pub const fn limit(mut self, n: usize) -> Self {
        self.limit = Some(n);
        self
    }

    /// Skip the first `n` segments.
    #[must_use]
    pub const fn offset(mut self, n: usize) -> Self {
        self.offset = Some(n);
        self
    }

    /// Execute the range scan and collect `(start, end, value)` segments.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn collect(self) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        self.engine.query.range(
            self.lens,
            self.start,
            self.end,
            self.filter.as_ref(),
            self.limit,
            self.offset,
        )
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
    use hegel::TestCase;
    use hegel::generators as gs;
    use hegel::generators::Generator;

    /// Sorted, non-overlapping `(start, end, value)` triples that walk a cursor
    /// forward: the shape every 1-D layer requires.
    fn taus_gen() -> impl Generator<Vec<(i64, i64, i64)>> {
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
        .max_size(12)
        .map(|specs| {
            let mut out = Vec::with_capacity(specs.len());
            let mut cursor: i64 = 0;
            for (width, gap, v) in specs {
                let start = cursor.saturating_add(gap);
                let end = start.saturating_add(width);
                out.push((start, end, v));
                cursor = end;
            }
            out
        })
    }

    /// Newest-wins reference over an ordered list of layers.
    fn reference(taus: &[(i64, i64, i64)], t: i64) -> Option<i64> {
        taus.iter()
            .rev()
            .find(|&&(s, e, _)| s <= t && t < e)
            .map(|&(_, _, v)| v)
    }

    #[hegel::test]
    fn pbt_engine_append_matches_newest_wins_reference(tc: TestCase) {
        let engine = Tau::in_memory();
        engine.create_lens("x", Type::Int).unwrap();
        let mut all: Vec<(i64, i64, i64)> = Vec::new();
        let rounds = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
        for _ in 0..rounds {
            let batch = tc.draw(taus_gen());
            for &(s, e, v) in &batch {
                all.push((s, e, v));
            }
            engine
                .append_batch(
                    "x",
                    batch
                        .into_iter()
                        .map(|(s, e, v)| (s, e, Value::Int(v)))
                        .collect(),
                )
                .unwrap();
            let probe = tc.draw(gs::integers::<i64>().min_value(-5).max_value(500));
            assert_eq!(
                engine.at("x", probe).unwrap().map(|v| match v {
                    Value::Int(i) => i,
                    _ => i64::MIN,
                }),
                reference(&all, probe)
            );
        }
    }

    #[hegel::test]
    fn pbt_engine_as_of_sees_the_past_belief(tc: TestCase) {
        let engine = Tau::in_memory();
        engine.create_lens("px", Type::Float).unwrap();
        let start = tc.draw(gs::integers::<i64>().min_value(0).max_value(50));
        let width = tc.draw(gs::integers::<i64>().min_value(1).max_value(50));
        let end = start.saturating_add(width);
        let old = tc.draw(gs::floats::<f64>().filter(|f| f.is_finite()));
        let new = tc.draw(gs::floats::<f64>().filter(|f| f.is_finite()));
        let probe = tc.draw(
            gs::integers::<i64>()
                .min_value(start)
                .max_value(end.saturating_sub(1)),
        );

        engine.clock().set_fixed_now_ms(1_000);
        engine.append("px", start, end, old).unwrap();
        engine.clock().set_fixed_now_ms(2_000);
        engine.append("px", start, end, new).unwrap();

        assert_eq!(engine.at("px", probe).unwrap(), Some(Value::Float(new)));
        assert_eq!(
            engine.at_as_of("px", probe, 1_500).unwrap(),
            Some(Value::Float(old))
        );
        assert_eq!(engine.at_as_of("px", probe, 999).unwrap(), None);
        engine.clock().clear_fixed();
    }

    #[hegel::test]
    fn pbt_engine_derived_equals_materialised(tc: TestCase) {
        let engine = Tau::in_memory();
        let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
        engine.create_lens("src", Type::Int).unwrap();
        engine
            .append_batch(
                "src",
                taus.iter()
                    .map(|&(s, e, v)| (s, e, Value::Int(v)))
                    .collect(),
            )
            .unwrap();
        let expr = crate::expr::lens("src") * 2i64;
        engine.derive("lazy", expr.clone(), None).unwrap();
        let (lo, hi) = (taus.first().unwrap().0, taus.last().unwrap().1);
        engine.xderive("eager", expr, Some((lo, hi))).unwrap();
        for t in lo..hi {
            let lazy = engine.at("lazy", t).unwrap();
            let eager = engine.at("eager", t).unwrap();
            assert_eq!(lazy, eager, "at t={t}");
        }
    }

    #[hegel::test]
    fn pbt_engine_transaction_commits_all_or_nothing(tc: TestCase) {
        let engine = Tau::in_memory();
        engine.create_lens("x", Type::Int).unwrap();
        let commit = tc.draw(gs::booleans());
        let a = tc.draw(gs::integers::<i64>());
        let b = tc.draw(gs::integers::<i64>());
        let result = engine.transaction(|e| {
            e.append("x", 0, 10, a)?;
            e.append("x", 10, 20, b)?;
            if commit {
                Ok(())
            } else {
                Err(ExecError::InvalidRange)
            }
        });
        if commit {
            assert!(result.is_ok());
            assert_eq!(engine.at("x", 5).unwrap(), Some(Value::Int(a)));
            assert_eq!(engine.at("x", 15).unwrap(), Some(Value::Int(b)));
        } else {
            assert!(result.is_err());
            assert_eq!(engine.at("x", 5).unwrap(), None);
            assert_eq!(engine.at("x", 15).unwrap(), None);
        }
    }

    #[hegel::test]
    fn pbt_engine_range_matches_point_lookups(tc: TestCase) {
        let engine = Tau::in_memory();
        let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
        engine.create_lens("x", Type::Int).unwrap();
        engine
            .append_batch(
                "x",
                taus.iter()
                    .map(|&(s, e, v)| (s, e, Value::Int(v)))
                    .collect(),
            )
            .unwrap();
        let start = tc.draw(gs::integers::<i64>().min_value(0).max_value(50));
        let end = start.saturating_add(tc.draw(gs::integers::<i64>().min_value(1).max_value(100)));
        let segments = engine.range("x", start, end).collect().unwrap();
        for (s, e, v) in segments {
            assert!(start <= s && s < e && e <= end, "segment in range");
            assert_eq!(engine.at("x", s).unwrap(), Some(v));
        }
    }

    #[hegel::test]
    fn pbt_engine_backup_and_restore_preserve_reads(tc: TestCase) {
        let engine = Tau::in_memory();
        let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
        engine.create_lens("x", Type::Int).unwrap();
        engine
            .append_batch(
                "x",
                taus.iter()
                    .map(|&(s, e, v)| (s, e, Value::Int(v)))
                    .collect(),
            )
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup.wal");
        engine.backup("default", &path).unwrap();

        let restored = Tau::new();
        restored.restore("copy", &path).unwrap();
        restored.use_database("copy").unwrap();
        let probe = tc.draw(gs::integers::<i64>().min_value(-5).max_value(500));
        assert_eq!(
            restored.at("x", probe).unwrap(),
            engine.at("x", probe).unwrap()
        );
    }

    #[hegel::test]
    fn pbt_engine_wal_fault_leaves_memory_untouched(tc: TestCase) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Tau::open_wal(dir.path().join("tau.wal")).unwrap();
        engine.create_lens("x", Type::Int).unwrap();
        let v = tc.draw(gs::integers::<i64>());
        engine.faults().arm_wal_write_failure(1);
        assert!(engine.append("x", 0, 10, v).is_err());
        assert_eq!(
            engine.at("x", 5).unwrap(),
            None,
            "failed WAL write must not reach the store"
        );
        engine.append("x", 0, 10, v).unwrap();
        assert_eq!(engine.at("x", 5).unwrap(), Some(Value::Int(v)));
    }

    #[hegel::test]
    fn pbt_engine_type_mismatch_is_rejected(tc: TestCase) {
        let engine = Tau::in_memory();
        engine.create_lens("s", Type::Str).unwrap();
        let v = tc.draw(gs::integers::<i64>());
        let result = engine.append("s", 0, 10, v);
        assert!(matches!(result, Err(ExecError::TypeMismatch { .. })));
    }
}
