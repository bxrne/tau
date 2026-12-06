//! Database service: mutations, schema management, transactions, and
//! backup/restore over the shared database registry.

pub(crate) mod database;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::clock::Clock;
use crate::expr::{Expr, Type};
use crate::model::{Layer, LayerId, Tau, Timestamp};
use crate::schema::{SchemaOp, parse_csv_value};
use crate::services::query::eval::{materialise_expr, would_cycle};
use crate::services::store::{
    FaultInjector, InMemory, Sstable, Store,
    wal::{Wal, WalEntry},
};
use crate::value::Value;

pub use database::Database;

/// Metadata about a single layer returned by `history`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerInfo {
    /// Monotonic layer identifier assigned at write time.
    pub id: LayerId,
    /// Wall-clock write time (milliseconds since Unix epoch).
    pub written_at: i64,
    /// Earliest tau start in this layer.
    pub min_start: Timestamp,
    /// Latest tau end in this layer.
    pub max_end: Timestamp,
    /// Number of taus in this layer.
    pub tau_count: usize,
}

/// All errors database operations can produce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecError {
    /// No active database selected.
    NoActiveDatabase,
    /// Targeted a database that doesn't exist.
    UnknownDatabase(String),
    /// Created a database name already present.
    DuplicateDatabase(String),
    /// Reference to a lens that is neither base nor derived in the active DB.
    UnknownLens(String),
    /// Created or derived a lens name already in use.
    DuplicateLens(String),
    /// Append value's runtime type does not match the lens's declared type.
    TypeMismatch {
        lens: String,
        expected: Type,
        got: String,
    },
    /// Expression evaluation or arity check failed.
    InvalidExpr(String),
    /// Invalid `[start, end)` interval (`start >= end`) or overlapping batch taus.
    InvalidRange,
    /// A storage I/O error (WAL write failure, disk error, etc.).
    Io(String),
    /// Derivation would introduce a reference cycle.
    CycleDetected(String),
    /// `begin` issued while a transaction is already active.
    TransactionAlreadyActive,
    /// `commit` or `rollback` issued without an active transaction.
    NoActiveTransaction,
    /// Direct write targeted a materialised (`xderive`) lens.
    MaterialisedLens(String),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoActiveDatabase => write!(f, "no active database"),
            Self::UnknownDatabase(name) => write!(f, "unknown database: {name}"),
            Self::DuplicateDatabase(name) => write!(f, "duplicate database: {name}"),
            Self::UnknownLens(name) => write!(f, "unknown lens: {name}"),
            Self::DuplicateLens(name) => write!(f, "duplicate lens: {name}"),
            Self::TypeMismatch {
                lens,
                expected,
                got,
            } => write!(
                f,
                "type mismatch on lens {lens}: expected {expected}, got {got}"
            ),
            Self::InvalidExpr(msg) => write!(f, "invalid expression: {msg}"),
            Self::InvalidRange => write!(f, "invalid range"),
            Self::Io(msg) => write!(f, "io error: {msg}"),
            Self::CycleDetected(msg) => write!(f, "cycle detected: {msg}"),
            Self::TransactionAlreadyActive => write!(f, "transaction already active"),
            Self::NoActiveTransaction => write!(f, "no active transaction"),
            Self::MaterialisedLens(name) => write!(f, "materialised lens: {name}"),
        }
    }
}

impl std::error::Error for ExecError {}

impl From<io::Error> for ExecError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// Where newly-created databases persist their layer data.
#[derive(Clone)]
pub enum StorageBackend {
    /// In-memory only. WAL (if configured) provides crash recovery.
    Memory,
    /// Every database gets `<dir>/<name>.manifest`, `<dir>/<name>.run.<id>`,
    /// and `<dir>/<name>.wal`.
    Disk {
        dir: PathBuf,
        wal_fsync_each: bool,
        wal_max_bytes: Option<u64>,
    },
}

/// Definition of a materialised (`xderive`) lens.
#[derive(Clone)]
pub(crate) struct XderiveDef {
    pub(crate) expr: Expr,
    pub(crate) range: Option<(Timestamp, Timestamp)>,
    pub(crate) deps: Vec<String>,
}

