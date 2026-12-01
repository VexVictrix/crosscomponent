//! Browser runtime: the portable public API, implemented with the
//! `WebAssembly.*` JS API called from Rust. Its shape deliberately mirrors
//! `wasmtime::component` so a native backend can implement the same surface.
//!
//! JS is used only while compiling and instantiating. Calls go through the
//! host's function table (`table.rs`), so they are wasm → wasm.

mod context;
pub mod host_abi;
pub(crate) mod host_func;
mod linker;
mod resource;
pub mod table;
pub mod typed;
mod values;

pub use crate::shared::types::{FuncType, Type};
pub use context::{AsContext, AsContextMut, StoreContext, StoreContextMut};
pub use linker::{Linker, LinkerInstance};
pub use resource::{Borrow, BorrowAny, Resource, ResourceAny};
pub use values::Val;

use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;

use js_sys::{Object, Reflect, Uint8Array, WebAssembly};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::shared::abi::{StringEncoding, ValType};
use crate::shared::error::{Error, Result};
use crate::shared::typed::ValTypes;
use crate::web::compile::decompose::{CoreItem, CoreSource, ExportFunc, LinkPlan};
use crate::web::compile::fact::adapt::{
    self, AdapterImport, AdapterModule, AdapterSpec, CalleeAbi, CallerAbi,
};
use crate::web::compile::fact::{CalleeOptions, LinkStrategy, choose_strategy};
use host_abi::{Lift, Lower, LowerCx, Scratch};
use host_func::HostState;

/// A guest trap (or a host panic inside the guest call) as an error.
fn trap_error(e: JsValue) -> Error {
    let msg = e
        .dyn_ref::<js_sys::Error>()
        .map(|e| String::from(e.message()))
        .unwrap_or_else(|| format!("{e:?}"));
    Error::Trap(msg)
}

fn js_err(context: &str, e: JsValue) -> Error {
    Error::Trap(format!("{context}: {e:?}"))
}

#[derive(Clone, Debug, Default)]
pub struct Config {}

/// Shared configuration and caches. Cheap to clone.
#[derive(Clone)]
pub struct Engine {
    _config: Config,
    /// Compiled adapter modules, keyed by their bytes. Adapters depend only
    /// on the type and ABI options, so the same pair links without
    /// recompiling.
    adapters: Rc<RefCell<std::collections::HashMap<Vec<u8>, WebAssembly::Module>>>,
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
            adapters: Default::default(),
        })
    }

    fn adapter_module(&self, wasm: &[u8]) -> Result<WebAssembly::Module> {
        if let Some(m) = self.adapters.borrow().get(wasm) {
            return Ok(m.clone());
        }
        // Adapters are small, so synchronous compilation is fine.
        let m = WebAssembly::Module::new(&Uint8Array::from(wasm))
            .map_err(|e| js_err("compile adapter", e))?;
        self.adapters.borrow_mut().insert(wasm.to_vec(), m.clone());
        Ok(m)
    }

    /// Number of distinct adapter modules compiled so far.
    pub fn adapter_cache_len(&self) -> usize {
        self.adapters.borrow().len()
    }
}

struct InstanceData {
    plan: Rc<LinkPlan>,
    /// `exports` object of each runtime core instance, in plan order.
    core_exports: Vec<Object>,
    /// Each lowered import as linked (see [`core_source`]).
    lowered: Vec<Option<JsValue>>,
    /// Re-exported imports, resolved when instantiated: for the linker
    /// (`linker::Forwards<T>`, type-erased) and for export lookup.
    forwards: Box<dyn std::any::Any>,
    reexported: Vec<Reexported>,
    /// Store handle-table id of each (sub)component instance.
    tables: Vec<u32>,
    /// Store resource-type id of each of the plan's resource tables
    /// (`u32::MAX` for abstract ones).
    res_types: Vec<u32>,
}

/// Owns instances, host-call state, the host function table, and the
/// user's `T`. `!Send`: everything in it belongs to one JS realm
/// (docs/DESIGN.md §14).
pub struct Store<T> {
    engine: Engine,
    host: Box<HostState<T>>,
    table: table::HostTable,
    instances: Vec<InstanceData>,
}

