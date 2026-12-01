//! Browser runtime: the portable public API, implemented with the
//! `WebAssembly.*` JS API called from Rust. Its shape deliberately mirrors
//! `wasmtime::component` so a native backend can implement the same surface.
//!
//! JS is used only while compiling and instantiating. Calls go through the
//! host's function table (`table.rs`), so they are wasm → wasm.

pub mod table;
pub mod typed;

use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;

use js_sys::{Object, Reflect, Uint8Array, WebAssembly};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::shared::error::{Error, Result};
use crate::shared::typed::ValTypes;
use crate::web::compile::decompose::{CoreSource, ExportFunc, Initializer, LinkPlan};
use crate::web::compile::fact::{CalleeOptions, LinkStrategy, choose_strategy};

fn js_err(context: &str, e: JsValue) -> Error {
    Error::Trap(format!("{context}: {e:?}"))
}

#[derive(Clone, Debug, Default)]
pub struct Config {}

/// Shared configuration and caches. Cheap to clone.
#[derive(Clone)]
pub struct Engine {
    _config: Config,
}

impl Engine {
    /// Fails if the browser lacks multi-memory.
    pub fn new(config: &Config) -> Result<Self> {
        let probe = crate::web::compile::fact::copy::copy_helper_module();
        let probe = Uint8Array::from(probe.as_slice());
        if !WebAssembly::validate(&probe).unwrap_or(false) {
            return Err(Error::UnsupportedEngine("multi-memory"));
        }
        Ok(Self {
            _config: config.clone(),
        })
    }
}

struct InstanceData {
    plan: Rc<LinkPlan>,
    /// `exports` object of each runtime core instance, in plan order.
    core_exports: Vec<Object>,
}

/// Owns instances, the host function table, and the user's `T`.
/// `!Send`: everything in it belongs to one JS realm (docs/DESIGN.md §14).
pub struct Store<T> {
    _engine: Engine,
    pub data: T,
    table: table::HostTable,
    instances: Vec<InstanceData>,
}

impl<T> Store<T> {
    pub fn new(engine: &Engine, data: T) -> Self {
        Self {
            _engine: engine.clone(),
            data,
            table: table::HostTable::new(),
            instances: Vec::new(),
        }
    }
}

/// A decomposed component, ready to instantiate any number of times.
/// Core modules are compiled on first instantiation, then cached.
#[derive(Clone)]
pub struct Component {
    plan: Rc<LinkPlan>,
    compiled: Rc<RefCell<Option<Vec<WebAssembly::Module>>>>,
}

impl Component {
    pub fn new(_engine: &Engine, bytes: &[u8]) -> Result<Self> {
        Ok(Self {
            plan: Rc::new(LinkPlan::from_component(bytes)?),
            compiled: Default::default(),
        })
    }

    /// Fetch and compile a component from a URL.
    pub async fn from_url(_engine: &Engine, _url: &str) -> Result<Self> {
        Err(Error::Unimplemented("Component::from_url (phase 3)"))
    }

    pub fn plan(&self) -> &LinkPlan {
        &self.plan
    }

    async fn modules(&self) -> Result<Vec<WebAssembly::Module>> {
        if let Some(m) = self.compiled.borrow().as_ref() {
            return Ok(m.clone());
        }
        let mut out = Vec::with_capacity(self.plan.modules.len());
        for m in &self.plan.modules {
            let bytes = Uint8Array::from(m.wasm.as_slice());
            let module = JsFuture::from(WebAssembly::compile(&bytes))
                .await
                .map_err(|e| js_err("compile", e))?;
            out.push(module.unchecked_into());
        }
        *self.compiled.borrow_mut() = Some(out.clone());
        Ok(out)
    }
}