/// Per-database state: the store plus the lens schema.
pub(crate) struct DbState {
    pub(crate) db: Database<Value>,
    pub(crate) base_types: HashMap<String, Type>,
    pub(crate) next_layer_id: u64,
    pub(crate) derived: HashMap<String, Expr>,
    pub(crate) derived_ranges: HashMap<String, (Timestamp, Timestamp)>,
    pub(crate) xderived: HashMap<String, XderiveDef>,
    pub(crate) ttl_secs: HashMap<String, i64>,
    pub(crate) axes: HashMap<String, Vec<String>>,
    pub(crate) compact_overrides: HashMap<String, usize>,
    pub(crate) clock: Arc<Clock>,
}

impl DbState {
    fn from_db(db: Database<Value>, clock: Arc<Clock>) -> Self {
        let next_layer_id = db.max_layer_id().saturating_add(1);
        Self {
            db,
            base_types: HashMap::default(),
            next_layer_id,
            derived: HashMap::default(),
            derived_ranges: HashMap::default(),
            xderived: HashMap::default(),
            ttl_secs: HashMap::default(),
            axes: HashMap::default(),
            compact_overrides: HashMap::default(),
            clock,
        }
    }

    fn new(compact_threshold: usize, clock: Arc<Clock>) -> Self {
        Self::from_db(
            Database::new(InMemory::<Value>::with_threshold(compact_threshold)),
            clock,
        )
    }

    fn with_disk(
        base: impl AsRef<Path>,
        compact_threshold: usize,
        wal_fsync_each: bool,
        wal_max_bytes: Option<u64>,
        clock: Arc<Clock>,
    ) -> io::Result<(Self, Vec<String>)> {
        let base = base.as_ref();
        let mut store = Sstable::open(base)?;
        store.set_compact_threshold(compact_threshold);

        let wal_path = base.with_extension("wal");
        let mut wal = Wal::open(&wal_path)?;
        wal.replay(&mut store)?;

        if wal.replay_schemas()?.is_empty() {
            for op in store.schema_stmts() {
                wal.append_schema(&op)?;
            }
        }

        wal.set_fsync_each(wal_fsync_each);
        if let Some(bytes) = wal_max_bytes {
            wal.set_max_bytes(bytes);
        }

        let db = Database::with_wal(store, wal);
        let schema_ops = db.schema_stmts()?;
        Ok((Self::from_db(db, clock), schema_ops))
    }

    fn with_wal(
        path: impl AsRef<Path>,
        compact_threshold: usize,
        clock: Arc<Clock>,
    ) -> io::Result<(Self, Vec<String>)> {
        let store = InMemory::<Value>::with_threshold(compact_threshold);
        let db = Database::open(store, path)?;
        let schema_ops = db.schema_stmts()?;
        Ok((Self::from_db(db, clock), schema_ops))
    }
}

/// Shared registry of named databases plus the active-database cursor.
pub(crate) struct Registry {
    pub(crate) databases: HashMap<String, Arc<RwLock<DbState>>>,
    pub(crate) active: Option<String>,
}

impl Registry {
    fn new() -> Self {
        Self {
            databases: HashMap::default(),
            active: None,
        }
    }

    pub(crate) fn active_db_arc(&self) -> Result<Arc<RwLock<DbState>>, ExecError> {
        let name = self.active.as_deref().ok_or(ExecError::NoActiveDatabase)?;
        self.databases
            .get(name)
            .cloned()
            .ok_or_else(|| ExecError::UnknownDatabase(name.into()))
    }
}

pub(crate) fn ensure_lens_exists(state: &DbState, name: &str) -> Result<(), ExecError> {
    if state.base_types.contains_key(name) || state.derived.contains_key(name) {
        Ok(())
    } else {
        Err(ExecError::UnknownLens(name.into()))
    }
}

pub(crate) fn ensure_base_lens(
    state: &DbState,
    name: &str,
    op_kind: &str,
) -> Result<(), ExecError> {
    if state.base_types.contains_key(name) {
        Ok(())
    } else if state.derived.contains_key(name) {
        Err(ExecError::InvalidExpr(format!(
            "{op_kind} is only supported for base lenses"
        )))
    } else {
        Err(ExecError::UnknownLens(name.into()))
    }
}