impl<T: 'static> Store<T> {
    pub fn new(engine: &Engine, data: T) -> Self {
        Self {
            engine: engine.clone(),
            host: Box::new(HostState::new(data)),
            table: table::HostTable::new(),
            instances: Vec::new(),
        }
    }

    pub fn data(&self) -> &T {
        &self.host.data
    }

    pub fn data_mut(&mut self) -> &mut T {
        &mut self.host.data
    }

    fn funcref(&self, f: usize, what: &str) -> Result<JsValue> {
        self.table.funcref_of(f).map_err(|e| js_err(what, e))
    }

    /// Funcrefs for the resource-runtime imports adapters may need.
    fn rt_imports(&self) -> Result<std::collections::HashMap<AdapterImport, JsValue>> {
        use host_func::*;
        let f = |p: usize| self.funcref(p, "resource runtime");
        Ok([
            (
                AdapterImport::ResourceTransfer,
                f(cc_resource_transfer as *const () as usize)?,
            ),
            (
                AdapterImport::ResourceBorrow,
                f(cc_resource_borrow as *const () as usize)?,
            ),
            (
                AdapterImport::CallEnter,
                f(cc_call_enter as *const () as usize)?,
            ),
            (
                AdapterImport::CallExit,
                f(cc_call_exit as *const () as usize)?,
            ),
        ]
        .into_iter()
        .collect())
    }

    fn host_realloc(&self) -> Result<JsValue> {
        self.funcref(
            host_abi::cc_host_realloc as *const () as usize,
            "host realloc",
        )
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
    /// Decompose a component binary.
    pub fn new(_engine: &Engine, bytes: &[u8]) -> Result<Self> {
        Ok(Self {
            plan: Rc::new(LinkPlan::from_component(bytes)?),
            compiled: Default::default(),
        })
    }

    /// Fetch a component binary from a URL and decompose it.
    pub async fn from_url(engine: &Engine, url: &str) -> Result<Self> {
        let window = web_sys::window().ok_or(Error::UnsupportedEngine("window"))?;
        let resp: web_sys::Response = JsFuture::from(window.fetch_with_str(url))
            .await
            .map_err(|e| js_err("fetch", e))?
            .unchecked_into();
        if !resp.ok() {
            return Err(Error::InvalidComponent(format!(
                "fetching {url}: HTTP {}",
                resp.status()
            )));
        }
        let buf = JsFuture::from(resp.array_buffer().map_err(|e| js_err("fetch body", e))?)
            .await
            .map_err(|e| js_err("fetch body", e))?;
        Self::new(engine, &Uint8Array::new(&buf).to_vec())
    }

    pub fn plan(&self) -> &LinkPlan {
        &self.plan
    }

    /// The component's exported functions, named as
    /// [`Instance::get_func`] accepts them, with their types. Re-exported
    /// imports aren't included (their types come from whatever satisfies
    /// the import); [`Instance::exports`] lists them once instantiated.
    pub fn exports(&self) -> Vec<(String, FuncType)> {
        export_list(&self.plan)
    }

    /// The functions the component imports and calls: `(interface or
    /// root name, function path, type)`. A root-level function import has an
    /// empty path.
    pub fn imports(&self) -> Vec<(String, String, FuncType)> {
        self.plan
            .lowered_imports
            .iter()
            .map(|i| (i.import.clone(), i.func.clone(), i.ty.clone()))
            .collect()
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

fn field_key(s: &str) -> JsValue {
    JsValue::from_str(s)
}

/// Unimplemented messages are `&'static str`; leaking is fine for the rare
/// error path.
fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn core_item(core_exports: &[Object], item: &CoreItem) -> Result<JsValue> {
    let obj = core_exports.get(item.instance as usize).ok_or_else(|| {
        Error::InvalidComponent(format!("core instance {} not created yet", item.instance))
    })?;
    Reflect::get(obj, &field_key(&item.name)).map_err(|e| js_err("export lookup", e))
}

/// `lowered[k]` is lowered import `k` as linked into this instance (`None`
/// until linked): a component may lift a lowered import as its own export.
fn core_source(
    core_exports: &[Object],
    lowered: &[Option<JsValue>],
    src: &CoreSource,
) -> Result<JsValue> {
    match src {
        CoreSource::Export(item) => core_item(core_exports, item),
        CoreSource::Lowered(k) => {
            lowered.get(*k as usize).cloned().flatten().ok_or_else(|| {
                Error::InvalidComponent(format!("lowered import {k} not linked yet"))
            })
        }
        CoreSource::Builtin(b) => Err(Error::InvalidComponent(format!(
            "canon built-in {b:?} used outside instantiation"
        ))),
        CoreSource::InstanceFlags(i) => Err(Error::InvalidComponent(format!(
            "instance flags {i} used outside instantiation"
        ))),
        CoreSource::Unsupported(what) => {
            Err(Error::Unimplemented(leak(format!("canon builtin {what}"))))
        }
    }
}

/// The memory and realloc one side of an adapter uses, from its canonical
/// options.
fn guest_memory(
    plan: &LinkPlan,
    core_exports: &[Object],
    lowered: &[Option<JsValue>],
    options: &crate::web::compile::decompose::CanonOptions,
    who: &str,
) -> Result<(Option<JsValue>, Option<JsValue>)> {
    let memory = options
        .memory
        .map(|m| core_item(core_exports, &plan.memories[m as usize]))
        .transpose()?;
    let realloc = options
        .realloc
        .map(|r| core_source(core_exports, lowered, &plan.reallocs[r as usize]))
        .transpose()?;
    let _ = who;
    Ok((memory, realloc))
}

/// Compile and instantiate an adapter module, fetching each import from
/// `get`, and return the adapter function.
fn instantiate_adapter(
    engine: &Engine,
    module: &AdapterModule,
    mut get: impl FnMut(AdapterImport) -> Result<JsValue>,
) -> Result<JsValue> {
    let mut ns = std::collections::HashMap::<&str, Object>::new();
    for &imp in &module.imports {
        let value = get(imp)?;
        let o = ns.entry(imp.module()).or_insert_with(Object::new);
        Reflect::set(o, &field_key(imp.field()), &value).map_err(|e| js_err("imports", e))?;
    }
    let imports = Object::new();
    for (k, v) in ns {
        Reflect::set(&imports, &field_key(k), &v).map_err(|e| js_err("imports", e))?;
    }
    let m = engine.adapter_module(&module.wasm)?;
    let inst =
        WebAssembly::Instance::new(&m, &imports).map_err(|e| js_err("instantiate adapter", e))?;
    Reflect::get(&inst.exports(), &field_key(adapt::ADAPTER_EXPORT))
        .map_err(|e| js_err("adapter export", e))
}

fn need(v: Option<JsValue>, what: &str) -> Result<JsValue> {
    v.ok_or_else(|| Error::InvalidComponent(format!("missing canonical option: {what}")))
}

/// Resource type id that matches any resource (used by host-side types,
/// which are checked at runtime instead).
pub(crate) const ANY_RESOURCE: u32 = u32::MAX;
/// Public alias of the "any resource" type id, for hand-written
/// `ComponentType` impls of types containing host resources.
pub const ANY_RESOURCE_TYPE: u32 = ANY_RESOURCE;

/// Map each `Own(i)` / `Borrow(i)` to its store-wide resource type, so types
/// from different components can be compared. An empty map leaves them alone.
fn canon(t: &ValType, map: &[u32]) -> ValType {
    let c = |t: &ValType| canon(t, map);
    let r = |i: &u32| {
        if map.is_empty() {
            *i
        } else {
            map.get(*i as usize).copied().unwrap_or(ANY_RESOURCE)
        }
    };
    match t {
        ValType::Own(i) => ValType::Own(r(i)),
        ValType::Borrow(i) => ValType::Borrow(r(i)),
        ValType::List(e) => ValType::List(Box::new(c(e))),
        ValType::Option(e) => ValType::Option(Box::new(c(e))),
        ValType::Record(fs) => ValType::Record(fs.iter().map(c).collect()),
        ValType::Tuple(fs) => ValType::Tuple(fs.iter().map(c).collect()),
        ValType::Variant(cs) => ValType::Variant(cs.iter().map(|x| x.as_ref().map(c)).collect()),
        ValType::Result { ok, err } => ValType::Result {
            ok: ok.as_ref().map(|t| Box::new(c(t))),
            err: err.as_ref().map(|t| Box::new(c(t))),
        },
        other => other.clone(),
    }
}

/// Structural equality where `ANY_RESOURCE` matches any resource type.
fn same(a: &ValType, b: &ValType) -> bool {
    use ValType::*;
    let all = |x: &[ValType], y: &[ValType]| {
        x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q))
    };
    let opt =
        |x: &core::option::Option<Box<ValType>>, y: &core::option::Option<Box<ValType>>| match (
            x, y,
        ) {
            (None, None) => true,
            (Some(p), Some(q)) => same(p, q),
            _ => false,
        };
    match (a, b) {
        (Own(x), Own(y)) | (Borrow(x), Borrow(y)) => {
            x == y || *x == ANY_RESOURCE || *y == ANY_RESOURCE
        }
        (List(x), List(y)) | (Option(x), Option(y)) => same(x, y),
        // Records and tuples share a layout; field names aren't checked.
        (Record(x), Record(y))
        | (Tuple(x), Tuple(y))
        | (Record(x), Tuple(y))
        | (Tuple(x), Record(y)) => all(x, y),
        (Variant(x), Variant(y)) => {
            x.len() == y.len()
                && x.iter().zip(y).all(|(p, q)| match (p, q) {
                    (None, None) => true,
                    (Some(p), Some(q)) => same(p, q),
                    _ => false,
                })
        }
        (Result { ok: o1, err: e1 }, Result { ok: o2, err: e2 }) => opt(o1, o2) && opt(e1, e2),
        _ => a == b,
    }
}

