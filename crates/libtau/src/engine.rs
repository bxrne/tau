//! The embeddable Tau time-series database engine.
//!
//! Pure synchronous Rust with zero external runtime dependencies.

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
/// single-database SQLite-style embedding, or [`Tau::new`] for multi-database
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
    pub fn new() -> Self {
        Self::with_threshold(COMPACT_THRESHOLD)
    }

    /// Empty multi-database in-memory engine with a custom compaction threshold.
    pub fn with_threshold(compact_threshold: usize) -> Self {
        Self::with_backend(StorageBackend::Memory, compact_threshold)
    }

    /// Ready-to-use in-memory engine with a `"default"` database created and active.
    pub fn in_memory() -> Self {
        let engine = Self::new();
        engine
            .create_database("default")
            .expect("fresh engine cannot have duplicate default");
        engine
    }

    /// Engine configured with an explicit storage backend for newly created databases.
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
    pub fn open_wal(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_wal_threshold(path, COMPACT_THRESHOLD)
    }

    /// Single-file WAL-backed database with a custom compaction threshold.
    pub fn open_wal_threshold(path: impl AsRef<Path>, compact_threshold: usize) -> io::Result<Self> {
        let engine = Self::with_threshold(compact_threshold);
        engine.db.open_wal_default(path)?;
        Ok(engine)
    }

    /// Disk-backed multi-database engine using SSTable runs + per-database WAL
    /// under `dir`.
    pub fn open_disk(dir: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_disk_options(dir, COMPACT_THRESHOLD, true, None)
    }

    /// Disk-backed engine with explicit compaction and WAL options.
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

    // -----------------------------------------------------------------------
    // Database lifecycle & transactions
    // -----------------------------------------------------------------------

    /// Create a named database. If no database is active yet, it becomes active.
    pub fn create_database(&self, name: &str) -> Result<(), ExecError> {
        self.db.create_database(name)
    }

    /// Drop a named database. Clears the active cursor if it was active.
    pub fn drop_database(&self, name: &str) -> Result<(), ExecError> {
        self.db.drop_database(name)
    }

    /// Select the active database.
    pub fn use_database(&self, name: &str) -> Result<(), ExecError> {
        self.db.use_database(name)
    }

    /// Name of the active database, if any.
    pub fn active(&self) -> Option<String> {
        self.db.active()
    }

    /// Sorted list of all database names.
    pub fn databases(&self) -> Vec<String> {
        self.query.databases()
    }

    /// Sorted list of all lens names (base + derived) in the active database.
    pub fn lenses(&self) -> Result<Vec<String>, ExecError> {
        self.query.lenses()
    }

    /// Back up `db_name` to a self-contained WAL file at `path`.
    pub fn backup(&self, db_name: &str, path: impl AsRef<Path>) -> Result<(), ExecError> {
        self.db.backup_database(db_name, path.as_ref())
    }

    /// Restore a database from a backup WAL file at `path` under `db_name`.
    pub fn restore(&self, db_name: &str, path: impl AsRef<Path>) -> Result<(), ExecError> {
        self.db.restore_database(db_name, path.as_ref())
    }

    /// Begin a transaction. Subsequent lens mutations buffer until [`Tau::commit`]
    /// or [`Tau::rollback`].
    pub fn begin(&self) -> Result<(), ExecError> {
        self.db.start_transaction()
    }

    /// Commit the active transaction atomically.
    pub fn commit(&self) -> Result<(), ExecError> {
        self.db.commit()
    }

    /// Discard all buffered mutations in the active transaction.
    pub fn rollback(&self) -> Result<(), ExecError> {
        self.db.rollback()
    }

    /// Whether a transaction is currently active.
    pub fn is_in_transaction(&self) -> bool {
        self.db.is_in_transaction()
    }

    /// Run `f` inside a transaction: commits if `f` returns `Ok`, rolls back
    /// automatically if `f` returns `Err`.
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
                let _ = self.rollback();
                Err(e)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Lens DDL & composable handles
    // -----------------------------------------------------------------------

    /// Borrow a fluent handle to the lens named `name`.
    pub fn lens<'a>(&'a self, name: &'a str) -> LensRef<'a> {
        LensRef { engine: self, name }
    }

    /// Create a 1-D base lens and return a fluent handle to it.
    pub fn create_lens<'a>(&'a self, name: &'a str, ty: Type) -> Result<LensRef<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::CreateLens {
            name: name.into(),
            ty,
            axes: vec![],
        })?;
        Ok(self.lens(name))
    }

    /// Create a multi-axis (N-D) base lens and return a fluent handle to it.
    pub fn create_lens_nd<'a>(
        &'a self,
        name: &'a str,
        ty: Type,
        axes: &[&str],
    ) -> Result<LensRef<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::CreateLens {
            name: name.into(),
            ty,
            axes: axes.iter().map(|s| (*s).to_string()).collect(),
        })?;
        Ok(self.lens(name))
    }

    /// Create a lazy derived lens computed on read from `expr`.
    pub fn derive<'a>(
        &'a self,
        name: &'a str,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<LensRef<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::Derive {
            name: name.into(),
            expr,
            range,
        })?;
        Ok(self.lens(name))
    }

    /// Create a materialised derived lens (`xderive`) auto-refreshed on source writes.
    pub fn xderive<'a>(
        &'a self,
        name: &'a str,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<LensRef<'a>, ExecError> {
        self.db.apply_lens_op(LensOp::Xderive {
            name: name.into(),
            expr,
            range,
        })?;
        Ok(self.lens(name))
    }

    /// Drop a lens (base or derived).
    pub fn drop_lens(&self, name: &str) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::DropLens { name: name.into() })
    }

    pub fn set_ttl(&self, name: &str, secs: i64) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::SetTtl {
            name: name.into(),
            secs,
        })
    }

    pub fn unset_ttl(&self, name: &str) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::UnsetTtl { name: name.into() })
    }

    pub fn set_compact(&self, name: &str, threshold: usize) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::SetCompact {
            name: name.into(),
            threshold,
        })
    }

    pub fn unset_compact(&self, name: &str) -> Result<(), ExecError> {
        self.db
            .apply_lens_op(LensOp::UnsetCompact { name: name.into() })
    }

    // -----------------------------------------------------------------------
    // Direct write & query methods
    // -----------------------------------------------------------------------

    /// Append a single interval `[start, end) -> value` as a new layer.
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
    pub fn copy_csv(&self, lens: &str, path: impl AsRef<Path>) -> Result<(), ExecError> {
        self.db.apply_lens_op(LensOp::CopyCsv {
            name: lens.into(),
            path: path.as_ref().to_string_lossy().into_owned(),
        })
    }

    /// Point lookup at valid timestamp `t` (newest layer wins).
    pub fn at(&self, lens: &str, t: Timestamp) -> Result<Option<Value>, ExecError> {
        self.query.at(lens, t)
    }

    /// Bitemporal point lookup at valid time `t` as of transaction time `as_of` (ms).
    pub fn at_as_of(
        &self,
        lens: &str,
        t: Timestamp,
        as_of: i64,
    ) -> Result<Option<Value>, ExecError> {
        self.query.at_as_of(lens, t, as_of)
    }

    /// Point lookup pinned to a specific physical layer id.
    pub fn at_layer(
        &self,
        lens: &str,
        t: Timestamp,
        layer_id: u64,
    ) -> Result<Option<Value>, ExecError> {
        self.query.at_layer(lens, t, layer_id)
    }

    /// N-dimensional point lookup across all declared axes, optionally scoped by `as_of`.
    pub fn at_nd(
        &self,
        lens: &str,
        coords: &[Timestamp],
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.query.at_nd(lens, coords, as_of)
    }

    /// Build a composable range query over `[start, end)`.
    pub fn range<'a>(&'a self, lens: &'a str, start: Timestamp, end: Timestamp) -> RangeQuery<'a> {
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
    pub fn history(
        &self,
        lens: &str,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Vec<LayerInfo>, ExecError> {
        self.query.history(lens, range)
    }

    // -----------------------------------------------------------------------
    // Clock, WAL tuning & deterministic simulation helpers
    // -----------------------------------------------------------------------

    /// The engine's virtual clock (for deterministic simulation).
    pub fn clock(&self) -> Arc<Clock> {
        self.clock.clone()
    }

    /// The engine's WAL fault injector (for deterministic testing).
    pub fn faults(&self) -> Arc<FaultInjector> {
        self.faults.clone()
    }

    /// Disable/enable per-record WAL fsync across all databases.
    pub fn set_wal_fsync_each(&self, on: bool) {
        self.db.set_wal_fsync_each(on);
    }

    /// Set a soft WAL file-size cap (bytes) across all databases.
    pub fn set_wal_max_bytes(&self, bytes: u64) {
        self.db.set_wal_max_bytes(bytes);
    }

    /// Flush and sync WAL files for all databases.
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
pub struct LensRef<'a> {
    engine: &'a Tau,
    name: &'a str,
}

impl<'a> LensRef<'a> {
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// Build an expression referencing this lens.
    pub fn expr(&self) -> Expr {
        crate::expr::lens(self.name)
    }

    pub fn append(
        &self,
        start: Timestamp,
        end: Timestamp,
        value: impl Into<Value>,
    ) -> Result<Self, ExecError> {
        self.engine.append(self.name, start, end, value)?;
        Ok(*self)
    }

    pub fn append_batch(
        &self,
        taus: Vec<(Timestamp, Timestamp, Value)>,
    ) -> Result<Self, ExecError> {
        self.engine.append_batch(self.name, taus)?;
        Ok(*self)
    }

    pub fn append_nd(
        &self,
        taus: Vec<(Vec<(Timestamp, Timestamp)>, Value)>,
    ) -> Result<Self, ExecError> {
        self.engine.append_nd(self.name, taus)?;
        Ok(*self)
    }

    pub fn copy_csv(&self, path: impl AsRef<Path>) -> Result<Self, ExecError> {
        self.engine.copy_csv(self.name, path)?;
        Ok(*self)
    }

    pub fn at(&self, t: Timestamp) -> Result<Option<Value>, ExecError> {
        self.engine.at(self.name, t)
    }

    pub fn at_as_of(&self, t: Timestamp, as_of: i64) -> Result<Option<Value>, ExecError> {
        self.engine.at_as_of(self.name, t, as_of)
    }

    pub fn at_layer(&self, t: Timestamp, layer_id: u64) -> Result<Option<Value>, ExecError> {
        self.engine.at_layer(self.name, t, layer_id)
    }

    pub fn at_nd(
        &self,
        coords: &[Timestamp],
        as_of: Option<i64>,
    ) -> Result<Option<Value>, ExecError> {
        self.engine.at_nd(self.name, coords, as_of)
    }

    pub fn range(&self, start: Timestamp, end: Timestamp) -> RangeQuery<'a> {
        self.engine.range(self.name, start, end)
    }

    pub fn range_nd(
        &self,
        start: Timestamp,
        end: Timestamp,
        fixed: &[Timestamp],
    ) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
        self.engine.range_nd(self.name, start, end, fixed)
    }

    pub fn reduce(
        &self,
        start: Timestamp,
        end: Timestamp,
        func: AggFunc,
    ) -> Result<Option<Value>, ExecError> {
        self.engine.reduce(self.name, start, end, func)
    }

    pub fn min(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Min)
    }

    pub fn max(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Max)
    }

    pub fn avg(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Avg)
    }

    pub fn sum(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Sum)
    }

    pub fn count(&self, start: Timestamp, end: Timestamp) -> Result<Option<Value>, ExecError> {
        self.reduce(start, end, AggFunc::Count)
    }

    pub fn history(
        &self,
        range: Option<(Timestamp, Timestamp)>,
    ) -> Result<Vec<LayerInfo>, ExecError> {
        self.engine.history(self.name, range)
    }

    pub fn set_ttl(&self, secs: i64) -> Result<Self, ExecError> {
        self.engine.set_ttl(self.name, secs)?;
        Ok(*self)
    }

    pub fn unset_ttl(&self) -> Result<Self, ExecError> {
        self.engine.unset_ttl(self.name)?;
        Ok(*self)
    }

    pub fn set_compact(&self, threshold: usize) -> Result<Self, ExecError> {
        self.engine.set_compact(self.name, threshold)?;
        Ok(*self)
    }

    pub fn unset_compact(&self) -> Result<Self, ExecError> {
        self.engine.unset_compact(self.name)?;
        Ok(*self)
    }

    pub fn drop(self) -> Result<(), ExecError> {
        self.engine.drop_lens(self.name)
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

impl<'a> RangeQuery<'a> {
    /// Keep only segments where `expr` evaluates to `true`.
    pub fn filter(mut self, expr: Expr) -> Self {
        self.filter = Some(expr);
        self
    }

    /// Return at most `n` segments.
    pub fn limit(mut self, n: usize) -> Self {
        self.limit = Some(n);
        self
    }

    /// Skip the first `n` segments.
    pub fn offset(mut self, n: usize) -> Self {
        self.offset = Some(n);
        self
    }

    /// Execute the range scan and collect `(start, end, value)` segments.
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