pub(crate) fn ensure_single_axis(
    state: &DbState,
    name: &str,
    op_kind: &str,
) -> Result<(), ExecError> {
    state.axes.get(name).map_or(Ok(()), |axes| {
        Err(ExecError::InvalidExpr(format!(
            "{op_kind}: lens '{name}' has {} axes; supply one coordinate per axis",
            axes.len()
        )))
    })
}

pub(crate) fn arity_error(name: &str, declared: usize, supplied: usize) -> ExecError {
    ExecError::InvalidExpr(format!(
        "lens '{name}' has {declared} axes but the operation supplies {supplied}"
    ))
}

/// A lens-scoped mutation that can be executed immediately or buffered inside a
/// transaction.
#[derive(Clone)]
pub(crate) enum LensOp {
    CreateLens {
        name: String,
        ty: Type,
        axes: Vec<String>,
    },
    Append {
        name: String,
        taus: Vec<(Timestamp, Timestamp, Value)>,
    },
    AppendNd {
        name: String,
        taus: Vec<(Vec<(Timestamp, Timestamp)>, Value)>,
    },
    CopyCsv {
        name: String,
        path: String,
    },
    Derive {
        name: String,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    },
    Xderive {
        name: String,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    },
    DropLens {
        name: String,
    },
    SetTtl {
        name: String,
        secs: i64,
    },
    UnsetTtl {
        name: String,
    },
    SetCompact {
        name: String,
        threshold: usize,
    },
    UnsetCompact {
        name: String,
    },
}

type PendingOp = (Option<String>, LensOp);

/// The mutation service.
pub(crate) struct DbService {
    registry: Arc<RwLock<Registry>>,
    pending: Mutex<Option<Vec<PendingOp>>>,
    compact_threshold: usize,
    backend: StorageBackend,
    clock: Arc<Clock>,
    faults: Arc<FaultInjector>,
}

impl DbService {
    pub(crate) fn new(
        backend: StorageBackend,
        compact_threshold: usize,
        clock: Arc<Clock>,
        faults: Arc<FaultInjector>,
    ) -> Self {
        Self {
            registry: Arc::new(RwLock::new(Registry::new())),
            pending: Mutex::new(None),
            compact_threshold,
            backend,
            clock,
            faults,
        }
    }

    pub(crate) fn open_wal_default(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let (db_state, schema_ops) =
            DbState::with_wal(path, self.compact_threshold, self.clock.clone())?;
        db_state.db.set_wal_fault_injector(self.faults.clone());
        let db_arc = Arc::new(RwLock::new(db_state));
        {
            let mut reg = self
                .registry
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.databases.insert("default".to_string(), db_arc.clone());
            reg.active = Some("default".to_string());
        }
        Self::replay_schema_ops(&db_arc, &schema_ops);
        Ok(())
    }

    pub(crate) fn registry(&self) -> Arc<RwLock<Registry>> {
        self.registry.clone()
    }

    pub(crate) fn active(&self) -> Option<String> {
        self.registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .clone()
    }

    pub(crate) fn is_in_transaction(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub(crate) fn set_wal_fsync_each(&self, on: bool) {
        let reg = self
            .registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for arc in reg.databases.values() {
            arc.write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .db
                .set_wal_fsync_each(on);
        }
    }

    pub(crate) fn set_wal_max_bytes(&self, bytes: u64) {
        let reg = self
            .registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for arc in reg.databases.values() {
            arc.write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .db
                .set_wal_max_bytes(bytes);
        }
    }

    pub(crate) fn flush_wal(&self) -> io::Result<()> {
        let reg = self
            .registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for arc in reg.databases.values() {
            arc.read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .db
                .wal_flush()?;
        }
        Ok(())
    }

    pub(crate) fn apply_lens_op(&self, op: LensOp) -> Result<(), ExecError> {
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(buffer) = pending.as_mut() {
                let active = self
                    .registry
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .active
                    .clone();
                buffer.push((active, op));
                return Ok(());
            }
        }
        let db_arc = self
            .registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_db_arc()?;
        Self::exec_lens(&db_arc, op, false)
    }

