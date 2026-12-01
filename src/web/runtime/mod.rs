//! Browser runtime: the portable public API, implemented with the
//! `WebAssembly.*` JS API called from Rust. Its shape deliberately mirrors
//! `wasmtime::component` so a native backend can implement the same surface.
//!
//! Most bodies are placeholders. Their phases are in `docs/DESIGN.md` §12.

pub mod table;

use std::marker::PhantomData;

use crate::shared::error::{Error, Result};

#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Opt into JSPI-based suspension of sync callers (phase 5+, optional).
    pub jspi: bool,
}

/// Holds compiled-module and adapter caches. Cheap to clone.
#[derive(Clone)]
pub struct Engine {
    _config: Config,
}

impl Engine {
    /// Fails if the browser lacks multi-memory.
    pub fn new(config: &Config) -> Result<Self> {
        let probe = crate::web::compile::fact::copy::copy_helper_module();
        let probe = js_sys::Uint8Array::from(probe.as_slice());
        if !js_sys::WebAssembly::validate(&probe).unwrap_or(false) {
            return Err(Error::UnsupportedEngine("multi-memory"));
        }
        Ok(Self {
            _config: config.clone(),
        })
    }
}

/// Per-instance-graph state: instances, handle tables, the async executor, and
/// the user's `T`.
pub struct Store<T> {
    _engine: Engine,
    pub data: T,
    _table: table::HostTable,
}

impl<T> Store<T> {
    pub fn new(engine: &Engine, data: T) -> Self {
        Self {
            _engine: engine.clone(),
            data,
            _table: table::HostTable::new(),
        }
    }
}

/// A decomposed, compiled component, ready to instantiate any number of times.
pub struct Component {
    _plan: crate::web::compile::decompose::LinkPlan,
}

impl Component {
    pub fn new(_engine: &Engine, bytes: &[u8]) -> Result<Self> {
        let plan = crate::web::compile::decompose::LinkPlan::from_component(bytes)?;
        Ok(Self { _plan: plan })
    }

    /// Fetch and compile a component from a URL.
    pub async fn from_url(_engine: &Engine, _url: &str) -> Result<Self> {
        Err(Error::Unimplemented("Component::from_url (phase 3)"))
    }
}

/// Resolves imports by interface name and semver against host functions and
/// previously instantiated components.
pub struct Linker<T> {
    _marker: PhantomData<fn(T)>,
}

impl<T> Linker<T> {
    pub fn new(_engine: &Engine) -> Self {
        Self {
            _marker: PhantomData,
        }
    }

    /// Make every export of `instance` available to later instantiations.
    pub fn define_instance_exports(&mut self, _instance: &Instance) -> Result<()> {
        Err(Error::Unimplemented("Linker::define_instance_exports (phase 3)"))
    }

    pub async fn instantiate_async(
        &self,
        _store: &mut Store<T>,
        _component: &Component,
    ) -> Result<Instance> {
        Err(Error::Unimplemented("Linker::instantiate_async (phase 1)"))
    }
}

pub struct Instance {
    _id: u32,
}

impl Instance {
    pub fn get_typed_func<P, R, T>(&self, _store: &mut Store<T>, _name: &str) -> Result<TypedFunc<P, R>> {
        Err(Error::Unimplemented("Instance::get_typed_func (phase 2)"))
    }
}

/// A typed handle to an exported function. Calls go through `call_indirect`
/// on the host table into a generated adapter (§5.2).
pub struct TypedFunc<P, R> {
    _table_index: u32,
    _marker: PhantomData<fn(P) -> R>,
}

impl<P, R> TypedFunc<P, R> {
    pub async fn call_async<T>(&self, _store: &mut Store<T>, _params: P) -> Result<R> {
        Err(Error::Unimplemented("TypedFunc::call_async (phase 2)"))
    }
}