/// Check that two signatures agree, resolving resource indices through each
/// side's type map first.
fn check_sig(
    name: &str,
    want: (&[ValType], &[ValType]),
    want_map: &[u32],
    have: (&[ValType], &[ValType]),
    have_map: &[u32],
) -> Result<()> {
    let w: Vec<ValType> = want
        .0
        .iter()
        .chain(want.1)
        .map(|t| canon(t, want_map))
        .collect();
    let h: Vec<ValType> = have
        .0
        .iter()
        .chain(have.1)
        .map(|t| canon(t, have_map))
        .collect();
    let ok = want.0.len() == have.0.len()
        && w.len() == h.len()
        && w.iter().zip(&h).all(|(a, b)| same(a, b));
    if !ok {
        return Err(Error::TypeMismatch {
            name: name.into(),
            detail: format!(
                "expected {:?} -> {:?}, found {:?} -> {:?}",
                want.0, want.1, have.0, have.1
            ),
        });
    }
    Ok(())
}

/// A re-exported import, as the instance's export lookup sees it.
struct Reexported {
    interface: Option<String>,
    name: String,
    /// The export it forwards to, or `None` for a host function.
    target: Option<(u32, usize)>,
}

#[derive(Clone, Copy, Debug)]
pub struct Instance {
    id: u32,
}

