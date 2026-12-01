//! Native backend: the same API as the browser's `web::runtime`, implemented on
//! wasmtime.
//!
//! Most of it is a thin wrapper. The differences come from wasmtime:
//!
//! - **Typed calls** use wasmtime's `ComponentType`/`Lower`/`Lift` traits
//!   (implemented for the same std types, and by `bindgen!` and `flags!`
//!   output), so typed signatures are written the same way.
//! - **Threads:** host closures must be `Send + Sync` and async host futures
//!   `Send`; async calls need `T: Send`.
//! - **Async:** wasmtime runs async host functions only under `call_async`,
//!   and a sync `call` can't be made from inside a `call_async`. Imports
//!   linked from another instance with [`Linker::define_instance_exports`]
//!   are forwarded by async host functions, so instances using them must be
//!   called with `call_async`.
//! - **Not supported natively:** resource types defined by one component and
//!   imported by another through the linker, and components that re-export
//!   their imports (wasmtime rejects them).
//!
//! Store data is wrapped in a [`Data`] so the backend can keep its own
//! per-store state (and implement wasmtime-wasi's view for WASI).

#[cfg(unix)]
mod stacks;
mod values;
pub mod wasi;

use std::collections::HashSet;

pub use values::Val;
use wasmtime::component as wc;

use crate::shared::error::{Error, Result};
pub use crate::shared::types::{FuncType, Type};

/// Convert a wasmtime error back into ours, recovering errors that host
/// functions returned.
pub(crate) fn from_wasmtime(e: wasmtime::Error) -> Error {
    let e = match e.downcast::<Error>() {
        Ok(ours) => return ours,
        Err(e) => e,
    };
    if let Some(exit) = e.downcast_ref::<wasmtime_wasi::I32Exit>() {
        return Error::Exit(exit.0);
    }
    if let Some(trap) = e.downcast_ref::<wasmtime::Trap>() {
        return Error::Trap(trap.to_string());
    }
    let msg = format!("{e:#}");
    if msg.contains("matching implementation was not found") || msg.contains("was not found") {
        return Error::UnresolvedImport { name: msg };
    }
    if msg.contains("type mismatch") || msg.contains("expected") && msg.contains("found") {
        return Error::TypeMismatch {
            name: String::new(),
            detail: msg,
        };
    }
    Error::Trap(msg)
}

pub(crate) fn to_wasmtime(e: Error) -> wasmtime::Error {
    wasmtime::Error::new(e)
}

#[derive(Clone, Debug, Default)]
pub struct Config {}

/// Shared configuration and compiled code. Cheap to clone.
#[derive(Clone)]
pub struct Engine {
    inner: wasmtime::Engine,
}

impl Engine {
    pub fn new(_config: &Config) -> Result<Self> {
        let mut cfg = wasmtime::Config::new();
        cfg.wasm_component_model(true);
        // Matches the browser backend: component-model async isn't
        // supported yet.
        cfg.concurrency_support(false);
        // Nested `call_async`s (forwarded imports) would otherwise map a new
        // fiber stack per call.
        #[cfg(unix)]
        cfg.with_host_stack(std::sync::Arc::new(stacks::PooledStacks::default()));
        let inner = wasmtime::Engine::new(&cfg).map_err(from_wasmtime)?;
        Ok(Self { inner })
    }

    /// The wasmtime engine underneath.
    pub fn wasmtime(&self) -> &wasmtime::Engine {
        &self.inner
    }
}

/// Store data: the user's `T` plus the backend's own state.
pub struct Data<T> {
    pub(crate) user: T,
    /// Components of this store's instances, by [`Instance`] id.
    components: Vec<wc::Component>,
    /// Per instance: whether the host has entered it (and not returned).
    /// The component model forbids re-entering an instance on the stack;
    /// wasmtime doesn't check host → guest calls made from host functions.
    on_stack: Vec<bool>,
}

impl<T> Data<T> {
    fn enter(&mut self, id: u32) -> Result<()> {
        let slot = &mut self.on_stack[id as usize];
        if *slot {
            return Err(Error::Trap(
                "cannot enter a component instance that is already on the stack".into(),
            ));
        }
        *slot = true;
        Ok(())
    }