    fn exec_lens(
        db_arc: &Arc<RwLock<DbState>>,
        op: LensOp,
        in_replay: bool,
    ) -> Result<(), ExecError> {
        match op {
            LensOp::CreateLens { name, ty, axes } => {
                Self::create_lens(db_arc, &name, ty, &axes, in_replay)
            }
            LensOp::Append { name, taus } => Self::write_layer(db_arc, &name, taus),
            LensOp::AppendNd { name, taus } => Self::append_nd_lens(db_arc, &name, &taus),
            LensOp::CopyCsv { name, path } => Self::copy_lens(db_arc, &name, &path),
            LensOp::Derive { name, expr, range } => {
                Self::derive_lens(db_arc, &name, expr, range, in_replay)
            }
            LensOp::Xderive { name, expr, range } => {
                Self::xderive_lens(db_arc, &name, expr, range, in_replay)
            }
            LensOp::DropLens { name } => Self::drop_lens(db_arc, &name, in_replay),
            LensOp::SetTtl { name, secs } => Self::update_ttl(db_arc, &name, Some(secs), in_replay),
            LensOp::UnsetTtl { name } => Self::update_ttl(db_arc, &name, None, in_replay),
            LensOp::SetCompact { name, threshold } => {
                Self::update_compact(db_arc, &name, Some(threshold), in_replay)
            }
            LensOp::UnsetCompact { name } => Self::update_compact(db_arc, &name, None, in_replay),
        }
    }