fn split_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once('#') {
        Some((i, f)) => (Some(i), f),
        None => (None, name),
    }
}

impl<T: 'static> Store<T> {
    /// Find export `name` of `instance`, following re-exported imports to
    /// the instance that implements it.
    fn find_export(&self, instance: u32, name: &str) -> Result<(u32, usize)> {
        let (iface, func) = split_name(name);
        let data = &self.instances[instance as usize];
        if let Some(k) = data
            .plan
            .exports
            .iter()
            .position(|e| e.interface.as_deref() == iface && e.name == func)
        {
            return Ok((instance, k));
        }
        match data
            .reexported
            .iter()
            .find(|r| r.interface.as_deref() == iface && r.name == func)
        {
            Some(Reexported {
                target: Some(t), ..
            }) => Ok(*t),
            Some(_) => Err(Error::Unimplemented(
                "calling a host function through a component's re-export",
            )),
            None => Err(Error::UnresolvedImport { name: name.into() }),
        }
    }
}

impl InstanceData {
    /// Callee-side adapter imports for one of this instance's exports.
    fn callee_import(&self, export: &ExportFunc, imp: AdapterImport) -> Result<Option<JsValue>> {
        let (memory, realloc) = guest_memory(
            &self.plan,
            &self.core_exports,
            &self.lowered,
            &export.options,
            &export.name,
        )?;
        Ok(match imp {
            AdapterImport::CalleeMemory => Some(need(memory, "callee memory")?),
            AdapterImport::CalleeRealloc => Some(need(realloc, "callee realloc")?),
            AdapterImport::CalleeFunc => Some(core_source(
                &self.core_exports,
                &self.lowered,
                &export.core,
            )?),
            AdapterImport::CalleePostReturn => {
                let idx = export
                    .options
                    .post_return
                    .expect("adapter asked for post-return");
                Some(core_source(
                    &self.core_exports,
                    &self.lowered,
                    &self.plan.post_returns[idx as usize],
                )?)
            }
            _ => None,
        })
    }
}