    fn leave(&mut self, id: u32) {
        self.on_stack[id as usize] = false;
    }
}

/// Owns instances and the user's `T`.
pub struct Store<T: 'static> {
    inner: wasmtime::Store<Data<T>>,
}

impl<T: 'static> Store<T> {
    pub fn new(engine: &Engine, data: T) -> Self {
        Self {
            inner: wasmtime::Store::new(
                &engine.inner,
                Data {
                    user: data,
                    components: Vec::new(),
                    on_stack: Vec::new(),
                },
            ),
        }
    }

    pub fn data(&self) -> &T {
        &self.inner.data().user
    }

    pub fn data_mut(&mut self) -> &mut T {
        &mut self.inner.data_mut().user
    }
}

/// Shared access to a store.
pub struct StoreContext<'a, T: 'static>(pub(crate) wasmtime::StoreContext<'a, Data<T>>);

/// Exclusive access to a store: its data, and calls into its instances.
pub struct StoreContextMut<'a, T: 'static>(pub(crate) wasmtime::StoreContextMut<'a, Data<T>>);

impl<T: 'static> StoreContext<'_, T> {
    pub fn data(&self) -> &T {
        &self.0.data().user
    }
}

impl<T: 'static> StoreContextMut<'_, T> {
    pub fn data(&self) -> &T {
        &self.0.data().user
    }

    pub fn data_mut(&mut self) -> &mut T {
        &mut self.0.data_mut().user
    }
}

pub trait AsContext {
    type Data: 'static;
    fn as_context(&self) -> StoreContext<'_, Self::Data>;
}

pub trait AsContextMut: AsContext {
    fn as_context_mut(&mut self) -> StoreContextMut<'_, Self::Data>;
}

impl<T: 'static> AsContext for Store<T> {
    type Data = T;
    fn as_context(&self) -> StoreContext<'_, T> {
        StoreContext(wasmtime::AsContext::as_context(&self.inner))
    }
}

impl<T: 'static> AsContextMut for Store<T> {
    fn as_context_mut(&mut self) -> StoreContextMut<'_, T> {
        StoreContextMut(wasmtime::AsContextMut::as_context_mut(&mut self.inner))
    }
}

impl<T: 'static> AsContext for StoreContext<'_, T> {
    type Data = T;
    fn as_context(&self) -> StoreContext<'_, T> {
        StoreContext(wasmtime::AsContext::as_context(&self.0))
    }
}

impl<T: 'static> AsContext for StoreContextMut<'_, T> {
    type Data = T;
    fn as_context(&self) -> StoreContext<'_, T> {
        StoreContext(wasmtime::AsContext::as_context(&self.0))
    }
}

impl<T: 'static> AsContextMut for StoreContextMut<'_, T> {
    fn as_context_mut(&mut self) -> StoreContextMut<'_, T> {
        StoreContextMut(wasmtime::AsContextMut::as_context_mut(&mut self.0))
    }
}

impl<C: AsContext + ?Sized> AsContext for &C {
    type Data = C::Data;
    fn as_context(&self) -> StoreContext<'_, C::Data> {
        (**self).as_context()
    }
}

impl<C: AsContext + ?Sized> AsContext for &mut C {
    type Data = C::Data;
    fn as_context(&self) -> StoreContext<'_, C::Data> {
        (**self).as_context()
    }
}

impl<C: AsContextMut + ?Sized> AsContextMut for &mut C {
    fn as_context_mut(&mut self) -> StoreContextMut<'_, C::Data> {
        (**self).as_context_mut()
    }
}

/// A compiled component, ready to instantiate any number of times.
#[derive(Clone)]
pub struct Component {
    inner: wc::Component,
    engine: Engine,
}

impl Component {
    /// Compile a component binary.
    pub fn new(engine: &Engine, bytes: &[u8]) -> Result<Self> {
        let inner = wc::Component::new(&engine.inner, bytes)
            .map_err(|e| Error::InvalidComponent(format!("{e:#}")))?;
        Ok(Self {
            inner,
            engine: engine.clone(),
        })
    }

