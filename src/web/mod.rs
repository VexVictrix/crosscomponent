//! Browser backend.
//!
//! - [`compile`]: pure codegen (component decomposition, adapter compiler).
//!   Builds on every target, so it is tested natively.
//! - `runtime`: wasm32 only. Instantiates through the `WebAssembly.*` API via
//!   `js-sys`, wires host and guest calls through the funcref table, and
//!   drives async.
//! - [`wasi`]: stub WASI providers.

pub mod compile;
pub mod wasi;

#[cfg(target_arch = "wasm32")]
pub mod runtime;