impl Instance {
    /// Look up an exported function. `name` is either a root-level function
    /// (`"greet"`) or `"<interface>#<func>"` (`"my:app/api@1.0.0#greet"`).
    ///
    /// Works for any parameter and result types with [`Lower`] / [`Lift`]
    /// impls. A generated adapter moves values between host memory and the
    /// guest's memory (one `memory.copy` per string or list).
    pub fn get_typed_func<P, R>(
        &self,
        mut store: impl AsContextMut,
        name: &str,
    ) -> Result<TypedFunc<P, R>>
    where
        P: ValTypes + Lower,
        R: ValTypes + Lift,
    {
        let store = store.as_context_mut().0;
        let (id, k) = store.find_export(self.id, name)?;
        let data = &store.instances[id as usize];
        let export = &data.plan.exports[k];
        check_sig(
            name,
            (&P::val_types(), &R::val_types()),
            &[],
            (&export.sig.params, &export.sig.results),
            &data.res_types,
        )?;
        let (table_index, promising) = host_adapter(store, id, k)?;
        Ok(TypedFunc {
            table_index,
            instance: id,
            promising,
            _marker: PhantomData,
        })
    }

    /// Look up an exported function whose type is only known at runtime
    /// (see [`Func`]). Names are as for [`Self::get_typed_func`].
    pub fn get_func(&self, mut store: impl AsContextMut, name: &str) -> Result<Func> {
        let store = store.as_context_mut().0;
        let (id, k) = store.find_export(self.id, name)?;
        let codec = Rc::new(values::FuncCodec::new(
            &store.instances[id as usize].plan.exports[k].ty,
        ));
        let (table_index, promising) = host_adapter(store, id, k)?;
        Ok(Func {
            table_index,
            instance: id,
            promising,
            codec,
        })
    }

    /// The names of this instance's exported functions, as accepted by
    /// [`Self::get_func`], with their types.
    pub fn exports<T: 'static>(&self, store: impl AsContext<Data = T>) -> Vec<(String, FuncType)> {
        let store = store.as_context();
        let data = &store.0.instances[self.id as usize];
        let mut out = export_list(&data.plan);
        for r in &data.reexported {
            if let Some((i, k)) = r.target {
                let ty = store.0.instances[i as usize].plan.exports[k].ty.clone();
                out.push((full_name(r.interface.as_deref(), &r.name), ty));
            }
        }
        out
    }
}

fn full_name(interface: Option<&str>, name: &str) -> String {
    match interface {
        Some(i) => format!("{i}#{name}"),
        None => name.to_string(),
    }
}

fn export_list(plan: &LinkPlan) -> Vec<(String, FuncType)> {
    plan.exports
        .iter()
        .map(|e| (full_name(e.interface.as_deref(), &e.name), e.ty.clone()))
        .collect()
}