    pub(crate) fn start_transaction(&self) -> Result<(), ExecError> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.is_some() {
            return Err(ExecError::TransactionAlreadyActive);
        }
        *pending = Some(Vec::new());
        Ok(())
    }

    pub(crate) fn commit(&self) -> Result<(), ExecError> {
        let entries = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or(ExecError::NoActiveTransaction)?;
        for (db_name, op) in entries {
            let db_arc = {
                let reg = self
                    .registry
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let name = db_name.as_deref().ok_or(ExecError::NoActiveDatabase)?;
                reg.databases
                    .get(name)
                    .cloned()
                    .ok_or_else(|| ExecError::UnknownDatabase(name.into()))?
            };
            Self::exec_lens(&db_arc, op, false)?;
        }
        Ok(())
    }

    pub(crate) fn rollback(&self) -> Result<(), ExecError> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or(ExecError::NoActiveTransaction)?;
        Ok(())
    }

    pub(crate) fn create_database(&self, name: &str) -> Result<(), ExecError> {
        let (db_state, schema_ops) = {
            let reg = self
                .registry
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reg.databases.contains_key(name) {
                return Err(ExecError::DuplicateDatabase(name.into()));
            }
            drop(reg);
            match &self.backend {
                StorageBackend::Memory => (
                    DbState::new(self.compact_threshold, self.clock.clone()),
                    Vec::new(),
                ),
                StorageBackend::Disk {
                    dir,
                    wal_fsync_each,
                    wal_max_bytes,
                } => {
                    let base = dir.join(name);
                    DbState::with_disk(
                        &base,
                        self.compact_threshold,
                        *wal_fsync_each,
                        *wal_max_bytes,
                        self.clock.clone(),
                    )?
                }
            }
        };
        db_state.db.set_wal_fault_injector(self.faults.clone());
        let db_arc = Arc::new(RwLock::new(db_state));
        {
            let mut reg = self
                .registry
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reg.databases.contains_key(name) {
                return Err(ExecError::DuplicateDatabase(name.into()));
            }
            reg.databases.insert(name.into(), db_arc.clone());
            if reg.active.is_none() {
                reg.active = Some(name.into());
            }
        }
        Self::replay_schema_ops(&db_arc, &schema_ops);
        Ok(())
    }

    fn replay_schema_ops(db_arc: &Arc<RwLock<DbState>>, encoded_ops: &[String]) {
        for raw in encoded_ops {
            let Some(op) = SchemaOp::decode(raw) else {
                continue;
            };
            let lens_op = match op {
                SchemaOp::CreateLens { name, ty, axes } => LensOp::CreateLens { name, ty, axes },
                SchemaOp::DeriveLens { name, expr, range } => LensOp::Derive { name, expr, range },
                SchemaOp::XderiveLens { name, expr, range } => {
                    LensOp::Xderive { name, expr, range }
                }
                SchemaOp::DropLens { name } => LensOp::DropLens { name },
                SchemaOp::SetTtl { name, secs } => LensOp::SetTtl { name, secs },
                SchemaOp::UnsetTtl { name } => LensOp::UnsetTtl { name },
                SchemaOp::SetCompact { name, threshold } => LensOp::SetCompact { name, threshold },
                SchemaOp::UnsetCompact { name } => LensOp::UnsetCompact { name },
            };
            drop(Self::exec_lens(db_arc, lens_op, true));
        }
    }

    pub(crate) fn drop_database(&self, name: &str) -> Result<(), ExecError> {
        let mut reg = self
            .registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reg.databases.remove(name).is_none() {
            return Err(ExecError::UnknownDatabase(name.into()));
        }
        if reg.active.as_deref() == Some(name) {
            reg.active = None;
        }
        Ok(())
    }

    pub(crate) fn use_database(&self, name: &str) -> Result<(), ExecError> {
        let mut reg = self
            .registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !reg.databases.contains_key(name) {
            return Err(ExecError::UnknownDatabase(name.into()));
        }
        reg.active = Some(name.into());
        Ok(())
    }

    fn create_lens(
        db_arc: &Arc<RwLock<DbState>>,
        name: &str,
        ty: Type,
        axes: &[String],
        in_replay: bool,
    ) -> Result<(), ExecError> {
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.base_types.contains_key(name) || state.derived.contains_key(name) {
            return Err(ExecError::DuplicateLens(name.into()));
        }
        {
            let mut seen: HashSet<&str> = HashSet::new();
            if axes.iter().any(|a| !seen.insert(a.as_str())) {
                return Err(ExecError::InvalidExpr("axes names must be distinct".into()));
            }
        }
        if !in_replay {
            let ddl = SchemaOp::CreateLens {
                name: name.into(),
                ty,
                axes: axes.to_vec(),
            };
            state.db.append_schema(&ddl.encode())?;
        }
        state.base_types.insert(name.into(), ty);
        if axes.len() > 1 {
            state.axes.insert(name.into(), axes.to_vec());
        }
        Ok(())
    }

    fn write_layer(
        db_arc: &Arc<RwLock<DbState>>,
        name: &str,
        taus: Vec<(Timestamp, Timestamp, Value)>,
    ) -> Result<(), ExecError> {
        if taus.is_empty() {
            return Ok(());
        }
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.xderived.contains_key(name) {
            return Err(ExecError::MaterialisedLens(name.into()));
        }
        let ty = *state
            .base_types
            .get(name)
            .ok_or_else(|| ExecError::UnknownLens(name.into()))?;
        if let Some(axes) = state.axes.get(name) {
            return Err(arity_error(name, axes.len(), 1));
        }
        let mut tau_vec: Vec<Tau<Value>> = Vec::with_capacity(taus.len());
        for (start, end, value) in taus {
            if start >= end {
                return Err(ExecError::InvalidRange);
            }
            if let Some(got) = value.ty()
                && got != ty
            {
                return Err(ExecError::TypeMismatch {
                    lens: name.into(),
                    expected: ty,
                    got: value.type_name().into(),
                });
            }
            tau_vec.push(Tau::new(start, end, value));
        }
        tau_vec.sort_by_key(super::super::model::Tau::start);
        if tau_vec.windows(2).any(|w| match w {
            [a, b] => a.end() > b.start(),
            _ => false,
        }) {
            return Err(ExecError::InvalidRange);
        }
        let id = state.next_layer_id;
        state.next_layer_id = state.next_layer_id.saturating_add(1);
        let layer = Layer::new_sorted_unchecked(id, tau_vec, state.clock.now_ms());
        state.db.append(name, layer)?;
        if !state.xderived.is_empty() {
            let mut visited = HashSet::default();
            rematerialise_dependents(&mut state, name, &mut visited)?;
        }
        Ok(())
    }

    fn append_nd_lens(
        db_arc: &Arc<RwLock<DbState>>,
        name: &str,
        taus: &[(Vec<(Timestamp, Timestamp)>, Value)],
    ) -> Result<(), ExecError> {
        if taus.is_empty() {
            return Ok(());
        }
        let arity = {
            let state = db_arc
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.axes.get(name).map_or(1, Vec::len)
        };
        if arity == 1 {
            let flat: Result<Vec<_>, ExecError> = taus
                .iter()
                .map(|(coords, val)| match coords.as_slice() {
                    [(s, e)] => Ok((*s, *e, val.clone())),
                    _ => Err(arity_error(name, 1, coords.len())),
                })
                .collect();
            return Self::write_layer(db_arc, name, flat?);
        }
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.xderived.contains_key(name) {
            return Err(ExecError::MaterialisedLens(name.into()));
        }
        let ty = *state
            .base_types
            .get(name)
            .ok_or_else(|| ExecError::UnknownLens(name.into()))?;
        let mut tau_vec: Vec<Tau<Value>> = Vec::with_capacity(taus.len());
        for (coords, val) in taus {
            if coords.len() != arity {
                return Err(arity_error(name, arity, coords.len()));
            }
            if let Some(got) = val.ty()
                && got != ty
            {
                return Err(ExecError::TypeMismatch {
                    lens: name.into(),
                    expected: ty,
                    got: val.type_name().into(),
                });
            }
            tau_vec.push(Tau::try_new_nd(coords, val.clone()).ok_or(ExecError::InvalidRange)?);
        }
        let id = state.next_layer_id;
        state.next_layer_id = state.next_layer_id.saturating_add(1);
        let layer = Layer::try_new_nd_at(id, tau_vec, state.clock.now_ms())
            .ok_or(ExecError::InvalidRange)?;
        state.db.append(name, layer)?;
        Ok(())
    }

    fn copy_lens(db_arc: &Arc<RwLock<DbState>>, name: &str, path: &str) -> Result<(), ExecError> {
        let content = fs::read_to_string(path)?;
        let mut taus: Vec<(Timestamp, Timestamp, Value)> = Vec::new();
        for (lineno, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad =
                |what: &str| ExecError::Io(format!("line {}: {what}", lineno.saturating_add(1)));
            let mut parts = line.splitn(3, ',').map(str::trim);
            let (Some(s), Some(e), Some(v)) = (parts.next(), parts.next(), parts.next()) else {
                return Err(bad("expected start,end,value"));
            };
            let start: Timestamp = s
                .parse()
                .map_err(|_| bad(&format!("invalid start {s:?}")))?;
            let end: Timestamp = e.parse().map_err(|_| bad(&format!("invalid end {e:?}")))?;
            let value =
                parse_csv_value(v).ok_or_else(|| bad(&format!("cannot parse value {v:?}")))?;
            taus.push((start, end, value));
        }
        Self::write_layer(db_arc, name, taus)
    }

    fn derive_lens(
        db_arc: &Arc<RwLock<DbState>>,
        name: &str,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
        in_replay: bool,
    ) -> Result<(), ExecError> {
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.base_types.contains_key(name) || state.derived.contains_key(name) {
            return Err(ExecError::DuplicateLens(name.into()));
        }
        let mut visited = HashSet::default();
        if would_cycle(&state.derived, name, &expr, &mut visited) {
            return Err(ExecError::CycleDetected(name.into()));
        }
        for dep in collect_deps(&state, &expr) {
            ensure_single_axis(&state, &dep, "derive")?;
        }
        if !in_replay {
            let op = SchemaOp::DeriveLens {
                name: name.into(),
                expr: expr.clone(),
                range,
            };
            state.db.append_schema(&op.encode())?;
        }
        state.derived.insert(name.into(), expr);
        if let Some(r) = range {
            state.derived_ranges.insert(name.into(), r);
        }
        Ok(())
    }

    fn xderive_lens(
        db_arc: &Arc<RwLock<DbState>>,
        name: &str,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
        in_replay: bool,
    ) -> Result<(), ExecError> {
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if in_replay {
            let deps = collect_deps(&state, &expr);
            state
                .xderived
                .insert(name.into(), XderiveDef { expr, range, deps });
            return Ok(());
        }

        if state.base_types.contains_key(name)
            || state.derived.contains_key(name)
            || state.xderived.contains_key(name)
        {
            return Err(ExecError::DuplicateLens(name.into()));
        }
        let mut visited = HashSet::default();
        if would_cycle(&state.derived, name, &expr, &mut visited) {
            return Err(ExecError::CycleDetected(name.into()));
        }
        for dep in collect_deps(&state, &expr) {
            ensure_single_axis(&state, &dep, "xderive")?;
        }

        let taus = materialise_expr(&state, &expr, range)?;
        let ty = infer_type(&taus).unwrap_or(Type::Int);
        let deps = collect_deps(&state, &expr);

        let create_op = SchemaOp::CreateLens {
            name: name.into(),
            ty,
            axes: vec![],
        };
        state.db.append_schema(&create_op.encode())?;
        let xderive_op = SchemaOp::XderiveLens {
            name: name.into(),
            expr: expr.clone(),
            range,
        };
        state.db.append_schema(&xderive_op.encode())?;

        state.base_types.insert(name.into(), ty);
        state
            .xderived
            .insert(name.into(), XderiveDef { expr, range, deps });
        append_materialised_layer(&mut state, name, taus)?;
        Ok(())
    }

    fn update_ttl(
        db_arc: &Arc<RwLock<DbState>>,
        name: &str,
        secs: Option<i64>,
        in_replay: bool,
    ) -> Result<(), ExecError> {
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_lens_exists(&state, name)?;
        ensure_single_axis(&state, name, "ttl")?;
        let op = if let Some(s) = secs {
            state.ttl_secs.insert(name.into(), s);
            SchemaOp::SetTtl {
                name: name.into(),
                secs: s,
            }
        } else {
            state.ttl_secs.remove(name);
            SchemaOp::UnsetTtl { name: name.into() }
        };
        if !in_replay {
            state.db.append_schema(&op.encode())?;
        }
        Ok(())
    }

    fn update_compact(
        db_arc: &Arc<RwLock<DbState>>,
        name: &str,
        threshold: Option<usize>,
        in_replay: bool,
    ) -> Result<(), ExecError> {
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_lens_exists(&state, name)?;
        let op = if let Some(n) = threshold {
            state.db.set_lens_compact_threshold(name, Some(n))?;
            state.compact_overrides.insert(name.into(), n);
            SchemaOp::SetCompact {
                name: name.into(),
                threshold: n,
            }
        } else {
            state.db.set_lens_compact_threshold(name, None)?;
            state.compact_overrides.remove(name);
            SchemaOp::UnsetCompact { name: name.into() }
        };
        if !in_replay {
            state.db.append_schema(&op.encode())?;
        }
        Ok(())
    }

    fn drop_lens(
        db_arc: &Arc<RwLock<DbState>>,
        name: &str,
        in_replay: bool,
    ) -> Result<(), ExecError> {
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let in_types = state.base_types.remove(name).is_some();
        let in_derived = state.derived.remove(name).is_some();
        state.derived_ranges.remove(name);
        state.axes.remove(name);
        state.compact_overrides.remove(name);
        let was_materialised = state.xderived.remove(name).is_some();
        if in_types || in_derived || was_materialised {
            if !in_replay {
                state.db.drop_lens(name);
                let op = SchemaOp::DropLens { name: name.into() };
                state.db.append_schema(&op.encode())?;
            }
            Ok(())
        } else {
            Err(ExecError::UnknownLens(name.into()))
        }
    }

    pub(crate) fn backup_database(&self, name: &str, path: &Path) -> Result<(), ExecError> {
        let db_arc = {
            let reg = self
                .registry
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.databases
                .get(name)
                .cloned()
                .ok_or_else(|| ExecError::UnknownDatabase(name.into()))?
        };
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut schema_ops: Vec<String> = Vec::new();
        for (lens_name, &lens_type) in &state.base_types {
            let axes = state.axes.get(lens_name).cloned().unwrap_or_default();
            schema_ops.push(
                SchemaOp::CreateLens {
                    name: lens_name.clone(),
                    ty: lens_type,
                    axes,
                }
                .encode(),
            );
        }
        for (lens_name, expr) in &state.derived {
            schema_ops.push(
                SchemaOp::DeriveLens {
                    name: lens_name.clone(),
                    expr: expr.clone(),
                    range: state.derived_ranges.get(lens_name).copied(),
                }
                .encode(),
            );
        }
        for (lens_name, def) in &state.xderived {
            schema_ops.push(
                SchemaOp::XderiveLens {
                    name: lens_name.clone(),
                    expr: def.expr.clone(),
                    range: def.range,
                }
                .encode(),
            );
        }
        for (lens_name, &secs) in &state.ttl_secs {
            schema_ops.push(
                SchemaOp::SetTtl {
                    name: lens_name.clone(),
                    secs,
                }
                .encode(),
            );
        }
        for (lens_name, &threshold) in &state.compact_overrides {
            schema_ops.push(
                SchemaOp::SetCompact {
                    name: lens_name.clone(),
                    threshold,
                }
                .encode(),
            );
        }

        if path.exists() {
            fs::remove_file(path)?;
        }

        let mut wal = Wal::open(path)?;
        for op in &schema_ops {
            wal.append_schema(op)?;
        }
        for (lens_name, layers) in &state.db.export_layers() {
            for layer in layers {
                wal.append(&WalEntry::from_layer(lens_name, layer))?;
            }
        }
        wal.sync()?;
        Ok(())
    }

    pub(crate) fn restore_database(&self, name: &str, path: &Path) -> Result<(), ExecError> {
        {
            let reg = self
                .registry
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reg.databases.contains_key(name) {
                return Err(ExecError::DuplicateDatabase(name.into()));
            }
        }
        if !path.exists() {
            return Err(ExecError::Io(format!(
                "backup file not found: {}",
                path.display()
            )));
        }

        let wal = Wal::open(path)?;
        let mut store = InMemory::<Value>::with_threshold(self.compact_threshold);
        wal.replay(&mut store)?;
        let schema_ops = wal.replay_schemas()?;

        let db_arc = Arc::new(RwLock::new(DbState::from_db(
            Database::new(store),
            self.clock.clone(),
        )));
        {
            let mut reg = self
                .registry
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reg.databases.contains_key(name) {
                return Err(ExecError::DuplicateDatabase(name.into()));
            }
            reg.databases.insert(name.into(), db_arc.clone());
            if reg.active.is_none() {
                reg.active = Some(name.into());
            }
        }
        Self::replay_schema_ops(&db_arc, &schema_ops);
        Ok(())
    }
}

