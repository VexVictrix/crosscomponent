//! # crosscomponent
//!
//! Rust-to-Rust WebAssembly component dynamic linking with no JavaScript on
//! the call path. See `docs/DESIGN.md` for the architecture.
//!
//! - [`shared`]: backend-independent pieces (canonical ABI, WIT naming, errors).
//! - [`web`]: the browser backend. `web::compile` is pure codegen and builds on
//!   every target; `web::runtime` exists only on `wasm32`.

pub mod shared;
pub mod web;

pub use crosscomponent_macro::bindgen;
pub use shared::error::{Error, Result};

#[cfg(target_arch = "wasm32")]
pub use web::runtime::{
    AsContext, AsContextMut, Borrow, BorrowAny, Component, Config, DirectFunc, Engine, Func,
    FuncType, Instance, Linker, LinkerInstance, Resource, ResourceAny, Store, StoreContext,
    StoreContextMut, Type, TypedFunc, Val,
};