/// The host → guest adapter for export `k` of instance `id`, in the host
/// table, and its `WebAssembly.promising` wrapper.
fn host_adapter<T: 'static>(
    store: &mut Store<T>,
    id: u32,
    k: usize,
) -> Result<(u32, js_sys::Function)> {
    {
        let data = &store.instances[id as usize];
        let export = &data.plan.exports[k];
        if export.sig.is_async || export.options.is_async {
            return Err(Error::Unimplemented("async exports (WASI p3)"));
        }
        let module = adapt::generate(&AdapterSpec {
            params: &export.sig.params,
            results: &export.sig.results,
            caller: CallerAbi::Memory,
            callee: CalleeAbi::Lifted,
            callee_post_return: export.options.post_return.is_some(),
            // The Rust host is always UTF-8.
            caller_encoding: StringEncoding::Utf8,
            callee_encoding: export.options.string_encoding,
            resource_types: &data.res_types,
            caller_table: host_func::HOST_TABLE,
            callee_table: data.tables[export.options.instance as usize],
        })?;
        let host_realloc = store.host_realloc()?;
        let rt = store.rt_imports()?;
        let func = instantiate_adapter(&store.engine, &module, |imp| match imp {
            AdapterImport::CallerMemory => Ok(table::host_memory().into()),
            AdapterImport::CallerRealloc => Ok(host_realloc.clone()),
            AdapterImport::ResourceTransfer
            | AdapterImport::ResourceBorrow
            | AdapterImport::CallEnter
            | AdapterImport::CallExit => Ok(rt[&imp].clone()),
            other => Ok(data.callee_import(export, other)?.expect("callee import")),
        })?;
        let table_index = store
            .table
            .insert(&func)
            .map_err(|e| js_err("table insert", e))?;
        let promising = WebAssembly::promising(func.unchecked_ref());
        Ok((table_index, promising))
    }
}

impl Instance {
    /// Fast path for scalar-only exports: the guest's core function goes
    /// straight into the host table, with no adapter. One `call_indirect`
    /// per call.
    pub fn get_direct_func<P, R>(
        &self,
        mut store: impl AsContextMut,
        name: &str,
    ) -> Result<DirectFunc<P, R>>
    where
        P: ValTypes + typed::DirectCall<R>,
        R: ValTypes,
    {
        let store = store.as_context_mut().0;
        let (id, k) = store.find_export(self.id, name)?;
        let data = &store.instances[id as usize];
        let export = &data.plan.exports[k];
        check_sig(
            name,
            (&P::val_types(), &R::val_types()),
            &[],
            (&export.sig.params, &export.sig.results),
            &data.res_types,
        )?;
        let strategy = choose_strategy(
            &export.sig.params,
            &export.sig.results,
            CalleeOptions {
                has_post_return: export.options.post_return.is_some(),
                is_async: export.options.is_async,
            },
        );
        if strategy != LinkStrategy::Direct {
            return Err(Error::TypeMismatch {
                name: name.into(),
                detail: format!("not directly callable ({strategy:?}); use get_typed_func"),
            });
        }
        let func = core_source(&data.core_exports, &data.lowered, &export.core)?;
        let table_index = store
            .table
            .insert(&func)
            .map_err(|e| js_err("table insert", e))?;
        Ok(DirectFunc {
            table_index,
            instance: id,
            _marker: PhantomData,
        })
    }
}

/// A typed handle to an exported function, called through a generated
/// adapter with the fixed signature `(args_ptr, results_ptr)`.
pub struct TypedFunc<P, R> {
    table_index: u32,
    instance: u32,
    /// `WebAssembly.promising(adapter)`, for `call_async`.
    promising: js_sys::Function,
    _marker: PhantomData<fn(P) -> R>,
}

impl<P, R> Clone for TypedFunc<P, R> {
    fn clone(&self) -> Self {
        Self {
            table_index: self.table_index,
            instance: self.instance,
            promising: self.promising.clone(),
            _marker: PhantomData,
        }
    }
}

