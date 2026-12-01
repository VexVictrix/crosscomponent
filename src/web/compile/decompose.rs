//! Component binary → [`LinkPlan`].
//!
//! Phase 1 implements this on top of `wasmtime-environ`'s component
//! translator, the same foundation `js-component-bindgen` uses. The plan is
//! plain data, so it can be built ahead of time and serialised (phase 6).

use crate::shared::abi::ValType;
use crate::shared::error::{Error, Result};

/// Everything needed to instantiate a component, without any browser state.
#[derive(Debug, Default)]
pub struct LinkPlan {
    /// Core module binaries, indexed by `ModuleIdx`.
    pub modules: Vec<Vec<u8>>,
    /// Ordered instantiation steps.
    pub initializers: Vec<Initializer>,
    pub imports: Vec<FuncDecl>,
    pub exports: Vec<FuncDecl>,
}

#[derive(Debug)]
pub struct FuncDecl {
    /// Interface name (`ns:pkg/iface@ver`), or `None` for a root-level function.
    pub interface: Option<String>,
    pub name: String,
    pub params: Vec<ValType>,
    pub results: Vec<ValType>,
    pub is_async: bool,
}

/// One instantiation step. This mirrors (a subset of) wasmtime-environ's
/// `GlobalInitializer`, with names resolved.
#[derive(Debug)]
pub enum Initializer {
    /// Instantiate `module`, taking each import from the referenced source.
    InstantiateModule { module: u32, args: Vec<CoreRef> },
    /// Produce a lowered import (adapter or host thunk) once `options.memory` exists.
    LowerImport { import: u32, options: CanonOptions },
    /// Remember a core export (memory, realloc, post-return) for later use.
    ExtractCoreExport { instance: u32, name: String },
}

#[derive(Debug)]
pub enum CoreRef {
    InstanceExport { instance: u32, name: String },
    Lowered(u32),
}

#[derive(Debug, Default, Clone)]
pub struct CanonOptions {
    pub memory: Option<u32>,
    pub realloc: Option<u32>,
    pub post_return: Option<u32>,
    pub is_async: bool,
    pub callback: Option<u32>,
}

impl LinkPlan {
    /// Decompose a component binary into a plan.
    pub fn from_component(bytes: &[u8]) -> Result<Self> {
        let mut validator = wasmparser::Validator::new_with_features(
            wasmparser::WasmFeatures::default() | super::required_features(),
        );
        validator
            .validate_all(bytes)
            .map_err(|e| Error::InvalidComponent(e.to_string()))?;
        // Phase 1: run wasmtime_environ::component::Translator and inline it,
        // then map its GlobalInitializers onto `Initializer`.
        Err(Error::Unimplemented("component decomposition (phase 1)"))
    }
}