fn infer_type(taus: &[(Timestamp, Timestamp, Value)]) -> Option<Type> {
    taus.iter().find_map(|(_, _, v)| v.ty())
}

fn collect_deps(state: &DbState, expr: &Expr) -> Vec<String> {
    let mut out = Vec::new();
    collect_deps_into(state, expr, &mut out);
    out.sort();
    out.dedup();
    out
}

fn collect_deps_into(state: &DbState, expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Lit(_) => {}
        Expr::Ident(name) | Expr::Agg { lens: name, .. } => {
            if state.base_types.contains_key(name) {
                out.push(name.clone());
            } else if let Some(inner) = state.derived.get(name) {
                let inner = inner.clone();
                collect_deps_into(state, &inner, out);
            } else {
                out.push(name.clone());
            }
        }
        Expr::Unary { expr, .. } => collect_deps_into(state, expr, out),
        Expr::Binary { lhs, rhs, .. } => {
            collect_deps_into(state, lhs, out);
            collect_deps_into(state, rhs, out);
        }
    }
}

fn append_materialised_layer(
    state: &mut DbState,
    name: &str,
    taus: Vec<(Timestamp, Timestamp, Value)>,
) -> Result<(), ExecError> {
    if taus.is_empty() {
        return Ok(());
    }
    let mut tau_vec: Vec<Tau<Value>> = taus
        .into_iter()
        .map(|(s, e, v)| Tau::new(s, e, v))
        .collect();
    tau_vec.sort_by_key(super::super::model::Tau::start);
    let id = state.next_layer_id;
    state.next_layer_id = state.next_layer_id.saturating_add(1);
    let layer = Layer::new_sorted_unchecked(id, tau_vec, state.clock.now_ms());
    state.db.append(name, layer)?;
    Ok(())
}

fn rematerialise_dependents(
    state: &mut DbState,
    changed: &str,
    visited: &mut HashSet<String>,
) -> Result<(), ExecError> {
    let targets: Vec<String> = state
        .xderived
        .iter()
        .filter(|(mname, def)| def.deps.iter().any(|d| d == changed) && !visited.contains(*mname))
        .map(|(mname, _)| mname.clone())
        .collect();
    for m in targets {
        if !visited.insert(m.clone()) {
            continue;
        }
        let Some(def) = state.xderived.get(&m).cloned() else {
            continue;
        };
        let taus = materialise_expr(state, &def.expr, def.range)?;
        append_materialised_layer(state, &m, taus)?;
        rematerialise_dependents(state, &m, visited)?;
    }
    Ok(())
}