impl<P: Lower, R: Lift> TypedFunc<P, R> {
    /// Call the export synchronously. Works from inside host functions too
    /// (pass their context), as long as the export's instance isn't already
    /// on the stack.
    ///
    /// A trap, including a host function failing, can't be caught here: it
    /// unwinds through Rust as a JS exception. Use [`Self::call_async`] to
    /// get traps and host errors back as `Err`.
    #[inline]
    pub fn call(&self, mut store: impl AsContextMut, params: P) -> Result<R> {
        let store = store.as_context_mut().0;
        store.host.enter_instance(self.instance)?;
        let _entered = host_func::enter(store);
        let mut cx = LowerCx::default();
        let mut args = Scratch::new(P::SIZE);
        let mut res = Scratch::new(R::SIZE);
        let (a, r) = (args.ptr(), res.ptr());
        // SAFETY: scratch buffers are 8-aligned and large enough; the adapter
        // was generated for exactly this export's type, which matches P/R,
        // and its core type is (i32, i32) -> ().
        unsafe {
            params.store(a, &mut cx);
            let f =
                core::mem::transmute::<usize, extern "C" fn(i32, i32)>(self.table_index as usize);
            f(a as i32, r as i32);
            drop(cx);
            store.host.leave_instance(self.instance);
            Ok(R::load(r))
        }
    }

    /// Call through `WebAssembly.promising`, so the guest may suspend on
    /// async host functions (JSPI) while the event loop keeps running.
    ///
    /// Guest traps come back as `Err(Error::Trap)` instead of unwinding
    /// through Rust, and a failed host function's own error (e.g.
    /// [`Error::Host`], [`Error::Exit`]) is returned as-is. That makes this
    /// the safe entry point for untrusted guests, at the cost of a JS
    /// boundary and a promise per call (use [`Self::call`] on hot paths
    /// that never suspend).
    pub async fn call_async(&self, mut store: impl AsContextMut, params: P) -> Result<R> {
        let store = store.as_context_mut().0;
        store.host.enter_instance(self.instance)?;
        store.host.trap = None;
        let _entered = host_func::enter(store);
        let mut cx = LowerCx::default();
        // Heap buffers: they must outlive suspension points.
        let mut args = vec![0u64; (P::SIZE as usize).div_ceil(8).max(1)];
        let mut res = vec![0u64; (R::SIZE as usize).div_ceil(8).max(1)];
        let (a, r) = (args.as_mut_ptr() as *mut u8, res.as_mut_ptr() as *mut u8);
        // SAFETY: as in `call`; `params`, `cx` and both buffers live until
        // the promise settles.
        unsafe { params.store(a, &mut cx) };
        let settled = match self.promising.call2(
            &JsValue::NULL,
            &JsValue::from(a as u32),
            &JsValue::from(r as u32),
        ) {
            Ok(promise) => JsFuture::from(js_sys::Promise::from(promise)).await,
            Err(e) => Err(e),
        };
        // Other stores may have run while we were suspended.
        let _again = host_func::enter(store);
        store.host.leave_instance(self.instance);
        if let Err(e) = settled {
            store.host.poison();
            return Err(store.host.trap.take().unwrap_or_else(|| trap_error(e)));
        }
        drop(cx);
        drop(params);
        Ok(unsafe { R::load(r) })
    }
}

/// A scalar-only function handle with no adapter in between (see
/// [`Instance::get_direct_func`]).
pub struct DirectFunc<P, R> {
    table_index: u32,
    instance: u32,
    _marker: PhantomData<fn(P) -> R>,
}

impl<P, R> Clone for DirectFunc<P, R> {
    fn clone(&self) -> Self {
        Self {
            table_index: self.table_index,
            instance: self.instance,
            _marker: PhantomData,
        }
    }
}

impl<P: typed::DirectCall<R>, R> DirectFunc<P, R> {
    #[inline]
    pub fn call(&self, mut store: impl AsContextMut, params: P) -> Result<R> {
        let store = store.as_context_mut().0;
        store.host.enter_instance(self.instance)?;
        let _entered = host_func::enter(store);
        // SAFETY: get_direct_func checked the types and the direct strategy.
        let r = unsafe { params.call(self.table_index) };
        store.host.leave_instance(self.instance);
        Ok(r)
    }
}

