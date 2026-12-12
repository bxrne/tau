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
    pub(crate) db: DbService,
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

    /// Summary info for every database, in the style of pandas `info` and
    /// `describe`: schema, storage counts and dtype-dynamic value stats
    /// per lens. Databases are sorted by name; lenses by name. The active
    /// database is flagged on its [`DatabaseInfo`].
    ///
    /// This scans the resolved segments of every lens, so it costs one
    /// full range scan per lens. A derived lens whose expression errors
    /// over its domain fails the whole query.
    ///
    /// # Errors
    ///
    /// Returns the [`ExecError`] of the first lens whose segment scan
    /// fails (for example a derived expression error).
    pub fn info(&self) -> Result<Vec<crate::info::DatabaseInfo>, ExecError> {
        self.query.info()
    }

    /// Summary info for the named database, active or not. See
    /// [`Tau::info`] for what is reported.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownDatabase`] when the name does not
    /// exist, or the [`ExecError`] of the first lens whose segment scan
    /// fails.
    pub fn database_info(&self, name: &str) -> Result<crate::info::DatabaseInfo, ExecError> {
        self.query.database_info(name)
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
    /// Reads see only committed state while a transaction is open: buffered
    /// mutations become visible at commit, transaction time included. A read
    /// inside the transaction therefore never observes its own buffered
    /// writes, via `at`, `at_as_of` or any other read path.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::TransactionAlreadyActive`] when one is open.
    pub fn begin(&self) -> Result<(), ExecError> {
        self.db.start_transaction()
    }

    /// Commit the active transaction.
    ///
    /// Two phases. First every buffered operation is validated against the
    /// current state (with the earlier buffered operations overlaid): lens
    /// existence, declared type, arity, interval validity and expression
    /// checks. A validation failure returns the error with nothing applied -
    /// the rollback semantics hold for the whole buffer, not per operation.
    /// The validated operations are then applied in order.
    ///
    /// A residual failure during the apply phase (a WAL I/O error, or a
    /// concurrent mutation between the two phases) returns
    /// [`ExecError::CommitIncomplete`], whose message states that the
    /// operations before the failing one were already applied. A failure of
    /// the very first operation returns its error unchanged because nothing
    /// was applied.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::NoActiveTransaction`] when none is open, the
    /// validation error of the first invalid buffered operation, or
    /// [`ExecError::CommitIncomplete`] on a mid-commit apply failure.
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
    /// The commit validates the whole buffer before applying anything, so
    /// both paths preserve all-or-nothing semantics: an `Err` from `f` rolls
    /// the buffer back, and a validation error at commit applies nothing.
    /// Only a WAL I/O failure mid-apply can leave a partial commit; that
    /// surfaces as [`ExecError::CommitIncomplete`] (see [`Tau::commit`]).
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
    pub fn create_lens<'a>(&'a self, name: &'a str, ty: Type) -> Result<Lens<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::CreateLens {
            name: name.into(),
            ty,
            axes: vec![],
        })?;
        Ok(self.lens(name))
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
    ) -> Result<Lens<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::CreateLens {
            name: name.into(),
            ty,
            axes: axes.iter().map(|s| (*s).to_string()).collect(),
        })?;
        Ok(self.lens(name))
    }

    /// Create a lazy derived lens computed on read from `expr`.
    ///
    /// Derived lenses are 1-D: `expr` may only reference single-axis lenses.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::DuplicateLens`], [`ExecError::CycleDetected`],
    /// [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`] when `expr`
    /// references a multi-axis lens.
    pub fn derive<'a>(
        &'a self,
        name: &'a str,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Lens<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::Derive {
            name: name.into(),
            expr,
            range,
        })?;
        Ok(self.lens(name))
    }

    /// Create a materialised derived lens (`xderive`) auto-refreshed on source writes.
    ///
    /// On each write to a source lens, the dependent materialisations are
    /// computed before anything is written; if a materialisation would fail
    /// (an expression error on the new data), the whole write is rejected
    /// with nothing written to the store or the WAL.
    ///
    /// Materialised lenses are 1-D: `expr` may only reference single-axis
    /// lenses.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::DuplicateLens`], [`ExecError::CycleDetected`],
    /// [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`] when `expr`
    /// references a multi-axis lens.
    pub fn xderive<'a>(
        &'a self,
        name: &'a str,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Lens<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::Xderive {
            name: name.into(),
            expr,
            range,
        })?;
        Ok(self.lens(name))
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