    /// Read and compile a component file.
    pub fn from_file(engine: &Engine, path: impl AsRef<std::path::Path>) -> Result<Self> {
        let bytes = std::fs::read(path.as_ref())
            .map_err(|e| Error::InvalidComponent(format!("{}: {e}", path.as_ref().display())))?;
        Self::new(engine, &bytes)
    }

    /// The component's exported functions, named as [`Instance::get_func`]
    /// accepts them, with their types.
    pub fn exports(&self) -> Vec<(String, FuncType)> {
        let mut out = Vec::new();
        let ty = self.inner.component_type();
        for (name, item) in ty.exports(&self.engine.inner) {
            collect_funcs(&self.engine.inner, None, "", name, &item.ty, &mut out);
        }
        out
    }

    /// The functions the component imports: `(interface or root name,
    /// function path, type)`. A root-level function import has an empty path.
    pub fn imports(&self) -> Vec<(String, String, FuncType)> {
        let mut out = Vec::new();
        let ty = self.inner.component_type();
        for (name, item) in ty.imports(&self.engine.inner) {
            let mut funcs = Vec::new();
            match &item.ty {
                wc::types::ComponentItem::ComponentFunc(f) => {
                    out.push((name.to_string(), String::new(), values::func_type(f)));
                    continue;
                }
                _ => collect_funcs(&self.engine.inner, Some(name), "", "", &item.ty, &mut funcs),
            }
            for (full, ty) in funcs {
                let path = full
                    .split_once('#')
                    .map(|(_, p)| p.to_string())
                    .unwrap_or(full);
                out.push((name.to_string(), path, ty));
            }
        }
        out
    }
}

/// Walk a component item, collecting functions as `(full name, type)`.
fn collect_funcs(
    engine: &wasmtime::Engine,
    interface: Option<&str>,
    prefix: &str,
    name: &str,
    item: &wc::types::ComponentItem,
    out: &mut Vec<(String, FuncType)>,
) {
    use wc::types::ComponentItem as I;
    match item {
        I::ComponentFunc(f) => {
            let path = format!("{prefix}{name}");
            let full = match interface {
                Some(i) => format!("{i}#{path}"),
                None => path,
            };
            out.push((full, values::func_type(f)));
        }
        I::ComponentInstance(inst) => {
            let (iface, prefix) = match interface {
                None => (name.to_string(), String::new()),
                Some(i) if name.is_empty() => (i.to_string(), String::new()),
                Some(i) => (i.to_string(), format!("{prefix}{name}/")),
            };
            for (n, it) in inst.exports(engine) {
                collect_funcs(engine, Some(&iface), &prefix, n, &it.ty, out);
            }
        }
        _ => {}
    }
}

/// An instantiated component.
#[derive(Clone, Copy, Debug)]
pub struct Instance {
    inner: wc::Instance,
    id: u32,
}

fn split_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once('#') {
        Some((i, f)) => (Some(i), f),
        None => (None, name),
    }
}

