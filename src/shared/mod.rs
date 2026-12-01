//! Backend-independent code. Nothing in here may depend on `js-sys`,
//! `web-sys`, or wasmtime, so every backend can share it.

pub mod abi;
pub mod error;
pub mod typed;
pub mod types;
pub mod wit;
