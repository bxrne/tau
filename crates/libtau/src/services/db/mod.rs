//! Database service: mutations, schema management, transactions, and
//! backup/restore over the shared database registry.
//!
//! # Write contract
//!
//! Every mutation is WAL-first: a schema or data line is appended to the WAL
//! before any in-memory or store state changes, so a failed WAL write leaves
//! memory and disk consistent (`Err` implies nothing was written). Writes
//! that trigger dependent materialisations (`write_layer` with materialised
//! dependents) preflight the whole dependent recomputation against a scratch
//! copy of the state before writing anything: an evaluation error rejects
//! the write with the source lens and the WAL untouched. The only residual
//! partial-write path is a WAL I/O failure part-way through a multi-layer
//! write or a committed transaction; the latter surfaces explicitly as
//! [`ExecError::CommitIncomplete`].
//!
//! `commit` is two-phase: every buffered operation is validated against the
//! overlaid state first (nothing applied on a validation error), then the
//! validated operations are applied in order.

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
use crate::schema::{SchemaOp, ensure_expr_depth, parse_csv_value};
use crate::services::query::eval::{materialise_expr, would_cycle};
use crate::services::store::{
    FaultInjector, InMemory, Sstable, Store,
    wal::{Wal, WalEntry, WalRefresh},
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
    /// A lens or database name is empty, too long, or contains a character
    /// that is dangerous for the wire format or filesystem.
    InvalidName(String),
    /// A commit failed mid-sequence after earlier buffered operations were
    /// already applied. The engine is left with those operations in effect.
    CommitIncomplete(String),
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
            Self::InvalidName(msg) => write!(f, "invalid name: {msg}"),
            Self::CommitIncomplete(msg) => write!(
                f,
                "commit incomplete: {msg}; operations before the failing one were already applied"
            ),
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
    /// Schema ops replayed from the WAL but not yet applied to the maps
    /// above. `None` means fully replayed. Data reads serve from the
    /// WAL-tailed store while this is `Some`. Writes and schema-dependent
    /// reads replay it first. See `ensure_schemas_replayed`.
    pub(crate) pending_schemas: Option<Vec<String>>,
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
            pending_schemas: None,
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
        {
            let _guard = wal.lock_exclusive()?;
            let (offset, _) = wal.replay_range(&mut store, 0)?;
            wal.set_accounted(offset)?;
        }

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

    #[cfg(feature = "signing")]
    fn with_wal_signed(
        path: impl AsRef<Path>,
        key: crate::signing::HybridSigningKey,
        compact_threshold: usize,
        clock: Arc<Clock>,
    ) -> io::Result<(Self, Vec<String>)> {
        let store = InMemory::<Value>::with_threshold(compact_threshold);
        let db = Database::open_signed(store, path, key)?;
        let schema_ops = db.schema_stmts()?;
        Ok((Self::from_db(db, clock), schema_ops))
    }

    #[cfg(feature = "signing")]
    fn with_wal_verifying(
        path: impl AsRef<Path>,
        compact_threshold: usize,
        clock: Arc<Clock>,
    ) -> io::Result<(Self, Vec<String>)> {
        let store = InMemory::<Value>::with_threshold(compact_threshold);
        let db = Database::open_verifying(store, path)?;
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

/// Longest accepted lens or database name, in characters.
const MAX_NAME_LEN: usize = 128;

/// Reject lens names that are empty, over-long, or contain whitespace,
/// control characters, ':' or '%'. Those characters break the WAL's
/// newline-framed, space/colon-separated wire format.
pub(crate) fn validate_lens_name(name: &str) -> Result<(), ExecError> {
    validate_name(name, "lens")
}

/// Database names get the lens rules plus path-safety: the name is joined raw
/// onto the data directory, so path separators and '.'/'..' components are
/// rejected outright.
fn validate_database_name(name: &str) -> Result<(), ExecError> {
    validate_name(name, "database")?;
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(ExecError::InvalidName(format!(
            "database name {name:?} must not be a path or contain path separators"
        )));
    }
    Ok(())
}

fn validate_name(name: &str, kind: &str) -> Result<(), ExecError> {
    if name.is_empty() {
        return Err(ExecError::InvalidName(format!(
            "{kind} name must not be empty"
        )));
    }
    if name.chars().count() > MAX_NAME_LEN {
        return Err(ExecError::InvalidName(format!(
            "{kind} name exceeds {MAX_NAME_LEN} characters"
        )));
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == ':' || c == '%')
    {
        return Err(ExecError::InvalidName(format!(
            "{kind} name must not contain whitespace, control characters, ':' or '%'"
        )));
    }
    Ok(())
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

/// A lens a buffered transaction op creates, tracked so later buffered ops
/// can be validated against the state the transaction would leave.
#[derive(Clone)]
enum TxnCreatedLens {
    Base { ty: Type, axes: Vec<String> },
    Derived(Expr),
    Xderived(Expr),
}

/// The create/drop effects of the earlier buffered ops of one transaction,
/// overlaid on the durable state during commit validation.
#[derive(Default)]
struct TxnOverlay {
    created: HashMap<String, TxnCreatedLens>,
    dropped: HashSet<String>,
}

impl TxnOverlay {
    fn lens_exists(&self, state: &DbState, name: &str) -> bool {
        if self.dropped.contains(name) {
            return false;
        }
        if self.created.contains_key(name) {
            return true;
        }
        state.base_types.contains_key(name)
            || state.derived.contains_key(name)
            || state.xderived.contains_key(name)
    }

    fn base_type(&self, state: &DbState, name: &str) -> Option<Type> {
        if self.dropped.contains(name) {
            return None;
        }
        match self.created.get(name) {
            Some(TxnCreatedLens::Base { ty, .. }) => Some(*ty),
            Some(TxnCreatedLens::Derived(_) | TxnCreatedLens::Xderived(_)) => None,
            None => state.base_types.get(name).copied(),
        }
    }

    fn is_materialised(&self, state: &DbState, name: &str) -> bool {
        if self.dropped.contains(name) {
            return false;
        }
        if matches!(self.created.get(name), Some(TxnCreatedLens::Xderived(_))) {
            return true;
        }
        state.xderived.contains_key(name)
    }

    /// Axis count for a base lens: `None` means single-axis (the durable
    /// state records an `axes` entry only for multi-axis lenses).
    fn axes_len(&self, state: &DbState, name: &str) -> Option<usize> {
        match self.created.get(name) {
            Some(TxnCreatedLens::Base { axes, .. }) => {
                if axes.is_empty() {
                    None
                } else {
                    Some(axes.len())
                }
            }
            _ if self.dropped.contains(name) => None,
            _ => state.axes.get(name).map(Vec::len),
        }
    }

    /// The derived-map view a later buffered derive must be cycle-checked
    /// against: the durable map plus lenses this transaction derived.
    fn combined_derived(&self, state: &DbState) -> HashMap<String, Expr> {
        let mut out: HashMap<String, Expr> = state
            .derived
            .iter()
            .filter(|(k, _)| !self.dropped.contains(k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (k, created) in &self.created {
            match created {
                TxnCreatedLens::Derived(e) | TxnCreatedLens::Xderived(e) => {
                    out.insert(k.clone(), e.clone());
                }
                TxnCreatedLens::Base { .. } => {}
            }
        }
        out
    }
}

/// Validate one buffered op against `state` overlaid with the transaction's
/// earlier ops, recording the op's create/drop effect in `ov`. Pure: no
/// mutation of `state`.
fn validate_lens_op(state: &DbState, ov: &mut TxnOverlay, op: &LensOp) -> Result<(), ExecError> {
    match op {
        LensOp::CreateLens { name, ty, axes } => {
            validate_lens_name(name)?;
            if ov.lens_exists(state, name) {
                return Err(ExecError::DuplicateLens(name.into()));
            }
            {
                let mut seen: HashSet<&str> = HashSet::new();
                if axes.iter().any(|a| !seen.insert(a.as_str())) {
                    return Err(ExecError::InvalidExpr("axes names must be distinct".into()));
                }
            }
            ov.created.insert(
                name.into(),
                TxnCreatedLens::Base {
                    ty: *ty,
                    axes: axes.clone(),
                },
            );
        }
        LensOp::Append { name, taus } => {
            validate_append(state, ov, name, taus)?;
        }
        LensOp::AppendNd { name, taus } => {
            validate_append_nd(state, ov, name, taus)?;
        }
        LensOp::CopyCsv { name, path } => {
            let taus = read_csv_taus(path)?;
            validate_append(state, ov, name, &taus)?;
        }
        LensOp::Derive { name, expr, .. } => {
            validate_lens_name(name)?;
            if let Err(msg) = ensure_expr_depth(expr) {
                return Err(ExecError::InvalidExpr(msg));
            }
            if ov.lens_exists(state, name) {
                return Err(ExecError::DuplicateLens(name.into()));
            }
            let derived = ov.combined_derived(state);
            let mut visited = HashSet::default();
            if would_cycle(&derived, name, expr, &mut visited) {
                return Err(ExecError::CycleDetected(name.into()));
            }
            for dep in collect_deps(state, expr) {
                ensure_single_axis(state, &dep, "derive")?;
            }
            ov.created
                .insert(name.into(), TxnCreatedLens::Derived(expr.clone()));
        }
        LensOp::Xderive { name, expr, range } => {
            validate_lens_name(name)?;
            if let Err(msg) = ensure_expr_depth(expr) {
                return Err(ExecError::InvalidExpr(msg));
            }
            if ov.lens_exists(state, name) {
                return Err(ExecError::DuplicateLens(name.into()));
            }
            let derived = ov.combined_derived(state);
            let mut visited = HashSet::default();
            if would_cycle(&derived, name, expr, &mut visited) {
                return Err(ExecError::CycleDetected(name.into()));
            }
            for dep in collect_deps(state, expr) {
                ensure_single_axis(state, &dep, "xderive")?;
            }
            // Best effort: the same materialisation the apply phase runs.
            materialise_expr(state, expr, *range)?;
            ov.created
                .insert(name.into(), TxnCreatedLens::Xderived(expr.clone()));
        }
        LensOp::DropLens { name } => {
            if !ov.lens_exists(state, name) {
                return Err(ExecError::UnknownLens(name.into()));
            }
            ov.dropped.insert(name.clone());
            ov.created.remove(name);
        }
        LensOp::SetTtl { name, .. }
        | LensOp::UnsetTtl { name }
        | LensOp::SetCompact { name, .. }
        | LensOp::UnsetCompact { name } => {
            if !ov.lens_exists(state, name) {
                return Err(ExecError::UnknownLens(name.into()));
            }
        }
    }
    Ok(())
}

fn validate_append(
    state: &DbState,
    ov: &TxnOverlay,
    name: &str,
    taus: &[(Timestamp, Timestamp, Value)],
) -> Result<(), ExecError> {
    if taus.is_empty() {
        return Ok(());
    }
    if ov.is_materialised(state, name) {
        return Err(ExecError::MaterialisedLens(name.into()));
    }
    let ty = ov
        .base_type(state, name)
        .ok_or_else(|| ExecError::UnknownLens(name.into()))?;
    if let Some(n) = ov.axes_len(state, name) {
        return Err(arity_error(name, n, 1));
    }
    let owned: Vec<(Timestamp, Timestamp, Value)> = taus.to_vec();
    build_1d_taus(name, ty, owned)?;
    Ok(())
}

fn validate_append_nd(
    state: &DbState,
    ov: &TxnOverlay,
    name: &str,
    taus: &[(Vec<(Timestamp, Timestamp)>, Value)],
) -> Result<(), ExecError> {
    if taus.is_empty() {
        return Ok(());
    }
    if ov.is_materialised(state, name) {
        return Err(ExecError::MaterialisedLens(name.into()));
    }
    let ty = ov
        .base_type(state, name)
        .ok_or_else(|| ExecError::UnknownLens(name.into()))?;
    let arity = ov.axes_len(state, name).unwrap_or(1);
    if arity == 1 {
        let flat: Result<Vec<_>, ExecError> = taus
            .iter()
            .map(|(coords, val)| match coords.as_slice() {
                [(s, e)] => Ok((*s, *e, val.clone())),
                _ => Err(arity_error(name, 1, coords.len())),
            })
            .collect();
        return validate_append(state, ov, name, &flat?);
    }
    let tau_vec = build_nd_taus(name, arity, ty, taus)?;
    if Layer::try_new_nd_at(0, tau_vec, 0).is_none() {
        return Err(ExecError::InvalidRange);
    }
    Ok(())
}

fn sync_next_layer_id(state: &mut DbState) {
    state.next_layer_id = state.db.max_layer_id().saturating_add(1);
}

/// Replay WAL changes written by another engine sharing this file.
/// Fast path: no fingerprint change and no parked schema texts.
pub(crate) fn refresh_db_arc(db_arc: &Arc<RwLock<DbState>>) -> Result<(), ExecError> {
    {
        let state = db_arc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.db.wal_changed() && !state.db.has_pending_schemas() {
            return Ok(());
        }
    }
    let outcome = {
        let state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.db.refresh_external()?
    };
    // Park schema ops instead of replaying them. The store already holds
    // the WAL data, so reads can serve from it right away. Writes and
    // schema-dependent reads replay the parked ops through
    // `ensure_schemas_replayed`.
    {
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match outcome {
            WalRefresh::Unchanged => {}
            WalRefresh::Appended(schemas) => match state.pending_schemas.as_mut() {
                Some(parked) => parked.extend(schemas),
                None => state.pending_schemas = Some(schemas),
            },
            WalRefresh::Rebuilt(schemas) => {
                // A rebuilt file carries the full schema history.
                state.pending_schemas = Some(schemas);
            }
        }
        sync_next_layer_id(&mut state);
    }
    Ok(())
}

/// Replay parked schema ops into the schema maps, if any. No-op when the
/// WAL schemas are already applied.
pub(crate) fn ensure_schemas_replayed(db_arc: &Arc<RwLock<DbState>>) {
    let ops = {
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_schemas.take()
    };
    let Some(ops) = ops else {
        return;
    };
    if !ops.is_empty() {
        DbService::replay_schema_ops(db_arc, &ops);
    }
    let mut state = db_arc
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sync_next_layer_id(&mut state);
}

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
        Self::defer_schema_ops(&db_arc, schema_ops);
        Ok(())
    }

    #[cfg(feature = "signing")]
    pub(crate) fn open_wal_signed_default(
        &self,
        path: impl AsRef<Path>,
        key: crate::signing::HybridSigningKey,
    ) -> io::Result<()> {
        let (db_state, schema_ops) =
            DbState::with_wal_signed(path, key, self.compact_threshold, self.clock.clone())?;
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
        Self::defer_schema_ops(&db_arc, schema_ops);
        Ok(())
    }

    #[cfg(feature = "signing")]
    pub(crate) fn open_wal_verifying_default(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let (db_state, schema_ops) =
            DbState::with_wal_verifying(path, self.compact_threshold, self.clock.clone())?;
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
        Self::defer_schema_ops(&db_arc, schema_ops);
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
        if !in_replay {
            refresh_db_arc(db_arc)?;
            ensure_schemas_replayed(db_arc);
        }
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
        let total = entries.len();
        // Phase 1: resolve every entry and validate each buffered op against
        // the current state with the earlier buffered ops overlaid. Nothing
        // is applied, so a validation error leaves every database untouched.
        let mut db_arcs: Vec<Arc<RwLock<DbState>>> = Vec::with_capacity(total);
        let mut overlays: HashMap<Option<String>, TxnOverlay> = HashMap::default();
        for (db_name, op) in &entries {
            let db_arc = self.resolve_db_arc(db_name.as_deref())?;
            ensure_schemas_replayed(&db_arc);
            let overlay = overlays.entry(db_name.clone()).or_default();
            let state = db_arc
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            validate_lens_op(&state, overlay, op)?;
            drop(state);
            db_arcs.push(db_arc);
        }
        // Phase 2: apply the validated ops in order. After validation only
        // I/O (or a concurrent mutation between the phases) can fail; if ops
        // before the failing one were applied, report that explicitly.
        let mut applied: usize = 0;
        for (db_arc, (_, op)) in db_arcs.into_iter().zip(entries) {
            if let Err(e) = Self::exec_lens(&db_arc, op, false) {
                if applied == 0 {
                    return Err(e);
                }
                return Err(ExecError::CommitIncomplete(format!(
                    "operation {} of {total} failed: {e}",
                    applied.saturating_add(1)
                )));
            }
            applied = applied.saturating_add(1);
        }
        Ok(())
    }

    fn resolve_db_arc(&self, db_name: Option<&str>) -> Result<Arc<RwLock<DbState>>, ExecError> {
        let reg = self
            .registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let name = db_name.ok_or(ExecError::NoActiveDatabase)?;
        reg.databases
            .get(name)
            .cloned()
            .ok_or_else(|| ExecError::UnknownDatabase(name.into()))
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
        validate_database_name(name)?;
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
        Self::defer_schema_ops(&db_arc, schema_ops);
        Ok(())
    }

    /// Park WAL schema ops for lazy replay. The store already holds the
    /// WAL data. `ensure_schemas_replayed` applies them on first write
    /// or schema-dependent read.
    fn defer_schema_ops(db_arc: &Arc<RwLock<DbState>>, ops: Vec<String>) {
        if ops.is_empty() {
            return;
        }
        let mut state = db_arc
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_schemas = Some(ops);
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
        // Validation guards new persistence; replay keeps historical names
        // working even if they predate the validation rules.
        if !in_replay {
            validate_lens_name(name)?;
        }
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
        let tau_vec = build_1d_taus(name, ty, taus)?;
        let id = state.next_layer_id;
        let layer = Layer::new_sorted_unchecked(id, tau_vec, state.clock.now_ms());
        // All-or-nothing: when materialised lenses depend on this one, run the
        // full dependent rematerialisation against a scratch copy of the state
        // (store + schema maps) that already includes this layer, before any
        // write. An evaluation error then leaves the source lens and the WAL
        // untouched.
        if !state.xderived.is_empty() {
            preflight_rematerialise(&state, name, &layer)?;
        }
        state.next_layer_id = state.next_layer_id.saturating_add(1);
        state.db.append(name, layer)?;
        sync_next_layer_id(&mut state);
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
        let tau_vec = build_nd_taus(name, arity, ty, taus)?;
        let id = state.next_layer_id;
        state.next_layer_id = state.next_layer_id.saturating_add(1);
        let layer = Layer::try_new_nd_at(id, tau_vec, state.clock.now_ms())
            .ok_or(ExecError::InvalidRange)?;
        state.db.append(name, layer)?;
        sync_next_layer_id(&mut state);
        Ok(())
    }

    fn copy_lens(db_arc: &Arc<RwLock<DbState>>, name: &str, path: &str) -> Result<(), ExecError> {
        let taus = read_csv_taus(path)?;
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
        if !in_replay {
            validate_lens_name(name)?;
            if let Err(msg) = ensure_expr_depth(&expr) {
                return Err(ExecError::InvalidExpr(msg));
            }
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
        validate_lens_name(name)?;
        if let Err(msg) = ensure_expr_depth(&expr) {
            return Err(ExecError::InvalidExpr(msg));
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
        // TTL is keyed to the axis-0 (valid time) coordinate, so it applies
        // to ND lenses exactly as it applies to 1-D lenses.
        // WAL first: a failed schema append must leave memory unchanged.
        let op = secs.map_or_else(
            || SchemaOp::UnsetTtl { name: name.into() },
            |s| SchemaOp::SetTtl {
                name: name.into(),
                secs: s,
            },
        );
        if !in_replay {
            state.db.append_schema(&op.encode())?;
        }
        if let Some(s) = secs {
            state.ttl_secs.insert(name.into(), s);
        } else {
            state.ttl_secs.remove(name);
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
        // WAL first: a failed schema append must leave memory (and the store's
        // compaction override) unchanged.
        let op = threshold.map_or_else(
            || SchemaOp::UnsetCompact { name: name.into() },
            |n| SchemaOp::SetCompact {
                name: name.into(),
                threshold: n,
            },
        );
        if !in_replay {
            state.db.append_schema(&op.encode())?;
        }
        if let Some(n) = threshold {
            state.db.set_lens_compact_threshold(name, Some(n))?;
            state.compact_overrides.insert(name.into(), n);
        } else {
            state.db.set_lens_compact_threshold(name, None)?;
            state.compact_overrides.remove(name);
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
        // Membership first: an unknown lens must leave state untouched.
        let known = state.base_types.contains_key(name)
            || state.derived.contains_key(name)
            || state.xderived.contains_key(name);
        if !known {
            return Err(ExecError::UnknownLens(name.into()));
        }
        // WAL first: persist the DROP before removing any state or store
        // data, so a failed append leaves memory and disk consistent.
        if !in_replay {
            let op = SchemaOp::DropLens { name: name.into() };
            state.db.append_schema(&op.encode())?;
            state.db.drop_lens(name);
        }
        state.base_types.remove(name);
        state.derived.remove(name);
        state.derived_ranges.remove(name);
        state.axes.remove(name);
        state.compact_overrides.remove(name);
        state.xderived.remove(name);
        Ok(())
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
        refresh_db_arc(&db_arc)?;
        ensure_schemas_replayed(&db_arc);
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

        #[cfg(feature = "signing")]
        let mut wal = match state.db.wal_signer_key() {
            Some(key) => Wal::open_signed(path, (*key).clone())?,
            None => Wal::open(path)?,
        };
        #[cfg(not(feature = "signing"))]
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

        #[cfg(feature = "signing")]
        let wal = if crate::services::store::wal::wal_file_is_signed(path)? {
            Wal::open_verifying(path)?
        } else {
            Wal::open(path)?
        };
        #[cfg(not(feature = "signing"))]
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
        Self::defer_schema_ops(&db_arc, schema_ops);
        Ok(())
    }
}

fn infer_type(taus: &[(Timestamp, Timestamp, Value)]) -> Option<Type> {
    taus.iter().find_map(|(_, _, v)| v.ty())
}

/// Pure validation + construction of a 1-D tau batch: every interval must be
/// non-degenerate, every value must match the declared type, and the sorted
/// batch must not overlap. Shared by the write path and commit validation.
fn build_1d_taus(
    name: &str,
    ty: Type,
    taus: Vec<(Timestamp, Timestamp, Value)>,
) -> Result<Vec<Tau<Value>>, ExecError> {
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
    Ok(tau_vec)
}

/// Pure validation + construction of an N-D tau batch: one coordinate pair
/// per axis, every value matching the declared type, non-degenerate
/// intervals. Overlap is checked later by [`Layer::try_new_nd_at`].
fn build_nd_taus(
    name: &str,
    arity: usize,
    ty: Type,
    taus: &[(Vec<(Timestamp, Timestamp)>, Value)],
) -> Result<Vec<Tau<Value>>, ExecError> {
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
    Ok(tau_vec)
}

/// Read and parse a CSV file into `(start, end, value)` taus. Shared by the
/// write path and commit validation.
fn read_csv_taus(path: &str) -> Result<Vec<(Timestamp, Timestamp, Value)>, ExecError> {
    let content = fs::read_to_string(path)?;
    let mut taus: Vec<(Timestamp, Timestamp, Value)> = Vec::new();
    for (lineno, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = |what: &str| ExecError::Io(format!("line {}: {what}", lineno.saturating_add(1)));
        let mut parts = line.splitn(3, ',').map(str::trim);
        let (Some(s), Some(e), Some(v)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(bad("expected start,end,value"));
        };
        let start: Timestamp = s
            .parse()
            .map_err(|_| bad(&format!("invalid start {s:?}")))?;
        let end: Timestamp = e.parse().map_err(|_| bad(&format!("invalid end {e:?}")))?;
        let value = parse_csv_value(v).ok_or_else(|| bad(&format!("cannot parse value {v:?}")))?;
        taus.push((start, end, value));
    }
    Ok(taus)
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
    sync_next_layer_id(state);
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

/// Dry-run of the rematerialisation a write of `layer` to `name` would
/// trigger: replays the full dependent traversal against a scratch database
/// seeded with the current layers plus the pending source layer. Pure with
/// respect to the real state: an `Err` means the real write would fail, so
/// the caller must not write anything.
///
/// The scratch copy shares the real clock (TTL cutoffs behave identically)
/// but its own store, so appends during the dry run are discarded. Only a
/// clock tick between the dry run and the real run can make the real run
/// fail after this returned `Ok`; that residual is surfaced as an error from
/// the real run.
fn preflight_rematerialise(
    state: &DbState,
    name: &str,
    layer: &Layer<Value>,
) -> Result<(), ExecError> {
    let mut scratch = InMemory::<Value>::with_threshold(usize::MAX);
    for (lens_name, layers) in state.db.export_layers() {
        for l in layers {
            scratch.append(&lens_name, l)?;
        }
    }
    scratch.append(name, layer.clone())?;
    let mut scratch_state = DbState {
        db: Database::new(scratch),
        base_types: state.base_types.clone(),
        next_layer_id: state.next_layer_id,
        derived: state.derived.clone(),
        derived_ranges: state.derived_ranges.clone(),
        xderived: state.xderived.clone(),
        ttl_secs: state.ttl_secs.clone(),
        axes: state.axes.clone(),
        compact_overrides: state.compact_overrides.clone(),
        clock: state.clock.clone(),
        pending_schemas: state.pending_schemas.clone(),
    };
    let mut visited = HashSet::default();
    rematerialise_dependents(&mut scratch_state, name, &mut visited)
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
    use crate::clock::Clock;
    use crate::expr::{Type, UnOp};
    use crate::services::store::COMPACT_THRESHOLD;

    fn service_with_wal(dir: &std::path::Path) -> (DbService, Arc<FaultInjector>) {
        let clock = Arc::new(Clock::system());
        let faults = Arc::new(FaultInjector::new());
        let svc = DbService::new(
            StorageBackend::Memory,
            COMPACT_THRESHOLD,
            clock,
            faults.clone(),
        );
        svc.open_wal_default(dir.join("t.wal")).unwrap();
        (svc, faults)
    }

    fn active_state(svc: &DbService) -> Arc<RwLock<DbState>> {
        svc.registry()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_db_arc()
            .unwrap()
    }

    fn int_lens(name: &str) -> LensOp {
        LensOp::CreateLens {
            name: name.into(),
            ty: Type::Int,
            axes: vec![],
        }
    }

    #[test]
    fn create_lens_rejects_invalid_names() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _) = service_with_wal(dir.path());
        for bad in [
            "",
            "has space",
            "tab\there",
            "colon:x",
            "pct%x",
            "nl\nx",
            "cr\rx",
            "bell\u{7}x",
        ] {
            let err = svc.apply_lens_op(int_lens(bad)).unwrap_err();
            assert!(
                matches!(err, ExecError::InvalidName(_)),
                "{bad:?} should be rejected, got {err:?}"
            );
        }
        // Nothing was persisted: the schema stays empty.
        assert!(active_state(&svc).read().unwrap().base_types.is_empty());
    }

    #[test]
    fn create_lens_rejects_over_long_names_but_accepts_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _) = service_with_wal(dir.path());
        let too_long = "n".repeat(MAX_NAME_LEN + 1);
        assert!(matches!(
            svc.apply_lens_op(int_lens(&too_long)).unwrap_err(),
            ExecError::InvalidName(_)
        ));
        // Exactly at the cap is accepted.
        let at_cap = "n".repeat(MAX_NAME_LEN);
        svc.apply_lens_op(int_lens(&at_cap)).unwrap();
        assert!(
            active_state(&svc)
                .read()
                .unwrap()
                .base_types
                .contains_key(&at_cap)
        );
    }

    #[test]
    fn create_database_rejects_invalid_names() {
        let svc = DbService::new(
            StorageBackend::Memory,
            COMPACT_THRESHOLD,
            Arc::new(Clock::system()),
            Arc::new(FaultInjector::new()),
        );
        for bad in [
            "",
            "a b",
            "a\tb",
            "a:b",
            "a%b",
            "a\nb",
            "a/b",
            "a\\b",
            ".",
            "..",
            "../escape",
            "sub/dir",
        ] {
            assert!(
                matches!(svc.create_database(bad), Err(ExecError::InvalidName(_))),
                "{bad:?} should be rejected"
            );
        }
        svc.create_database("good-name").unwrap();
    }

    #[test]
    fn set_ttl_wal_failure_leaves_state_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, faults) = service_with_wal(dir.path());
        svc.apply_lens_op(int_lens("x")).unwrap();
        faults.arm_wal_write_failure(1);
        let err = svc
            .apply_lens_op(LensOp::SetTtl {
                name: "x".into(),
                secs: 10,
            })
            .unwrap_err();
        assert!(matches!(err, ExecError::Io(_)));
        // WAL-first: the failed append left the ttl map untouched.
        assert!(active_state(&svc).read().unwrap().ttl_secs.is_empty());
        // The injector disarmed itself, so a retry succeeds.
        svc.apply_lens_op(LensOp::SetTtl {
            name: "x".into(),
            secs: 10,
        })
        .unwrap();
        assert_eq!(
            active_state(&svc).read().unwrap().ttl_secs.get("x"),
            Some(&10)
        );
    }

    #[test]
    fn set_compact_wal_failure_leaves_state_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, faults) = service_with_wal(dir.path());
        svc.apply_lens_op(int_lens("x")).unwrap();
        faults.arm_wal_write_failure(1);
        let err = svc
            .apply_lens_op(LensOp::SetCompact {
                name: "x".into(),
                threshold: 4,
            })
            .unwrap_err();
        assert!(matches!(err, ExecError::Io(_)));
        assert!(
            active_state(&svc)
                .read()
                .unwrap()
                .compact_overrides
                .is_empty()
        );
    }

    #[test]
    fn drop_lens_wal_failure_keeps_lens_and_store_data() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, faults) = service_with_wal(dir.path());
        svc.apply_lens_op(int_lens("x")).unwrap();
        svc.apply_lens_op(LensOp::Append {
            name: "x".into(),
            taus: vec![(0, 10, Value::Int(7))],
        })
        .unwrap();
        faults.arm_wal_write_failure(1);
        let err = svc
            .apply_lens_op(LensOp::DropLens { name: "x".into() })
            .unwrap_err();
        assert!(matches!(err, ExecError::Io(_)));
        // WAL-first: the failed DROP schema append left everything in place.
        let state = active_state(&svc);
        {
            let st = state.read().unwrap();
            assert!(st.base_types.contains_key("x"));
            assert_eq!(st.db.at_name("x", 5), Some(Value::Int(7)));
        }
        // Retry after the auto-disarm drops the lens for real.
        svc.apply_lens_op(LensOp::DropLens { name: "x".into() })
            .unwrap();
        let st = state.read().unwrap();
        assert!(!st.base_types.contains_key("x"));
        assert_eq!(st.db.at_name("x", 5), None);
    }

    fn unary_chain(n: usize) -> Expr {
        let mut expr = Expr::Lit(Value::Int(1));
        for _ in 0..n {
            expr = Expr::unary(UnOp::Neg, expr);
        }
        expr
    }

    #[test]
    fn derive_rejects_depth_over_limit_without_persisting() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _) = service_with_wal(dir.path());
        let err = svc
            .apply_lens_op(LensOp::Derive {
                name: "deep".into(),
                expr: unary_chain(257),
                range: None,
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("depth"),
            "expected a depth error, got {err:?}"
        );
        // Nothing persisted: a fresh replay of the same WAL lacks the lens.
        drop(svc);
        let (svc2, _) = service_with_wal(dir.path());
        let state2 = active_state(&svc2);
        ensure_schemas_replayed(&state2);
        assert!(!state2.read().unwrap().derived.contains_key("deep"));
    }

    #[test]
    fn derive_depth_256_persists_and_replays_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _) = service_with_wal(dir.path());
        svc.apply_lens_op(LensOp::Derive {
            name: "deep".into(),
            expr: unary_chain(256),
            range: None,
        })
        .unwrap();
        drop(svc);
        let (svc2, _) = service_with_wal(dir.path());
        let state2 = active_state(&svc2);
        ensure_schemas_replayed(&state2);
        assert!(state2.read().unwrap().derived.contains_key("deep"));
    }

    #[test]
    fn xderive_rejects_depth_over_limit_without_persisting() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _) = service_with_wal(dir.path());
        let err = svc
            .apply_lens_op(LensOp::Xderive {
                name: "deep".into(),
                expr: unary_chain(257),
                range: Some((0, 10)),
            })
            .unwrap_err();
        assert!(err.to_string().contains("depth"));
        let state = active_state(&svc);
        let st = state.read().unwrap();
        assert!(!st.xderived.contains_key("deep"));
        assert!(!st.base_types.contains_key("deep"));
    }
}