/// Resolves imports against host functions and other instances' exports
/// (phase 3). For now it only instantiates components with no imports.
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
        store: &mut Store<T>,
        component: &Component,
    ) -> Result<Instance> {
        let plan = &component.plan;
        if let Some(imp) = plan.lowered_imports.first() {
            return Err(Error::UnresolvedImport {
                name: format!("{}#{} (imports arrive in phase 3)", imp.import, imp.func),
            });
        }
        let modules = component.modules().await?;
        let mut core_exports: Vec<Object> = Vec::new();

        for init in &plan.initializers {
            let Initializer::Instantiate { module, args } = init;
            let module_plan = &plan.modules[*module as usize];
            let imports = Object::new();
            for ((ns, field), arg) in module_plan.imports.iter().zip(args) {
                let value = match arg {
                    CoreSource::Export(item) => {
                        Reflect::get(&core_exports[item.instance as usize], &field_key(&item.name))
                            .map_err(|e| js_err("export lookup", e))?
                    }
                    CoreSource::Lowered(_) => unreachable!("rejected above"),
                    CoreSource::Unsupported(what) => {
                        return Err(Error::Unimplemented(leak(format!("canon builtin {what}"))));
                    }
                };
                let ns_key = field_key(ns);
                let ns_obj = match Reflect::get(&imports, &ns_key) {
                    Ok(v) if v.is_object() => v,
                    _ => {
                        let o: JsValue = Object::new().into();
                        Reflect::set(&imports, &ns_key, &o).map_err(|e| js_err("imports", e))?;
                        o
                    }
                };
                Reflect::set(&ns_obj, &field_key(field), &value)
                    .map_err(|e| js_err("imports", e))?;
            }
            let instance =
                JsFuture::from(WebAssembly::instantiate_module(&modules[*module as usize], &imports))
                    .await
                    .map_err(|e| js_err("instantiate", e))?;
            let instance: WebAssembly::Instance = instance.unchecked_into();
            core_exports.push(instance.exports());
        }

        let id = store.instances.len() as u32;
        store.instances.push(InstanceData {
            plan: plan.clone(),
            core_exports,
        });
        Ok(Instance { id })
    }
}

fn field_key(s: &str) -> JsValue {
    JsValue::from_str(s)
}

/// Unimplemented messages are `&'static str`; leaking is fine for the rare
/// error path.
fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

#[derive(Clone, Copy, Debug)]
pub struct Instance {
    id: u32,
}

impl Instance {
    /// Look up an exported function. `name` is either a root-level function
    /// (`"add"`) or `"<interface>#<func>"` (`"my:math/ops@1.0.0#add"`).
    pub fn get_typed_func<P, R, T>(&self, store: &mut Store<T>, name: &str) -> Result<TypedFunc<P, R>>
    where
        P: ValTypes + typed::DirectCall<R>,
        R: ValTypes,
    {
        let data = &store.instances[self.id as usize];
        let (iface, func) = match name.split_once('#') {
            Some((i, f)) => (Some(i), f),
            None => (None, name),
        };
        let export: &ExportFunc = data
            .plan
            .find_export(iface, func)
            .ok_or_else(|| Error::UnresolvedImport { name: name.into() })?;

        let (want_p, want_r) = (P::val_types(), R::val_types());
        if want_p != export.sig.params || want_r != export.sig.results {
            return Err(Error::TypeMismatch {
                name: name.into(),
                detail: format!(
                    "export is {:?} -> {:?}, requested {want_p:?} -> {want_r:?}",
                    export.sig.params, export.sig.results
                ),
            });
        }
        let strategy = choose_strategy(
            &export.sig.params,
            &export.sig.results,
            CalleeOptions {
                has_post_return: export.options.post_return.is_some(),
                is_async: export.options.is_async,
            },
        );
        if strategy != LinkStrategy::Direct {
            return Err(Error::Unimplemented("non-scalar exports need adapters (phase 2)"));
        }
        let CoreSource::Export(item) = &export.core else {
            return Err(Error::Unimplemented("re-exported imports (phase 3)"));
        };
        let func = Reflect::get(&data.core_exports[item.instance as usize], &field_key(&item.name))
            .map_err(|e| js_err("export lookup", e))?;
        let table_index = store
            .table
            .insert(&func)
            .map_err(|e| js_err("table insert", e))?;
        Ok(TypedFunc {
            table_index,
            _marker: PhantomData,
        })
    }
}

/// A typed handle to an exported function. A call is one `call_indirect`
/// through the host's function table, straight into the guest (§5.2).
pub struct TypedFunc<P, R> {
    table_index: u32,
    _marker: PhantomData<fn(P) -> R>,
}

impl<P: typed::DirectCall<R>, R> TypedFunc<P, R> {
    /// Synchronous call: no JS, no allocation.
    #[inline]
    pub fn call<T>(&self, _store: &mut Store<T>, params: P) -> Result<R> {
        // SAFETY: get_typed_func checked that the export's component type
        // matches P/R and that it links directly, so its core type is exactly
        // the one DirectCall derives from P/R.
        //
        // A guest trap unwinds through Rust as a JS exception. Catching it
        // needs JSPI or a catch shim and comes with async in phase 5.
        Ok(unsafe { params.call(self.table_index) })
    }

    /// Async form, so call sites stay portable. Becomes truly suspendable
    /// with JSPI in phase 5.
    pub async fn call_async<T>(&self, store: &mut Store<T>, params: P) -> Result<R> {
        self.call(store, params)
    }
}
