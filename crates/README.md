# crates

Tau is a Cargo workspace: one engine library (`libtau`) and Python bindings (`tau`).

`libtau` is the embeddable bitemporal time-series engine: a syscall-routing microkernel over db, query, and store services. `tau` exposes `libtau` to Python with direct API calls (no SQL parser).

Each crate has its own README: [libtau](libtau/README.md), [tau](pytau/README.md).