impl Instance {
    /// The export index of `"<iface>#<a/b/f>"` or a root `"f"`.
    fn export_index<T: 'static>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        name: &str,
    ) -> Result<wc::ComponentExportIndex> {
        let (iface, path) = split_name(name);
        let missing = || Error::UnresolvedImport { name: name.into() };
        let mut parent = match iface {
            Some(i) => Some(
                self.inner
                    .get_export_index(&mut store.0, None, i)
                    .ok_or_else(missing)?,
            ),
            None => None,
        };
        let parts: Vec<&str> = path.split('/').collect();
        let (last, dirs) = parts.split_last().expect("non-empty");
        for d in dirs {
            parent = Some(
                self.inner
                    .get_export_index(&mut store.0, parent.as_ref(), d)
                    .ok_or_else(missing)?,
            );
        }
        self.inner
            .get_export_index(&mut store.0, parent.as_ref(), last)
            .ok_or_else(missing)
    }

    /// Look up an exported function. `name` is either a root-level function
    /// (`"greet"`) or `"<interface>#<func>"` (`"my:app/api@1.0.0#greet"`).
    pub fn get_typed_func<P, R>(
        &self,
        mut store: impl AsContextMut,
        name: &str,
    ) -> Result<TypedFunc<P, R>>
    where
        P: wc::ComponentNamedList + wc::Lower + Send + Sync,
        R: wc::ComponentNamedList + wc::Lift + Send + Sync + 'static,
    {
        let mut store = store.as_context_mut();
        let idx = self.export_index(&mut store, name)?;
        let func = self
            .inner
            .get_func(&mut store.0, idx)
            .ok_or_else(|| Error::UnresolvedImport { name: name.into() })?;
        let inner = func
            .typed::<P, R>(&store.0)
            .map_err(|e| Error::TypeMismatch {
                name: name.into(),
                detail: format!("{e:#}"),
            })?;
        Ok(TypedFunc {
            inner,
            instance: self.id,
        })
    }

    /// Like [`Self::get_typed_func`]; natively there's no separate fast path
    /// for scalar-only functions.
    pub fn get_direct_func<P, R>(
        &self,
        store: impl AsContextMut,
        name: &str,
    ) -> Result<DirectFunc<P, R>>
    where
        P: wc::ComponentNamedList + wc::Lower + Send + Sync,
        R: wc::ComponentNamedList + wc::Lift + Send + Sync + 'static,
    {
        self.get_typed_func(store, name)
    }

    /// Look up an exported function whose type is only known at runtime.
    pub fn get_func(&self, mut store: impl AsContextMut, name: &str) -> Result<Func> {
        let mut store = store.as_context_mut();
        let idx = self.export_index(&mut store, name)?;
        let inner = self
            .inner
            .get_func(&mut store.0, idx)
            .ok_or_else(|| Error::UnresolvedImport { name: name.into() })?;
        let ty = values::func_type(&inner.ty(&store.0));
        Ok(Func {
            inner,
            ty,
            instance: self.id,
        })
    }

    /// The names of this instance's exported functions, with their types.
    pub fn exports<T: 'static>(&self, store: impl AsContext<Data = T>) -> Vec<(String, FuncType)> {
        let store = store.as_context();
        let c = store.0.data().components[self.id as usize].clone();
        let engine = store.0.engine().clone();
        Component {
            inner: c,
            engine: Engine { inner: engine },
        }
        .exports()
    }
}

/// A typed handle to an exported function.
pub struct TypedFunc<P, R> {
    inner: wc::TypedFunc<P, R>,
    instance: u32,
}

impl<P, R> Clone for TypedFunc<P, R> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner,
            instance: self.instance,
        }
    }
}

impl<P, R> TypedFunc<P, R>
where
    P: wc::ComponentNamedList + wc::Lower + Send + Sync,
    R: wc::ComponentNamedList + wc::Lift + Send + Sync + 'static,
{
    /// Call synchronously. Not possible from inside a `call_async` (for
    /// example from a host function), or when the instance uses async host
    /// functions.
    pub fn call(&self, mut store: impl AsContextMut, params: P) -> Result<R> {
        let mut store = store.as_context_mut();
        store.0.data_mut().enter(self.instance)?;
        let r = self.inner.call(&mut store.0, params);
        store.0.data_mut().leave(self.instance);
        r.map_err(from_wasmtime)
    }

    /// Call on a wasmtime fiber, so the guest may suspend on async host
    /// functions. Traps and host errors come back as `Err`.
    pub async fn call_async(
        &self,
        mut store: impl AsContextMut<Data: Send>,
        params: P,
    ) -> Result<R> {
        let mut store = store.as_context_mut();
        store.0.data_mut().enter(self.instance)?;
        let r = self.inner.call_async(&mut store.0, params).await;
        store.0.data_mut().leave(self.instance);
        r.map_err(from_wasmtime)
    }
}

/// See [`Instance::get_direct_func`].
pub type DirectFunc<P, R> = TypedFunc<P, R>;

/// An exported function whose type is only known at runtime, called with
/// [`Val`]s.
#[derive(Clone)]
pub struct Func {
    inner: wc::Func,
    ty: FuncType,
    instance: u32,
}

impl Func {
    pub fn ty(&self) -> &FuncType {
        &self.ty
    }

    pub fn params(&self) -> &[(String, Type)] {
        &self.ty.params
    }

