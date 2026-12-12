//! libtau: an embeddable bitemporal time-series database with zero runtime
//! dependencies by default. The optional `signing` feature adds hybrid
//! Ed25519 + ML-DSA-65 signatures to WAL entries.

pub mod clock;
pub(crate) mod crc32;
pub mod engine;
#[cfg(feature = "signing")]
pub mod engine_signed;
pub mod expr;
pub mod info;
pub mod model;
pub(crate) mod schema;
pub mod services;
#[cfg(feature = "signing")]
pub mod signing;
pub mod value;
#[cfg(feature = "verus")]
pub mod verus;

pub use clock::Clock;
pub use engine::{Lens, RangeQuery, Tau};
pub use expr::{AggFunc, BinOp, Expr, Type, UnOp};
pub use info::{
    BoolStats, DatabaseInfo, LensInfo, LensKind, LensStats, MixedStats, NumericStats, TextStats,
};
pub use model::{Layer, LayerId, Timestamp};
pub use services::db::{Database, ExecError, LayerInfo, StorageBackend};
pub use services::store::{COMPACT_THRESHOLD, Codec, FaultInjector, InMemory, Sstable, Wal};
#[cfg(feature = "signing")]
pub use signing::{HybridSigningKey, HybridVerifyingKey};
pub use value::Value;