/// Fluent handle to a named lens on a [`Tau`] engine.
#[derive(Clone, Copy)]
pub struct Lens<'a> {
    engine: &'a Tau,
    name: &'a str,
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
        Expr::ident(self.name)
    }

    /// Rolling minimum of this lens over `[t + rel_start, t + rel_end)`.
    #[must_use]
    pub fn min_over(&self, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
        self.over(AggFunc::Min, rel_start, rel_end)
    }

    /// Rolling maximum of this lens over `[t + rel_start, t + rel_end)`.
    #[must_use]
    pub fn max_over(&self, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
        self.over(AggFunc::Max, rel_start, rel_end)
    }

    /// Rolling time-weighted mean of this lens over `[t + rel_start, t + rel_end)`.
    #[must_use]
    pub fn avg_over(&self, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
        self.over(AggFunc::Avg, rel_start, rel_end)
    }

    /// Rolling sum of this lens over `[t + rel_start, t + rel_end)`.
    #[must_use]
    pub fn sum_over(&self, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
        self.over(AggFunc::Sum, rel_start, rel_end)
    }

    /// Rolling count of this lens over `[t + rel_start, t + rel_end)`.
    #[must_use]
    pub fn count_over(&self, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
        self.over(AggFunc::Count, rel_start, rel_end)
    }

    fn over(&self, func: AggFunc, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
        Expr::agg(func, self.name, rel_start, rel_end)
    }

    /// Point lookup at valid time `t`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`].
    pub fn at(&self, t: Timestamp) -> Result<Option<Value>, ExecError> {
        self.engine.query.at(self.name, t)
    }

    /// Point lookup at valid time `t` as of transaction time `as_of`.
    ///
    /// Works for base, materialised and lazy derived lenses. A derived
    /// expression evaluates against leaf data as it stood at `as_of`; the
    /// expression definition itself is the current one, since definitions
    /// cannot be replaced. Multi-axis lenses use [`Lens::at_nd`] with
    /// `as_of` instead. TTL is not applied at any level: a pinned lookup is
    /// a bitemporal query.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name and
    /// [`ExecError::InvalidExpr`] for a multi-axis lens.
    pub fn at_as_of(&self, t: Timestamp, as_of: i64) -> Result<Option<Value>, ExecError> {
        self.engine.query.at_as_of(self.name, t, as_of)
    }

    /// Point lookup pinned to one layer id.
    ///
    /// Only base and materialised lenses have layers; a lazy derived lens
    /// is rejected. TTL applies as in [`Lens::at`].
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn at_layer(&self, t: Timestamp, layer_id: u64) -> Result<Option<Value>, ExecError> {
        self.engine.query.at_layer(self.name, t, layer_id)
    }

    /// N-dimensional point lookup pinned to one layer id.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`].
    pub fn at_layer_nd(
        &self,
        coords: &[Timestamp],
        layer_id: u64,
    ) -> Result<Option<Value>, ExecError> {
        self.engine.query.at_layer_nd(self.name, coords, layer_id)
    }

    /// N-dimensional point lookup.
    ///
    /// With `as_of` set, the lookup is pinned to that transaction time and
    /// TTL is not applied; with `as_of` unset, TTL applies to the axis-0
    /// coordinate. Lazy derived lenses are 1-D and answer through
    /// `at_nd(&[t], as_of)` as they do through [`Lens::at_as_of`].
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] or [`ExecError::InvalidExpr`].
    pub fn at_nd(
        &self,
        coords: &[Timestamp],
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.engine.query.at_nd(self.name, coords, as_of)
    }

    /// Range query over `[start, end)`.
    #[must_use]
    pub const fn range(&self, start: Timestamp, end: Timestamp) -> RangeQuery<'a> {
        RangeQuery {
            engine: self.engine,
            lens: self.name,
            start,
            end,
            filter: None,
            limit: None,
            offset: None,
            as_of: None,
        }
    }

    /// N-dimensional range scan.
    ///
    /// With `as_of` set, the scan resolves as of that transaction time and
    /// TTL is not applied; with `as_of` unset, TTL clamps the axis-0 window.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::InvalidExpr`].
    pub fn range_nd(
        &self,
        start: Timestamp,
        end: Timestamp,
        fixed: &[Timestamp],
        as_of: Option<i64>,
    ) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        self.engine
            .query
            .range_nd(self.name, start, end, fixed, as_of)
    }

    /// Aggregate over `[start, end)`.
    ///
    /// With `as_of` set, the aggregate resolves as of that transaction time
    /// and TTL is not applied; with `as_of` unset, TTL clamps the window.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn reduce(
        &self,
        start: Timestamp,
        end: Timestamp,
        func: AggFunc,
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.engine.query.reduce(self.name, start, end, func, as_of)
    }

    /// Minimum value over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn min(
        &self,
        start: Timestamp,
        end: Timestamp,
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Min, as_of)
    }

    /// Maximum value over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn max(
        &self,
        start: Timestamp,
        end: Timestamp,
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Max, as_of)
    }

    /// Time-weighted mean over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn avg(
        &self,
        start: Timestamp,
        end: Timestamp,
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Avg, as_of)
    }

    /// Sum of values over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn sum(
        &self,
        start: Timestamp,
        end: Timestamp,
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Sum, as_of)
    }

    /// Number of segments over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::InvalidRange`] or [`ExecError::UnknownLens`].
    pub fn count(
        &self,
        start: Timestamp,
        end: Timestamp,
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Count, as_of)
    }

    /// Layer history, optionally filtered to layers overlapping `range`.
    ///
    /// Only base and materialised lenses have layers; a lazy derived lens
    /// is rejected with [`ExecError::InvalidExpr`]. TTL never applies.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn history(
        &self,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Vec<LayerInfo>, ExecError> {
        self.engine.query.history(self.name, range)
    }

    /// Summary info for this lens: schema (kind, dtype, axes, TTL),
    /// storage (layers, stored taus, write-time range) and value stats
    /// dynamic on the dtype, computed over the live resolved segments.
    /// Live info applies TTL, like live reads. Statistics are per
    /// segment, matching a `describe()` of the exported frame; they are
    /// not duration-weighted. Multi-axis lenses report storage facts
    /// only, with `stats` set to `None`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::NoActiveDatabase`] when no database is
    /// active, [`ExecError::UnknownLens`] for an unknown name, or the
    /// evaluation error of a derived lens over its domain.
    pub fn info(&self) -> Result<crate::info::LensInfo, ExecError> {
        self.engine.query.lens_info(self.name, None)
    }

    /// Summary info pinned to transaction time `as_of`. The segment view
    /// resolves as of the pin and TTL does not apply, like other pinned
    /// reads.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::NoActiveDatabase`] when no database is
    /// active, [`ExecError::UnknownLens`] for an unknown name, or the
    /// evaluation error of a derived lens over its domain as of the pin.
    pub fn info_as_of(&self, as_of: i64) -> Result<crate::info::LensInfo, ExecError> {
        self.engine.query.lens_info(self.name, Some(as_of))
    }

    /// Alias of [`Lens::info`], matching the pandas `describe` name for
    /// the value summary.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Lens::info`].
    pub fn describe(&self) -> Result<crate::info::LensInfo, ExecError> {
        self.info()
    }

    /// Append one interval as a new layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`], [`ExecError::InvalidRange`],
    /// [`ExecError::TypeMismatch`], or a derived-lens rejection:
    /// [`ExecError::MaterialisedLens`] for a materialised lens,
    /// [`ExecError::UnknownLens`] for a lazy derived lens.
    pub fn append(
        &self,
        start: Timestamp,
        end: Timestamp,
        value: impl Into<Value>,
    ) -> Result<(), ExecError> {
        self.engine.db.apply_lens_op(LensOp::Append {
            name: self.name.into(),
            taus: vec![(start, end, value.into())],
        })
    }

    /// Append several non-overlapping intervals as one layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`], [`ExecError::InvalidRange`],
    /// [`ExecError::TypeMismatch`], or a derived-lens rejection:
    /// [`ExecError::MaterialisedLens`] for a materialised lens,
    /// [`ExecError::UnknownLens`] for a lazy derived lens.
    pub fn append_batch(&self, taus: Vec<(Timestamp, Timestamp, Value)>) -> Result<(), ExecError> {
        self.engine.db.apply_lens_op(LensOp::Append {
            name: self.name.into(),
            taus,
        })
    }

    /// Append N-dimensional orthotopes as one layer.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`], [`ExecError::InvalidRange`],
    /// [`ExecError::TypeMismatch`], or a derived-lens rejection:
    /// [`ExecError::MaterialisedLens`] for a materialised lens,
    /// [`ExecError::UnknownLens`] for a lazy derived lens.
    pub fn append_nd(
        &self,
        taus: Vec<(Vec<(Timestamp, Timestamp)>, Value)>,
    ) -> Result<(), ExecError> {
        self.engine.db.apply_lens_op(LensOp::AppendNd {
            name: self.name.into(),
            taus,
        })
    }

    /// Bulk-load a CSV file into this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::Io`], [`ExecError::InvalidRange`]
    /// or [`ExecError::MaterialisedLens`] when this lens is materialised.
    pub fn copy_csv(&self, path: impl AsRef<Path>) -> Result<(), ExecError> {
        self.engine.db.apply_lens_op(LensOp::CopyCsv {
            name: self.name.into(),
            path: path.as_ref().to_string_lossy().into_owned(),
        })
    }

    /// Set the time-to-live of this lens.
    ///
    /// TTL is keyed to the axis-0 (valid time) coordinate, so it applies to
    /// ND lenses as it does to 1-D lenses. Live reads hide valid times
    /// before the cutoff; pinned (`as_of`) reads and `history` ignore it.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn set_ttl(&self, secs: i64) -> Result<Self, ExecError> {
        self.engine.db.apply_lens_op(LensOp::SetTtl {
            name: self.name.into(),
            secs,
        })?;
        Ok(*self)
    }

    /// Remove the time-to-live of this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn unset_ttl(&self) -> Result<Self, ExecError> {
        self.engine.db.apply_lens_op(LensOp::UnsetTtl {
            name: self.name.into(),
        })?;
        Ok(*self)
    }

    /// Set the compaction threshold override of this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn set_compact(&self, threshold: usize) -> Result<Self, ExecError> {
        self.engine.db.apply_lens_op(LensOp::SetCompact {
            name: self.name.into(),
            threshold,
        })?;
        Ok(*self)
    }

    /// Remove the compaction threshold override of this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] for an unknown name.
    pub fn unset_compact(&self) -> Result<Self, ExecError> {
        self.engine.db.apply_lens_op(LensOp::UnsetCompact {
            name: self.name.into(),
        })?;
        Ok(*self)
    }

    /// Drop this lens.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnknownLens`] when the name does not exist.
    pub fn drop(self) -> Result<(), ExecError> {
        self.engine.db.apply_lens_op(LensOp::DropLens {
            name: self.name.into(),
        })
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
    as_of: Option<i64>,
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

    /// Pin the scan to transaction time `as_of`.
    ///
    /// The whole scan, filter included, resolves against the state as of
    /// `as_of` and TTL does not apply.
    #[must_use]
    pub const fn as_of(mut self, as_of: i64) -> Self {
        self.as_of = Some(as_of);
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
            crate::services::query::RangeParams {
                filter: self.filter.as_ref(),
                limit: self.limit,
                offset: self.offset,
                as_of: self.as_of,
            },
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
        let x = engine.create_lens("x", Type::Int).unwrap();
        let mut all: Vec<(i64, i64, i64)> = Vec::new();
        let rounds = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
        for _ in 0..rounds {
            let batch = tc.draw(taus_gen());
            for &(s, e, v) in &batch {
                all.push((s, e, v));
            }
            x.append_batch(
                batch
                    .into_iter()
                    .map(|(s, e, v)| (s, e, Value::Int(v)))
                    .collect(),
            )
            .unwrap();
            let probe = tc.draw(gs::integers::<i64>().min_value(-5).max_value(500));
            assert_eq!(
                x.at(probe).unwrap().map(|v| match v {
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
        let px = engine.create_lens("px", Type::Float).unwrap();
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
        px.append(start, end, old).unwrap();
        engine.clock().set_fixed_now_ms(2_000);
        px.append(start, end, new).unwrap();

        assert_eq!(px.at(probe).unwrap(), Some(Value::Float(new)));
        assert_eq!(px.at_as_of(probe, 1_500).unwrap(), Some(Value::Float(old)));
        assert_eq!(px.at_as_of(probe, 999).unwrap(), None);
        engine.clock().clear_fixed();
    }

    #[hegel::test]
    fn pbt_engine_derived_equals_materialised(tc: TestCase) {
        let engine = Tau::in_memory();
        let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
        let src = engine.create_lens("src", Type::Int).unwrap();
        src.append_batch(
            taus.iter()
                .map(|&(s, e, v)| (s, e, Value::Int(v)))
                .collect(),
        )
        .unwrap();
        let expr = src.expr() * 2i64;
        engine.derive("lazy", expr.clone(), None).unwrap();
        let (lo, hi) = (taus.first().unwrap().0, taus.last().unwrap().1);
        engine.xderive("eager", expr, Some((lo, hi))).unwrap();
        for t in lo..hi {
            let lazy = engine.lens("lazy").at(t).unwrap();
            let eager = engine.lens("eager").at(t).unwrap();
            assert_eq!(lazy, eager, "at t={t}");
        }
    }

    #[hegel::test]
    fn pbt_engine_transaction_commits_all_or_nothing(tc: TestCase) {
        let engine = Tau::in_memory();
        let x = engine.create_lens("x", Type::Int).unwrap();
        let commit = tc.draw(gs::booleans());
        let a = tc.draw(gs::integers::<i64>());
        let b = tc.draw(gs::integers::<i64>());
        let result = engine.transaction(|_| {
            x.append(0, 10, a)?;
            x.append(10, 20, b)?;
            if commit {
                Ok(())
            } else {
                Err(ExecError::InvalidRange)
            }
        });
        if commit {
            assert!(result.is_ok());
            assert_eq!(x.at(5).unwrap(), Some(Value::Int(a)));
            assert_eq!(x.at(15).unwrap(), Some(Value::Int(b)));
        } else {
            assert!(result.is_err());
            assert_eq!(x.at(5).unwrap(), None);
            assert_eq!(x.at(15).unwrap(), None);
        }
    }

    #[hegel::test]
    fn pbt_engine_range_matches_point_lookups(tc: TestCase) {
        let engine = Tau::in_memory();
        let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
        let x = engine.create_lens("x", Type::Int).unwrap();
        x.append_batch(
            taus.iter()
                .map(|&(s, e, v)| (s, e, Value::Int(v)))
                .collect(),
        )
        .unwrap();
        let start = tc.draw(gs::integers::<i64>().min_value(0).max_value(50));
        let end = start.saturating_add(tc.draw(gs::integers::<i64>().min_value(1).max_value(100)));
        let segments = x.range(start, end).collect().unwrap();
        for (s, e, v) in segments {
            assert!(start <= s && s < e && e <= end, "segment in range");
            assert_eq!(x.at(s).unwrap(), Some(v));
        }
    }

    #[test]
    fn shared_wal_engines_see_each_other_without_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.wal");
        let a = Tau::open_wal(&path).unwrap();
        let b = Tau::open_wal(&path).unwrap();
        let x = a.create_lens("x", Type::Int).unwrap();
        x.append(0, 10, 1).unwrap();
        // B never created the lens locally. Refresh on append tails the
        // CREATE line and A's layer, then B's write lands after both.
        b.lens("x").append(0, 10, 2).unwrap();
        assert_eq!(b.lens("x").at(5).unwrap(), Some(Value::Int(2)));
        // A's live read tails B's layer. No reopen involved.
        assert_eq!(a.lens("x").at(5).unwrap(), Some(Value::Int(2)));
        let mut ids: Vec<u64> = a
            .lens("x")
            .history(None)
            .unwrap()
            .iter()
            .map(|info| info.id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
        // A lens created only on B becomes usable on A after refresh.
        let y = b.create_lens("y", Type::Int).unwrap();
        y.append(0, 10, 7).unwrap();
        assert_eq!(a.lens("y").at(5).unwrap(), Some(Value::Int(7)));
    }

    #[test]
    fn wal_first_reads_serve_before_schema_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("first.wal");
        {
            let a = Tau::open_wal(&path).unwrap();
            let x = a.create_lens("x", Type::Int).unwrap();
            x.append(0, 10, 1).unwrap();
            let expr = x.expr() * 2i64;
            a.derive("double", expr, None).unwrap();
        }
        // Open defers schema replay. The base read serves from WAL data.
        let b = Tau::open_wal(&path).unwrap();
        assert_eq!(b.lens("x").at(5).unwrap(), Some(Value::Int(1)));
        assert_eq!(
            b.lens("x").range(0, 10).collect().unwrap(),
            vec![(0, 10, Value::Int(1))]
        );
        assert_eq!(b.lens("x").history(None).unwrap().len(), 1);
        // A derived read needs its definition. It replays the parked ops.
        assert_eq!(b.lens("double").at(5).unwrap(), Some(Value::Int(2)));
        // Writes after replay behave normally.
        b.lens("x").append(0, 10, 3).unwrap();
        assert_eq!(b.lens("x").at(5).unwrap(), Some(Value::Int(3)));
        assert_eq!(b.lens("double").at(5).unwrap(), Some(Value::Int(6)));
    }

    #[test]
    fn wal_first_ttl_blocks_fast_serve_until_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ttl.wal");
        {
            let a = Tau::open_wal(&path).unwrap();
            a.clock().set_fixed_now_ms(2_000_000);
            let x = a.create_lens("x", Type::Int).unwrap();
            x.append(0, 100, 1).unwrap();
            x.set_ttl(10).unwrap();
        }
        // The parked SetTtl op blocks fast serving. Replay applies TTL.
        // The cutoff is valid time 1990, so the read hides the layer.
        let b = Tau::open_wal(&path).unwrap();
        assert_eq!(b.lens("x").at(50).unwrap(), None);
        assert_eq!(b.lens("x").history(None).unwrap().len(), 1);
    }

    #[hegel::test]
    fn pbt_wal_first_serves_match_fully_replayed_origin(tc: TestCase) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("first.wal");
        let rounds = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
        let mut all: Vec<(i64, i64, i64)> = Vec::new();
        let (lo, hi) = {
            let a = Tau::open_wal(&path).unwrap();
            let x = a.create_lens("x", Type::Int).unwrap();
            let mut lo = i64::MAX;
            let mut hi = i64::MIN;
            for _ in 0..rounds {
                let batch = tc.draw(taus_gen().filter(|v| !v.is_empty()));
                for &(s, e, _) in &batch {
                    lo = lo.min(s);
                    hi = hi.max(e);
                }
                x.append_batch(
                    batch
                        .iter()
                        .map(|&(s, e, v)| (s, e, Value::Int(v)))
                        .collect(),
                )
                .unwrap();
                all.extend(batch.iter().copied());
            }
            let expr = x.expr() * 2i64;
            a.derive("double", expr.clone(), None).unwrap();
            a.xderive("eager", expr, Some((lo, hi))).unwrap();
            (lo, hi)
        };
        let probe = tc.draw(
            gs::integers::<i64>()
                .min_value(lo)
                .max_value(hi.saturating_sub(1)),
        );
        let expected = reference(&all, probe);
        let expected_value = expected.map(Value::Int);
        let expected_double = expected.map(|v| Value::Int(v.wrapping_mul(2)));

        // Open defers schema replay. Stored data serves from the WAL.
        let b = Tau::open_wal(&path).unwrap();
        assert_eq!(b.lens("x").at(probe).unwrap(), expected_value);
        assert_eq!(b.lens("eager").at(probe).unwrap(), expected_double);
        assert_eq!(b.lens("x").history(None).unwrap().len(), rounds);
        let fast_range = b.lens("x").range(lo, hi).collect().unwrap();
        // Derived reads replay the parked ops. Results must not change.
        assert_eq!(b.lens("double").at(probe).unwrap(), expected_double);
        assert_eq!(b.lens("x").range(lo, hi).collect().unwrap(), fast_range);
        // Writes after replay rematerialise on this engine too.
        b.lens("x").append(lo, lo.saturating_add(1), 777).unwrap();
        assert_eq!(b.lens("x").at(lo).unwrap(), Some(Value::Int(777)));
        assert_eq!(b.lens("eager").at(lo).unwrap(), Some(Value::Int(1554)));
        assert_eq!(b.lens("double").at(lo).unwrap(), Some(Value::Int(1554)));
    }

    #[hegel::test]
    fn pbt_engine_backup_and_restore_preserve_reads(tc: TestCase) {
        let engine = Tau::in_memory();
        let taus = tc.draw(taus_gen().filter(|v| !v.is_empty()));
        let x = engine.create_lens("x", Type::Int).unwrap();
        x.append_batch(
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
        assert_eq!(restored.lens("x").at(probe).unwrap(), x.at(probe).unwrap());
    }

    #[hegel::test]
    fn pbt_engine_wal_fault_leaves_memory_untouched(tc: TestCase) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Tau::open_wal(dir.path().join("tau.wal")).unwrap();
        let x = engine.create_lens("x", Type::Int).unwrap();
        let v = tc.draw(gs::integers::<i64>());
        engine.faults().arm_wal_write_failure(1);
        assert!(x.append(0, 10, v).is_err());
        assert_eq!(
            x.at(5).unwrap(),
            None,
            "failed WAL write must not reach the store"
        );
        x.append(0, 10, v).unwrap();
        assert_eq!(x.at(5).unwrap(), Some(Value::Int(v)));
    }

    #[hegel::test]
    fn pbt_engine_txn_validation_failure_applies_nothing(tc: TestCase) {
        let engine = Tau::in_memory();
        let x = engine.create_lens("x", Type::Int).unwrap();
        let v = tc.draw(gs::integers::<i64>());
        // Buffer a valid append followed by ops that fail validation at
        // commit: an unknown lens, a type mismatch, and an overlapping batch.
        engine.begin().unwrap();
        x.append(0, 10, v).unwrap();
        engine.lens("missing").append(0, 10, v).unwrap();
        engine.lens("x").append(5, 15, v).unwrap();
        let err = engine.commit().unwrap_err();
        assert!(matches!(
            err,
            ExecError::UnknownLens(_) | ExecError::TypeMismatch { .. } | ExecError::InvalidRange
        ));
        // Rollback semantics hold for the whole buffer: nothing applied.
        assert_eq!(x.at(5).unwrap(), None);
        assert!(!engine.lenses().unwrap().contains(&"missing".to_string()));
    }

    #[hegel::test]
    fn pbt_engine_commit_wal_failure_mid_commit_reports_partial(tc: TestCase) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Tau::open_wal(dir.path().join("tau.wal")).unwrap();
        let x = engine.create_lens("x", Type::Int).unwrap();
        let v = tc.draw(gs::integers::<i64>());
        engine.begin().unwrap();
        x.append(0, 10, v).unwrap();
        engine.create_lens("y", Type::Int).unwrap();
        // Fail the second apply-phase WAL write: the first op (the append)
        // succeeds, the second (the CREATE) fails.
        engine.faults().arm_wal_write_failure(2);
        let err = engine.commit().unwrap_err();
        assert!(
            matches!(err, ExecError::CommitIncomplete(_))
                && err.to_string().contains("already applied"),
            "expected CommitIncomplete, got {err:?}"
        );
        // The op before the failing one was applied; the failing one was not.
        assert_eq!(x.at(5).unwrap(), Some(Value::Int(v)));
        assert!(!engine.lenses().unwrap().contains(&"y".to_string()));
        // The transaction is over: further mutations apply directly again.
        x.append(10, 20, v).unwrap();
        assert_eq!(x.at(15).unwrap(), Some(Value::Int(v)));
    }

    #[hegel::test]
    fn pbt_engine_written_at_strictly_increasing_under_backwards_pinning(tc: TestCase) {
        let engine = Tau::in_memory();
        let x = engine.create_lens("x", Type::Int).unwrap();
        let v = tc.draw(gs::integers::<i64>());
        // Pin backwards and forwards between appends: issued written_at
        // stamps must still be strictly increasing.
        for (i, pin) in [1_000i64, 500, 1_000, 0, 2_000].iter().enumerate() {
            engine.clock().set_fixed_now_ms(*pin);
            x.append(0, 10, v.saturating_add(i64::try_from(i).unwrap_or(0)))
                .unwrap();
        }
        let mut infos = x.history(None).unwrap();
        infos.sort_by_key(|l| l.id);
        for w in infos.windows(2) {
            let [a, b] = w else { continue };
            assert!(
                b.written_at > a.written_at,
                "written_at must strictly increase: {} -> {}",
                a.written_at,
                b.written_at
            );
        }
    }

    #[hegel::test]
    fn pbt_engine_xderive_write_error_leaves_source_and_wal_untouched(tc: TestCase) {
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("tau.wal");
        let engine = Tau::open_wal(&wal_path).unwrap();
        let src = engine.create_lens("src", Type::Int).unwrap();
        let v = tc.draw(gs::integers::<i64>().min_value(-5).max_value(5));
        src.append(0, 10, v).unwrap();
        // 10 / (v - 10) is safe while v != 10; a later append of 10 makes
        // the materialisation divide by zero.
        let expr = src.expr() / (src.expr() - 10);
        engine.xderive("inv", expr, Some((0, 100))).unwrap();
        let err = src.append(20, 30, 10).unwrap_err();
        assert!(err.to_string().contains("divide by zero"));
        // Err implies nothing written: the source lens is unchanged...
        assert_eq!(src.at(25).unwrap(), None);
        // ...and the WAL still replays to the pre-failure state.
        drop(engine);
        let reopened = Tau::open_wal(&wal_path).unwrap();
        let src2 = reopened.lens("src");
        assert_eq!(src2.at(25).unwrap(), None);
        assert_eq!(src2.at(5).unwrap(), Some(Value::Int(v)));
        assert!(reopened.lenses().unwrap().contains(&"inv".to_string()));
    }

    #[test]
    fn lens_info_resolves_live_view_and_storage() {
        use crate::info::LensStats;
        let engine = Tau::in_memory();
        let temp = engine.create_lens("temp", Type::Float).unwrap();
        engine.clock().set_fixed_now_ms(1_000);
        temp.append_batch(vec![
            (0, 10, Value::Float(10.0)),
            (10, 20, Value::Float(20.0)),
        ])
        .unwrap();
        engine.clock().set_fixed_now_ms(2_000);
        // Correction: newest wins for [10, 20); stored taus still count both.
        temp.append(10, 20, Value::Float(30.0)).unwrap();

        let info = temp.info().unwrap();
        assert_eq!(info.name, "temp");
        assert_eq!(info.kind, crate::info::LensKind::Base);
        assert_eq!(info.dtype, Some(Type::Float));
        assert_eq!(info.layers, 2);
        assert_eq!(info.stored_taus, 3);
        assert_eq!(info.first_written_at, Some(1_000));
        assert_eq!(info.last_written_at, Some(2_000));
        assert_eq!(info.valid_from, Some(0));
        assert_eq!(info.valid_to, Some(20));
        assert_eq!(info.segments, 2);
        assert_eq!(info.covered, 20);
        assert_eq!(info.null_segments, 0);
        let LensStats::Numeric(s) = info.stats.unwrap() else {
            panic!("expected numeric stats");
        };
        assert_eq!(s.count, 2);
        assert_eq!(s.min, Some(10.0));
        assert_eq!(s.max, Some(30.0));
        assert_eq!(s.mean, Some(20.0));
        assert!(matches!(
            engine.lens("missing").info(),
            Err(ExecError::UnknownLens(_))
        ));
    }

    #[test]
    fn lens_info_as_of_pins_view_and_bypasses_ttl() {
        use crate::info::LensStats;
        let engine = Tau::in_memory();
        let temp = engine.create_lens("temp", Type::Float).unwrap();
        engine.clock().set_fixed_now_ms(1_000);
        temp.append(0, 10, Value::Float(10.0)).unwrap();
        engine.clock().set_fixed_now_ms(2_000);
        temp.append(0, 10, Value::Float(20.0)).unwrap();
        // Move valid-time now to 100 s with a 1 s TTL: cutoff 99 hides
        // the segment at [0, 10) from the live view entirely.
        engine.clock().set_fixed_now_ms(100_000);
        temp.set_ttl(1).unwrap();
        let live = temp.info().unwrap();
        assert_eq!(live.segments, 0);
        assert_eq!(live.layers, 2);
        let LensStats::Numeric(s) = live.stats.unwrap() else {
            panic!("expected numeric stats");
        };
        assert_eq!(s.count, 0);

        // Pinned reads bypass TTL and see the belief at the pin.
        let pinned = temp.info_as_of(1_500).unwrap();
        assert_eq!(pinned.as_of, Some(1_500));
        let LensStats::Numeric(s) = pinned.stats.unwrap() else {
            panic!("expected numeric stats");
        };
        assert_eq!(s.mean, Some(10.0));
        let pinned_now = temp.info_as_of(2_500).unwrap();
        let LensStats::Numeric(s) = pinned_now.stats.unwrap() else {
            panic!("expected numeric stats");
        };
        assert_eq!(s.mean, Some(20.0));
    }

    #[test]
    fn lens_info_reports_kind_dtype_and_nd_limits() {
        use crate::info::{LensKind, LensStats};
        let engine = Tau::in_memory();
        let temp = engine.create_lens("temp", Type::Float).unwrap();
        temp.append(0, 10, 1.5).unwrap();
        engine.derive("double", temp.expr() * 2.0, None).unwrap();
        engine
            .xderive("eager", temp.expr() * 2.0, Some((0, 10)))
            .unwrap();
        let grid = engine
            .create_lens_nd("grid", Type::Int, &["time", "device"])
            .unwrap();
        grid.append_nd(vec![(vec![(0, 10), (0, 1)], Value::Int(5))])
            .unwrap();

        let lazy = engine.lens("double").info().unwrap();
        assert_eq!(lazy.kind, LensKind::Derived);
        assert_eq!(lazy.dtype, None);
        assert_eq!(lazy.layers, 0);
        let LensStats::Numeric(s) = lazy.stats.unwrap() else {
            panic!("expected numeric stats");
        };
        assert_eq!(s.mean, Some(3.0));

        let eager = engine.lens("eager").info().unwrap();
        assert_eq!(eager.kind, LensKind::Materialised);
        assert_eq!(eager.dtype, Some(Type::Float));
        assert_eq!(engine.lens("eager").describe().unwrap(), eager);

        let nd = grid.info().unwrap();
        assert_eq!(nd.kind, LensKind::Base);
        assert_eq!(nd.axes, vec!["time".to_string(), "device".to_string()]);
        assert_eq!(nd.stats, None);
        assert_eq!(nd.stored_taus, 1);
        assert_eq!(nd.valid_from, Some(0));
        assert_eq!(nd.valid_to, Some(10));
    }

    #[test]
    fn engine_info_spans_all_databases() {
        let engine = Tau::new();
        engine.create_database("b").unwrap();
        let x = engine.create_lens("x", Type::Int).unwrap();
        x.append(0, 10, 7).unwrap();
        engine.create_database("a").unwrap();
        engine.use_database("a").unwrap();
        engine.create_lens("empty", Type::Str).unwrap();

        let infos = engine.info().unwrap();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].name, "a");
        assert!(infos[0].active);
        assert_eq!(infos[0].lenses.len(), 1);
        assert_eq!(infos[0].lenses[0].name, "empty");
        assert_eq!(infos[1].name, "b");
        assert!(!infos[1].active);
        assert_eq!(infos[1].lenses[0].name, "x");

        let one = engine.database_info("b").unwrap();
        assert_eq!(one.lenses[0].segments, 1);
        assert!(matches!(
            engine.database_info("missing"),
            Err(ExecError::UnknownDatabase(_))
        ));
        let text = engine.info().unwrap()[0].to_string();
        assert!(text.contains("Database 'a' (active)"), "{text}");
    }

    #[hegel::test]
    fn pbt_engine_type_mismatch_is_rejected(tc: TestCase) {
        let engine = Tau::in_memory();
        let s = engine.create_lens("s", Type::Str).unwrap();
        let v = tc.draw(gs::integers::<i64>());
        let result = s.append(0, 10, v);
        assert!(matches!(result, Err(ExecError::TypeMismatch { .. })));
    }
}