    pub fn results(&self) -> &[Type] {
        &self.ty.results
    }

    pub fn call(
        &self,
        mut store: impl AsContextMut,
        params: &[Val],
        results: &mut [Val],
    ) -> Result<()> {
        let mut store = store.as_context_mut();
        let p = values::to_wasmtime_all(params)?;
        let mut r = vec![wc::Val::Bool(false); results.len()];
        store.0.data_mut().enter(self.instance)?;
        let done = self.inner.call(&mut store.0, &p, &mut r);
        store.0.data_mut().leave(self.instance);
        done.map_err(from_wasmtime)?;
        values::from_wasmtime_into(r, results)
    }

    pub async fn call_async(
        &self,
        mut store: impl AsContextMut<Data: Send>,
        params: &[Val],
        results: &mut [Val],
    ) -> Result<()> {
        let mut store = store.as_context_mut();
        let p = values::to_wasmtime_all(params)?;
        let mut r = vec![wc::Val::Bool(false); results.len()];
        store.0.data_mut().enter(self.instance)?;
        let done = self.inner.call_async(&mut store.0, &p, &mut r).await;
        store.0.data_mut().leave(self.instance);
        done.map_err(from_wasmtime)?;
        values::from_wasmtime_into(r, results)
    }
}

/// Resolves imports against host functions and previously instantiated
/// components (semver matching is wasmtime's).
pub struct Linker<T: 'static> {
    inner: wc::Linker<Data<T>>,
    engine: Engine,
    defined: HashSet<(Option<String>, String)>,
    types: HashSet<(Option<String>, String)>,
    wasi_stubs: bool,
}

/// Defines functions in the root namespace or in one interface.
pub struct LinkerInstance<'a, T: 'static> {
    linker: &'a mut Linker<T>,
    interface: Option<String>,
}

