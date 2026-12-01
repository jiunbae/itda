# winscard 0.3.3, patched for Itda

Itda vendors [winscard](https://docs.rs/crate/winscard/0.3.3) 0.3.3 (Devolutions, MIT OR Apache-2.0),
which ironrdp-connector pulls in through sspi. Itda replaces the `zlib` (C)
backend in the flate2 dependency with `zlib-rs`. flate2 prefers any C backend over `zlib-rs`, so
that one feature made the whole build use C zlib (the system libz on macOS, stock zlib without
SIMD on Windows) for Itda's ZRLE encoding and decoding too. winscard uses flate2 to compress smart-card certificates. Itda also updates its RSA dependency. See the [RSA compatibility notes](../RSA.md).

Applied through `[patch.crates-io]` in the root `Cargo.toml`. Drop this copy once winscard
stops forcing a flate2 backend upstream, or when ironrdp moves to a winscard that doesn't.