/// An exported function whose type is only known at runtime, called with
/// [`Val`]s (mirrors `wasmtime::component::Func`).
///
/// It goes through the same generated adapter as a [`TypedFunc`]; only
/// converting values to and from the canonical layout is interpreted.
#[derive(Clone)]
pub struct Func {
    table_index: u32,
    instance: u32,
    promising: js_sys::Function,
    codec: Rc<values::FuncCodec>,
}

impl Func {
    /// The function's type, with names.
    pub fn ty(&self) -> &FuncType {
        &self.codec.ty
    }

    /// Parameter names and types.
    pub fn params(&self) -> &[(String, Type)] {
        &self.codec.ty.params
    }

    /// Result types.
    pub fn results(&self) -> &[Type] {
        &self.codec.ty.results
    }

    fn check_results(&self, results: &mut [Val]) -> Result<()> {
        if results.len() != self.codec.results.len() {
            return Err(Error::TypeMismatch {
                name: "results".into(),
                detail: format!(
                    "expected {} result slots, got {}",
                    self.codec.results.len(),
                    results.len()
                ),
            });
        }
        Ok(())
    }

    /// Call synchronously, writing results into `results` (which must have
    /// one slot per result; their current contents are replaced). Values
    /// that don't match the parameter types are an error before the guest
    /// runs. Traps behave as with [`TypedFunc::call`].
    pub fn call(
        &self,
        mut store: impl AsContextMut,
        params: &[Val],
        results: &mut [Val],
    ) -> Result<()> {
        self.check_results(results)?;
        let store = store.as_context_mut().0;
        let c = &self.codec;
        let mut cx = LowerCx::default();
        let mut args = Scratch::new(c.params_layout.0);
        let mut res = Scratch::new(c.results_layout.0);
        let (a, r) = (args.ptr(), res.ptr());
        // SAFETY: the buffers fit the tuples; the strings and lists written
        // point into `params` and `cx`, which outlive the call.
        unsafe { values::FuncCodec::store(&c.params, params, a, &mut cx)? };
        store.host.enter_instance(self.instance)?;
        let _entered = host_func::enter(store);
        unsafe {
            let f =
                core::mem::transmute::<usize, extern "C" fn(i32, i32)>(self.table_index as usize);
            f(a as i32, r as i32);
        }
        store.host.leave_instance(self.instance);
        drop(cx);
        unsafe { values::FuncCodec::load(&c.results, r, results) };
        Ok(())
    }

    /// Call through `WebAssembly.promising`; see [`TypedFunc::call_async`].
    pub async fn call_async(
        &self,
        mut store: impl AsContextMut,
        params: &[Val],
        results: &mut [Val],
    ) -> Result<()> {
        self.check_results(results)?;
        let store = store.as_context_mut().0;
        let c = &self.codec;
        let mut cx = LowerCx::default();
        let mut args = vec![0u64; (c.params_layout.0 as usize).div_ceil(8).max(1)];
        let mut res = vec![0u64; (c.results_layout.0 as usize).div_ceil(8).max(1)];
        let (a, r) = (args.as_mut_ptr() as *mut u8, res.as_mut_ptr() as *mut u8);
        unsafe { values::FuncCodec::store(&c.params, params, a, &mut cx)? };
        store.host.enter_instance(self.instance)?;
        store.host.trap = None;
        let _entered = host_func::enter(store);
        let settled = match self.promising.call2(
            &JsValue::NULL,
            &JsValue::from(a as u32),
            &JsValue::from(r as u32),
        ) {
            Ok(promise) => JsFuture::from(js_sys::Promise::from(promise)).await,
            Err(e) => Err(e),
        };
        let _again = host_func::enter(store);
        store.host.leave_instance(self.instance);
        if let Err(e) = settled {
            store.host.poison();
            return Err(store.host.trap.take().unwrap_or_else(|| trap_error(e)));
        }
        drop(cx);
        unsafe { values::FuncCodec::load(&c.results, r, results) };
        Ok(())
    }
}