impl<T: 'static> LinkerInstance<'_, T> {
    fn with<X>(
        &mut self,
        name: &str,
        f: impl FnOnce(&mut wc::LinkerInstance<'_, Data<T>>, &str) -> wasmtime::Result<X>,
    ) -> Result<()> {
        let key = (self.interface.clone(), name.to_string());
        if !self.linker.defined.insert(key) {
            let full = match &self.interface {
                Some(i) => format!("{i}#{name}"),
                None => name.to_string(),
            };
            return Err(Error::AlreadyDefined(full));
        }
        let (dirs, leaf) = match name.rsplit_once('/') {
            Some((d, l)) => (d.split('/').collect::<Vec<_>>(), l),
            None => (vec![], name),
        };
        let mut root = self.linker.inner.root();
        let mut inst = match &self.interface {
            Some(i) => root.instance(i).map_err(from_wasmtime)?,
            None => root,
        };
        for d in dirs {
            inst = inst.into_instance(d).map_err(from_wasmtime)?;
        }
        f(&mut inst, leaf).map_err(from_wasmtime)?;
        Ok(())
    }

    /// Define a host function; see the browser backend's docs. Natively the
    /// closure must be `Send + Sync`.
    pub fn func_wrap<P, R, F>(&mut self, name: &str, f: F) -> Result<&mut Self>
    where
        P: wc::ComponentNamedList + wc::Lift + 'static,
        R: wc::ComponentNamedList + wc::Lower + 'static,
        F: Fn(StoreContextMut<'_, T>, P) -> Result<R> + Send + Sync + 'static,
    {
        self.with(name, |inst, leaf| {
            inst.func_wrap(
                leaf,
                move |cx: wasmtime::StoreContextMut<'_, Data<T>>, p: P| {
                    f(StoreContextMut(cx), p).map_err(to_wasmtime)
                },
            )
        })?;
        Ok(self)
    }

    /// Define an async host function. Natively the future must be `Send`,
    /// and callers must enter with `call_async`.
    pub fn func_wrap_async<P, R, F>(&mut self, name: &str, f: F) -> Result<&mut Self>
    where
        T: Send,
        P: wc::ComponentNamedList + wc::Lift + 'static,
        R: wc::ComponentNamedList + wc::Lower + 'static,
        F: for<'a> Fn(
                StoreContextMut<'a, T>,
                P,
            ) -> Box<dyn std::future::Future<Output = Result<R>> + Send + 'a>
            + Send
            + Sync
            + 'static,
    {
        let f = std::sync::Arc::new(f);
        self.with(name, |inst, leaf| {
            inst.func_wrap_async(
                leaf,
                move |cx: wasmtime::StoreContextMut<'_, Data<T>>, p: P| {
                    let fut = Box::into_pin(f(StoreContextMut(cx), p));
                    Box::new(async move { fut.await.map_err(to_wasmtime) })
                },
            )
        })?;
        Ok(self)
    }

    /// Define a host function on dynamic [`Val`]s.
    pub fn func_new<F>(&mut self, name: &str, f: F) -> Result<&mut Self>
    where
        F: Fn(StoreContextMut<'_, T>, &[Val], &mut [Val]) -> Result<()> + Send + Sync + 'static,
    {
        self.with(name, |inst, leaf| {
            inst.func_new(leaf, move |cx, _ty, params, results| {
                let p = values::from_wasmtime_all(params).map_err(to_wasmtime)?;
                let mut r: Vec<Val> = (0..results.len()).map(|_| Val::Bool(false)).collect();
                f(StoreContextMut(cx), &p, &mut r).map_err(to_wasmtime)?;
                for (slot, v) in results.iter_mut().zip(r) {
                    *slot = values::to_wasmtime(v).map_err(to_wasmtime)?;
                }
                Ok(())
            })
        })?;
        Ok(self)
    }

    /// The async form of [`Self::func_new`].
    pub fn func_new_async<F>(&mut self, name: &str, f: F) -> Result<&mut Self>
    where
        T: Send,
        F: for<'a> Fn(
                StoreContextMut<'a, T>,
                &'a [Val],
                &'a mut [Val],
            ) -> Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>
            + Send
            + Sync
            + 'static,
    {
        let f = std::sync::Arc::new(f);
        self.with(name, |inst, leaf| {
            inst.func_new_async(leaf, move |cx, _ty, params, results| {
                let f = f.clone();
                Box::new(async move {
                    let p = values::from_wasmtime_all(params).map_err(to_wasmtime)?;
                    let mut r: Vec<Val> = (0..results.len()).map(|_| Val::Bool(false)).collect();
                    Box::into_pin(f(StoreContextMut(cx), &p, &mut r))
                        .await
                        .map_err(to_wasmtime)?;
                    for (slot, v) in results.iter_mut().zip(r) {
                        *slot = values::to_wasmtime(v).map_err(to_wasmtime)?;
                    }
                    Ok(())
                })
            })
        })?;
        Ok(self)
    }

    /// Define a resource type implemented by the host, identified by `R`.
    pub fn resource<R: 'static>(
        &mut self,
        name: &str,
        dtor: impl Fn(&mut T, u32) + Send + Sync + 'static,
    ) -> Result<&mut Self> {
        let key = (self.interface.clone(), name.to_string());
        let fresh = self.linker.types.insert(key);
        if !fresh {
            return Err(Error::AlreadyDefined(format!(
                "resource {}#{name}",
                self.interface.as_deref().unwrap_or("")
            )));
        }
        let mut root = self.linker.inner.root();
        let mut inst = match &self.interface {
            Some(i) => root.instance(i).map_err(from_wasmtime)?,
            None => root,
        };
        inst.resource(name, wc::ResourceType::host::<R>(), move |mut cx, rep| {
            dtor(&mut cx.data_mut().user, rep);
            Ok(())
        })
        .map_err(from_wasmtime)?;
        Ok(self)
    }
}

