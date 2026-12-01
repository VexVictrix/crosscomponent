//! # crosscomponent
//!
//! Rust-to-Rust WebAssembly component dynamic linking. In browsers there's
//! no JavaScript on the call path; natively the same API runs on wasmtime.
//! See `docs/DESIGN.md` for the architecture.
//!
//! - [`shared`]: backend-independent pieces (canonical ABI, WIT naming,
//!   types, errors).
//! - [`web`]: the browser backend. `web::compile` is pure codegen and builds
//!   on every target; `web::runtime` exists only on `wasm32`.
//! - `native`: the wasmtime backend (every target except `wasm32`).
//!
//! The crate root re-exports whichever backend the target uses, so code
//! written against `crosscomponent::{Engine, Store, Linker, ...}` and
//! [`wasi`] builds for both.

pub mod shared;
pub mod web;

#[cfg(not(target_arch = "wasm32"))]
pub mod native;

pub use crosscomponent_macro::bindgen;
pub use shared::error::{Error, Result};

#[cfg(target_arch = "wasm32")]
pub use web::runtime::{
    AsContext, AsContextMut, Borrow, BorrowAny, Component, Config, DirectFunc, Engine, Func,
    FuncType, Instance, Linker, LinkerInstance, Resource, ResourceAny, Store, StoreContext,
    StoreContextMut, Type, TypedFunc, Val,
};

#[cfg(not(target_arch = "wasm32"))]
pub use native::{
    AsContext, AsContextMut, Borrow, BorrowAny, Component, Config, DirectFunc, Engine, Func,
    FuncType, Instance, Linker, LinkerInstance, Resource, ResourceAny, Store, StoreContext,
    StoreContextMut, Type, TypedFunc, Val,
};

/// WASI preview 2 for the target's backend: `WasiCtx`, `WasiView` and
/// `add_to_linker`, plus `http::add_to_linker` with the `wasi-http` feature.
pub mod wasi {
    #[cfg(target_arch = "wasm32")]
    pub use crate::web::wasi::{WasiCtx, WasiView, add_to_linker};

    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::native::wasi::{WasiCtx, WasiView, add_to_linker};

    /// `wasi:http/outgoing-handler`: `fetch` in the browser,
    /// wasmtime-wasi-http natively.
    #[cfg(feature = "wasi-http")]
    pub mod http {
        #[cfg(target_arch = "wasm32")]
        pub use crate::web::wasi::http::add_to_linker;

        #[cfg(not(target_arch = "wasm32"))]
        pub use crate::native::wasi::http::add_to_linker;
    }
}

#[doc(hidden)]
pub mod __private {
    #[cfg(not(target_arch = "wasm32"))]
    pub use wasmtime;
}
