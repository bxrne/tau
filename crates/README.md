# crates

Tau is a Cargo workspace with two crates.

`libtau` is the embeddable bitemporal time-series engine. It owns the data
model (`Tau`, `Layer`), the engine (`Tau`), the lens expressions, the query and
database services, and the storage drivers (in-memory, SSTable and WAL). It has
no runtime dependencies in the default build.

`tau` (in `crates/pytau`) exposes `libtau` to Python as the module `tau`. It
gives a typed and Pythonic surface: expressions with operator overloading, lens
handles with indexing, and context managers for engines and transactions.

Each crate has its own README: [libtau](libtau/README.md), [tau](pytau/README.md).
