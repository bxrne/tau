//! libtau: an embeddable bitemporal time-series database with zero runtime
//! dependencies.

#[cfg(all(feature = "jemalloc", not(target_env = "msvc")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

pub mod clock;
pub(crate) mod crc32;
pub mod engine;
pub mod expr;
pub mod model;
pub(crate) mod schema;
pub mod services;
pub mod value;
#[cfg(feature = "verus")]
pub mod verus;

pub use clock::Clock;
pub use engine::{
    Base, BaseLens, Derived, DerivedLens, Lens, Materialised, MaterialisedLens, RangeQuery, Tau,
    TypedLens,
};
pub use expr::{AggFunc, BinOp, Expr, Type, UnOp, agg, avg, count, lens, lit, max, min, sum};
pub use model::{Layer, LayerId, Timestamp};
pub use services::db::{Database, ExecError, LayerInfo, StorageBackend};
pub use services::store::{COMPACT_THRESHOLD, Codec, FaultInjector, InMemory, Sstable, Wal};
pub use value::Value;