impl<T: 'static> Linker<T> {
    pub fn new(engine: &Engine) -> Self {
        let mut inner = wc::Linker::new(&engine.inner);
        // Same as the browser: a later definition is an error.
        inner.allow_shadowing(false);
        Self {
            inner,
            engine: engine.clone(),
            defined: HashSet::new(),
            types: HashSet::new(),
            wasi_stubs: false,
        }
    }

    pub fn root(&mut self) -> LinkerInstance<'_, T> {
        LinkerInstance {
            linker: self,
            interface: None,
        }
    }

    /// Functions of the interface `name` (e.g. `"my:host/log@1.0.0"`).
    pub fn instance(&mut self, name: &str) -> Result<LinkerInstance<'_, T>> {
        if crate::shared::wit::InterfaceName::parse(name).is_none() {
            return Err(Error::InvalidComponent(format!(
                "`{name}` is not an interface name (ns:pkg/iface[@x.y.z])"
            )));
        }
        Ok(LinkerInstance {
            linker: self,
            interface: Some(name.into()),
        })
    }

    pub fn is_defined(&self, interface: Option<&str>, name: &str) -> bool {
        self.defined
            .contains(&(interface.map(str::to_string), name.to_string()))
    }

    pub fn is_type_defined(&self, interface: Option<&str>, name: &str) -> bool {
        self.types
            .contains(&(interface.map(str::to_string), name.to_string()))
    }

    /// Satisfy every import nothing else provides with a function that traps
    /// if it's called (natively this covers all imports, not only `wasi:*`).
    pub fn allow_wasi_stubs(&mut self) -> &mut Self {
        self.wasi_stubs = true;
        self
    }

    /// Make every exported function of `instance` available to later
    /// instantiations. Natively each one is forwarded by an async host
    /// function, so importers must be called with `call_async`; exported
    /// resource types aren't forwarded.
    pub fn define_instance_exports(
        &mut self,
        store: impl AsContext<Data = T>,
        instance: &Instance,
    ) -> Result<()>
    where
        T: Send,
    {
        let store = store.as_context();
        let component = store.0.data().components[instance.id as usize].clone();
        let c = Component {
            inner: component,
            engine: self.engine.clone(),
        };
        let inst = instance.inner;
        for (full, _) in c.exports() {
            let (iface, path) = split_name(&full);
            let iface = iface.map(str::to_string);
            let path = path.to_string();
            let full2: std::sync::Arc<str> = full.as_str().into();
            let mut li = LinkerInstance {
                linker: self,
                interface: iface,
            };
            // Resolved on the first call (`get_func` needs a mutable store).
            let cached = std::sync::Arc::new(std::sync::OnceLock::<wc::Func>::new());
            li.with(&path, move |linker_inst, leaf| {
                linker_inst.func_new_async(leaf, move |mut cx, _ty, params, results| {
                    let full = full2.clone();
                    let cached = cached.clone();
                    Box::new(async move {
                        let func = match cached.get() {
                            Some(f) => *f,
                            None => {
                                let idx = Instance { inner: inst, id: 0 }
                                    .export_index(
                                        &mut StoreContextMut(
                                            wasmtime::AsContextMut::as_context_mut(&mut cx),
                                        ),
                                        &full,
                                    )
                                    .map_err(to_wasmtime)?;
                                let f = inst.get_func(&mut cx, idx).ok_or_else(|| {
                                    wasmtime::Error::msg(format!("no export {full}"))
                                })?;
                                *cached.get_or_init(|| f)
                            }
                        };
                        func.call_async(&mut cx, params, results).await
                    })
                })
            })?;
        }
        Ok(())
    }

    pub async fn instantiate_async(
        &self,
        mut store: impl AsContextMut<Data = T>,
        component: &Component,
    ) -> Result<Instance>
    where
        T: Send,
    {
        let mut store = store.as_context_mut();
        let inner = if self.wasi_stubs {
            let mut l = self.inner.clone();
            l.define_unknown_imports_as_traps(&component.inner)
                .map_err(from_wasmtime)?;
            l.instantiate_async(&mut store.0, &component.inner).await
        } else {
            self.inner
                .instantiate_async(&mut store.0, &component.inner)
                .await
        }
        .map_err(from_wasmtime)?;
        let data = store.0.data_mut();
        data.components.push(component.inner.clone());
        data.on_stack.push(false);
        Ok(Instance {
            inner,
            id: data.components.len() as u32 - 1,
        })
    }
}

/// Host-side resource handles. `Resource<R>` covers both `own` and `borrow`
/// natively, so `Borrow<R>` is the same type.
pub use wc::{Resource, ResourceAny};
pub type Borrow<R> = wc::Resource<R>;
pub type BorrowAny = wc::ResourceAny;
