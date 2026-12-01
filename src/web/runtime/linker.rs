//! Dynamic linking: resolving a component's imports against Rust host
//! functions and other instances' exports, by interface name with semver.

use std::collections::HashMap;
use std::rc::Rc;

use js_sys::{Object, Reflect, WebAssembly};
use wasm_bindgen::JsValue;

use super::host_abi::Lift;
use super::host_abi::Lower;
use super::host_func::{self, HostFuncDef};
use super::*;
use crate::shared::wit::InterfaceName;
use crate::web::compile::decompose::{Builtin, Initializer, LoweredImport, ResourceRef};
use crate::web::compile::fact::shim;

enum Provider<T> {
    Host(Rc<HostFuncDef<T>>),
    /// Export `export` of instance `instance` in the store this linker is
    /// used with.
    Export {
        instance: u32,
        export: usize,
    },
}

impl<T> Clone for Provider<T> {
    fn clone(&self) -> Self {
        match self {
            Provider::Host(h) => Provider::Host(h.clone()),
            Provider::Export { instance, export } => Provider::Export {
                instance: *instance,
                export: *export,
            },
        }
    }
}

/// Resolves imports against host functions and previously instantiated
/// components.
///
/// Interface names are matched exactly first. Failing that, the newest
/// semver-compatible provider is used (an import of `ns:pkg/iface@1.2.0` is
/// satisfied by `@1.4.1`, but not by `@2.0.0` or `@1.1.0`).
pub struct Linker<T> {
    interfaces: HashMap<String, HashMap<String, Provider<T>>>,
    root: HashMap<String, Provider<T>>,
    /// Resource types by interface ("" = root) and name.
    resource_types: HashMap<String, HashMap<String, TypeProvider<T>>>,
    /// Satisfy any otherwise-unresolved `wasi:*` import with a stub that
    /// traps (naming the function) if it's ever called.
    wasi_stubs: bool,
}

enum TypeProvider<T> {
    /// A guest-defined type already in the store.
    Store(u32),
    /// A host-defined type, created in a store on first use.
    Host {
        type_id: std::any::TypeId,
        dtor: Rc<dyn Fn(&mut T, u32)>,
    },
}

impl<T> Clone for TypeProvider<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Store(t) => Self::Store(*t),
            Self::Host { type_id, dtor } => Self::Host {
                type_id: *type_id,
                dtor: dtor.clone(),
            },
        }
    }
}

/// Defines functions in the root namespace or in one interface.
pub struct LinkerInstance<'a, T> {
    linker: &'a mut Linker<T>,
    interface: Option<String>,
}

impl<T: 'static> LinkerInstance<'_, T> {
    /// Define a host function. The closure gets the store's context and the
    /// lifted parameter tuple, and returns the result tuple.
    ///
    /// Through the context it can use the store's data and call exports of
    /// other instances (not of the instance calling it, which is on the
    /// stack). Returning `Err` traps the calling guest; the call that
    /// entered the guest ([`super::TypedFunc::call_async`]) returns the
    /// error.
    ///
    /// ```ignore
    /// linker.instance("my:app/log@1.0.0")?.func_wrap(
    ///     "write",
    ///     |mut cx: StoreContextMut<'_, MyState>, (msg,): (String,)| {
    ///         cx.data_mut().lines.push(msg);
    ///         Ok(())
    ///     },
    /// )?;
    /// ```
    pub fn func_wrap<P, R, F>(&mut self, name: &str, f: F) -> Result<&mut Self>
    where
        P: ValTypes + Lift,
        R: ValTypes + Lower + 'static,
        F: Fn(StoreContextMut<'_, T>, P) -> Result<R> + 'static,
    {
        let def = Provider::Host(Rc::new(HostFuncDef::wrap(f)));
        self.linker.insert(self.interface.as_deref(), name, def)?;
        Ok(self)
    }

    /// Define an async host function. While its future is pending, the
    /// calling guest is suspended (JSPI) and the event loop keeps going. The
    /// future may hold the store context across `.await`s.
    ///
    /// Guests that may reach an async host function must be entered with
    /// [`super::TypedFunc::call_async`]; a plain `call` traps on suspension.
    ///
    /// ```ignore
    /// linker.instance("my:app/net@1.0.0")?.func_wrap_async(
    ///     "fetch-len",
    ///     |mut cx: StoreContextMut<'_, MyState>, (url,): (String,)| {
    ///         Box::new(async move {
    ///             let n = fetch_len(&url).await.map_err(Error::msg)?;
    ///             cx.data_mut().fetches += 1;
    ///             Ok((n,))
    ///         })
    ///     },
    /// )?;
    /// ```
    pub fn func_wrap_async<P, R, F>(&mut self, name: &str, f: F) -> Result<&mut Self>
    where
        P: ValTypes + Lift,
        R: ValTypes + Lower + 'static,
        F: for<'a> Fn(
                StoreContextMut<'a, T>,
                P,
            ) -> Box<dyn std::future::Future<Output = Result<R>> + 'a>
            + 'static,
    {
        let def = Provider::Host(Rc::new(HostFuncDef::wrap_async(f)));
        self.linker.insert(self.interface.as_deref(), name, def)?;
        Ok(self)
    }

    /// Shorthand for host functions that only need the store's data and
    /// can't fail.
    pub(crate) fn func_wrap_data<P, R>(
        &mut self,
        name: &str,
        f: impl Fn(&mut T, P) -> R + 'static,
    ) -> Result<&mut Self>
    where
        P: ValTypes + Lift,
        R: ValTypes + Lower + 'static,
    {
        self.func_wrap(name, move |mut cx: StoreContextMut<'_, T>, p| {
            Ok(f(cx.data_mut(), p))
        })
    }

    /// Shorthand for async host functions that only need the store's data
    /// before their first `.await`, and can't fail.
    pub(crate) fn func_wrap_async_data<P, R, Fut>(
        &mut self,
        name: &str,
        f: impl Fn(&mut T, P) -> Fut + 'static,
    ) -> Result<&mut Self>
    where
        P: ValTypes + Lift,
        R: ValTypes + Lower + 'static,
        Fut: std::future::Future<Output = R> + 'static,
    {
        self.func_wrap_async(name, move |mut cx: StoreContextMut<'_, T>, p| {
            let fut = f(cx.data_mut(), p);
            Box::new(async move { Ok(fut.await) })
        })
    }

    /// Define a resource type implemented by the host, identified by the Rust
    /// type `R` (used with [`super::Resource`] / [`super::Borrow`]).
    /// `dtor(data, rep)` runs when a guest drops its last own handle.
    pub fn resource<R: 'static>(
        &mut self,
        name: &str,
        dtor: impl Fn(&mut T, u32) + 'static,
    ) -> Result<&mut Self> {
        let p = TypeProvider::Host {
            type_id: std::any::TypeId::of::<R>(),
            dtor: Rc::new(dtor),
        };
        self.linker
            .insert_type(self.interface.as_deref(), name, p)?;
        Ok(self)
    }
}

impl<T: 'static> Linker<T> {
    pub fn new(_engine: &Engine) -> Self {
        Self {
            interfaces: HashMap::new(),
            root: HashMap::new(),
            resource_types: HashMap::new(),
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
        if InterfaceName::parse(name).is_none() {
            return Err(Error::InvalidComponent(format!(
                "`{name}` is not an interface name (ns:pkg/iface[@x.y.z])"
            )));
        }
        Ok(LinkerInstance {
            linker: self,
            interface: Some(name.into()),
        })
    }

    fn insert(&mut self, interface: Option<&str>, name: &str, p: Provider<T>) -> Result<()> {
        let map = match interface {
            Some(i) => self.interfaces.entry(i.into()).or_default(),
            None => &mut self.root,
        };
        if map.contains_key(name) {
            let full = interface.map_or(name.to_string(), |i| format!("{i}#{name}"));
            return Err(Error::AlreadyDefined(full));
        }
        map.insert(name.into(), p);
        Ok(())
    }

    /// Make every export of `instance` available to later instantiations
    /// in the same store.
    pub fn define_instance_exports(
        &mut self,
        store: impl AsContext<Data = T>,
        instance: &Instance,
    ) -> Result<()> {
        let store = store.as_context();
        let data = &store.0.instances[instance.id as usize];
        for (k, e) in data.plan.exports.iter().enumerate() {
            let p = Provider::Export {
                instance: instance.id,
                export: k,
            };
            self.insert(e.interface.as_deref(), &e.name, p)?;
        }
        for r in &data.plan.exported_resources {
            let ty = data.res_types[r.table as usize];
            self.insert_type(r.interface.as_deref(), &r.name, TypeProvider::Store(ty))?;
        }
        Ok(())
    }

    fn insert_type(
        &mut self,
        interface: Option<&str>,
        name: &str,
        p: TypeProvider<T>,
    ) -> Result<()> {
        let map = self
            .resource_types
            .entry(interface.unwrap_or_default().to_string())
            .or_default();
        if map.contains_key(name) {
            return Err(Error::AlreadyDefined(format!(
                "resource {}#{name}",
                interface.unwrap_or("")
            )));
        }
        map.insert(name.into(), p);
        Ok(())
    }

    /// Whether a resource type `interface#name` is defined.
    pub fn is_type_defined(&self, interface: Option<&str>, name: &str) -> bool {
        self.resource_types
            .get(interface.unwrap_or(""))
            .is_some_and(|m| m.contains_key(name))
    }

    /// Satisfy every `wasi:*` import that nothing else provides with a stub
    /// that traps, naming the function, if it's called. Components that
    /// import more of WASI than they use can then still run.
    pub fn allow_wasi_stubs(&mut self) -> &mut Self {
        self.wasi_stubs = true;
        self
    }

    fn stubbable(&self, imp: &LoweredImport) -> bool {
        self.wasi_stubs && imp.import.starts_with("wasi:")
    }

    /// The store resource type an imported resource resolves to.
    fn resolve_type(&self, import: &str, name: &str) -> Option<TypeProvider<T>> {
        if let Some(m) = self.resource_types.get(import) {
            return m.get(name).cloned();
        }
        let want = InterfaceName::parse(import)?;
        self.resource_types
            .iter()
            .filter_map(|(iface, m)| {
                let have = InterfaceName::parse(iface)?;
                have.satisfies(&want).then_some((have.version, m))
            })
            .max_by_key(|(v, _)| *v)
            .and_then(|(_, m)| m.get(name).cloned())
    }

    /// Whether `interface#name` (or root `name`) is already defined.
    pub fn is_defined(&self, interface: Option<&str>, name: &str) -> bool {
        match interface {
            Some(i) => self.interfaces.get(i).is_some_and(|m| m.contains_key(name)),
            None => self.root.contains_key(name),
        }
    }

    fn resolve(&self, imp: &LoweredImport) -> Option<Provider<T>> {
        if imp.func.is_empty() {
            return self.root.get(&imp.import).cloned();
        }
        if let Some(m) = self.interfaces.get(&imp.import) {
            return m.get(&imp.func).cloned();
        }
        let want = InterfaceName::parse(&imp.import)?;
        self.interfaces
            .iter()
            .filter_map(|(name, m)| {
                let have = InterfaceName::parse(name)?;
                have.satisfies(&want).then_some((have.version, m))
            })
            .max_by_key(|(v, _)| *v)
            .and_then(|(_, m)| m.get(&imp.func).cloned())
    }

    pub async fn instantiate_async(
        &self,
        mut store: impl AsContextMut<Data = T>,
        component: &Component,
    ) -> Result<Instance> {
        let store = store.as_context_mut().0;
        let plan = component.plan.clone();
        // The id the new instance will have: its imports' caller.
        let id = store.instances.len() as u32;
        // Fail fast, before compiling anything, if an import can't be satisfied.
        for imp in &plan.lowered_imports {
            if self.resolve(imp).is_none() && !self.stubbable(imp) {
                let name = if imp.func.is_empty() {
                    imp.import.clone()
                } else {
                    format!("{}#{}", imp.import, imp.func)
                };
                return Err(Error::UnresolvedImport { name });
            }
        }
        let modules = component.modules().await?;
        let mut core_exports: Vec<Object> = Vec::new();

        // Handle tables (one per subcomponent instance) and resource types.
        let res = &mut store.host.resources;
        let tables: Vec<u32> = (0..plan.num_component_instances)
            .map(|_| res.new_table())
            .collect();
        let defined: Vec<u32> = plan
            .defined_resources
            .iter()
            .map(|d| res.new_type(tables[d.instance as usize]))
            .collect();
        let mut res_types = Vec::with_capacity(plan.resource_tables.len());
        for t in &plan.resource_tables {
            res_types.push(match &t.resource {
                ResourceRef::Defined(d) => defined[*d as usize],
                ResourceRef::Imported { import, name } => match self.resolve_type(import, name) {
                    Some(TypeProvider::Store(ty)) => ty,
                    Some(TypeProvider::Host { type_id, dtor }) => {
                        store.host.host_type(type_id, &dtor)
                    }
                    // An unimplemented WASI resource: an inert host type, so
                    // the component still links.
                    None if self.wasi_stubs && import.starts_with("wasi:") => {
                        store.host.resources.new_type(host_func::HOST_TABLE)
                    }
                    None => {
                        return Err(Error::UnresolvedImport {
                            name: format!("resource {import}#{name}"),
                        });
                    }
                },
                ResourceRef::Abstract => ANY_RESOURCE,
            });
        }

        for init in &plan.initializers {
            let Initializer::Instantiate { module, args } = init;
            let module_plan = &plan.modules[*module as usize];
            let imports = Object::new();
            for ((ns, field), arg) in module_plan.imports.iter().zip(args) {
                let value = match arg {
                    CoreSource::Lowered(k) => self.link_import(
                        store,
                        id,
                        &plan,
                        &core_exports,
                        *k as usize,
                        &tables,
                        &res_types,
                    )?,
                    CoreSource::Builtin(b) => builtin(store, &plan, *b, &tables, &res_types)?,
                    other => core_source(&core_exports, other)?,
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
            // Synchronous instantiation, so a start function that calls host
            // imports runs while this store is the current one.
            let _entered = host_func::enter(store);
            let instance = WebAssembly::Instance::new(&modules[*module as usize], &imports)
                .map_err(|e| js_err("instantiate", e))?;
            core_exports.push(instance.exports());
        }

        // Destructors exist now that every core instance does.
        for (d, &ty) in plan.defined_resources.iter().zip(&defined) {
            if let Some(src) = &d.dtor {
                let f = core_source(&core_exports, src)?;
                let idx = store.table.insert(&f).map_err(|e| js_err("dtor", e))?;
                store.host.resources.set_dtor(ty, idx);
            }
        }

        debug_assert_eq!(id, store.instances.len() as u32);
        store.host.set_on_stack(id, false);
        store.instances.push(InstanceData {
            plan,
            core_exports,
            tables,
            res_types,
        });
        Ok(Instance { id })
    }

    /// Produce the core function a component's lowered import is bound to.
    fn link_import(
        &self,
        store: &mut Store<T>,
        caller: u32,
        plan: &LinkPlan,
        core_exports: &[Object],
        k: usize,
        tables: &[u32],
        res_types: &[u32],
    ) -> Result<JsValue> {
        let imp = &plan.lowered_imports[k];
        let name = format!("{}#{}", imp.import, imp.func);
        if imp.sig.is_async || imp.options.is_async {
            return Err(Error::Unimplemented("async imports (WASI p3)"));
        }
        let Some(provider) = self.resolve(imp) else {
            if self.stubbable(imp) {
                return trap_stub(store, imp, &name);
            }
            return Err(Error::UnresolvedImport { name });
        };
        let (caller_memory, caller_realloc) =
            guest_memory(plan, core_exports, &imp.options, &name)?;
        let caller_table = tables[imp.options.instance as usize];
        let rt = store.rt_imports()?;

        match provider {
            Provider::Host(def) => {
                check_sig(
                    &name,
                    (&imp.sig.params, &imp.sig.results),
                    res_types,
                    (&def.params, &def.results),
                    &[],
                )?;
                let callee = store.host.register(&def, caller);
                let dispatch = match callee {
                    CalleeAbi::HostAsync { .. } => host_func::suspending_dispatch(),
                    _ => store.funcref(
                        host_func::cc_host_dispatch as *const () as usize,
                        "dispatch",
                    )?,
                };
                let reenter =
                    store.funcref(host_func::cc_reenter as *const () as usize, "reenter")?;
                let module = adapt::generate(&AdapterSpec {
                    params: &imp.sig.params,
                    results: &imp.sig.results,
                    caller: CallerAbi::Flat,
                    callee,
                    callee_post_return: false,
                    caller_encoding: imp.options.string_encoding,
                    callee_encoding: StringEncoding::Utf8,
                    resource_types: res_types,
                    caller_table,
                    callee_table: host_func::HOST_TABLE,
                })?;
                let host_realloc = store.host_realloc()?;
                let post = store.funcref(
                    host_func::cc_host_post_return as *const () as usize,
                    "post-return",
                )?;
                instantiate_adapter(&store.engine, &module, |i| match i {
                    AdapterImport::CallerMemory => {
                        caller_memory.clone().map_or_else(placeholder_memory, Ok)
                    }
                    AdapterImport::CallerRealloc => need(caller_realloc.clone(), "caller realloc"),
                    AdapterImport::CalleeMemory => Ok(table::host_memory().into()),
                    AdapterImport::CalleeRealloc => Ok(host_realloc.clone()),
                    AdapterImport::CalleeFunc => Ok(dispatch.clone()),
                    AdapterImport::CalleePostReturn => Ok(post.clone()),
                    AdapterImport::Reenter => Ok(reenter.clone()),
                    rt_imp => Ok(rt[&rt_imp].clone()),
                })
            }
            Provider::Export { instance, export } => {
                let data = &store.instances[instance as usize];
                let ex = &data.plan.exports[export];
                check_sig(
                    &name,
                    (&imp.sig.params, &imp.sig.results),
                    res_types,
                    (&ex.sig.params, &ex.sig.results),
                    &data.res_types,
                )?;
                if ex.sig.is_async || ex.options.is_async {
                    return Err(Error::Unimplemented("async exports (WASI p3)"));
                }
                let strategy = choose_strategy(
                    &ex.sig.params,
                    &ex.sig.results,
                    CalleeOptions {
                        has_post_return: ex.options.post_return.is_some(),
                        is_async: false,
                    },
                );
                if strategy == LinkStrategy::Direct {
                    // Scalars only: hand over the callee's core function itself.
                    return core_source(&data.core_exports, &ex.core);
                }
                let module = adapt::generate(&AdapterSpec {
                    params: &imp.sig.params,
                    results: &imp.sig.results,
                    caller: CallerAbi::Flat,
                    callee: CalleeAbi::Lifted,
                    callee_post_return: ex.options.post_return.is_some(),
                    caller_encoding: imp.options.string_encoding,
                    callee_encoding: ex.options.string_encoding,
                    resource_types: res_types,
                    caller_table,
                    callee_table: data.tables[ex.options.instance as usize],
                })?;
                instantiate_adapter(&store.engine, &module, |i| match i {
                    AdapterImport::CallerMemory => {
                        caller_memory.clone().map_or_else(placeholder_memory, Ok)
                    }
                    AdapterImport::CallerRealloc => need(caller_realloc.clone(), "caller realloc"),
                    AdapterImport::ResourceTransfer
                    | AdapterImport::ResourceBorrow
                    | AdapterImport::CallEnter
                    | AdapterImport::CallExit => Ok(rt[&i].clone()),
                    other => Ok(data.callee_import(ex, other)?.expect("callee import")),
                })
            }
        }
    }
}

/// A `resource.new` / `rep` / `drop` built-in: a shim that binds the handle
/// table and resource type, forwarding to the host's resource runtime.
fn builtin<T: 'static>(
    store: &mut Store<T>,
    plan: &LinkPlan,
    b: Builtin,
    tables: &[u32],
    res_types: &[u32],
) -> Result<JsValue> {
    use crate::shared::abi::CoreType::I32;
    let (t, host_fn, results): (u32, usize, &[_]) = match b {
        Builtin::ResourceNew { table } => (
            table,
            host_func::cc_resource_new as *const () as usize,
            &[I32],
        ),
        Builtin::ResourceRep { table } => (
            table,
            host_func::cc_resource_rep as *const () as usize,
            &[I32],
        ),
        Builtin::ResourceDrop { table } => (
            table,
            host_func::cc_resource_drop as *const () as usize,
            &[],
        ),
    };
    let rt = &plan.resource_tables[t as usize];
    let consts = [
        tables[rt.instance as usize] as i32,
        res_types[t as usize] as i32,
    ];
    let wasm = shim::const_shim(&consts, &[I32], results);
    let m = store.engine.adapter_module(&wasm)?;
    let imports = Object::new();
    let ns = Object::new();
    let f = store.funcref(host_fn, "resource built-in")?;
    Reflect::set(&ns, &field_key(shim::SHIM_IMPORT.1), &f).map_err(|e| js_err("shim", e))?;
    Reflect::set(&imports, &field_key(shim::SHIM_IMPORT.0), &ns).map_err(|e| js_err("shim", e))?;
    let inst = WebAssembly::Instance::new(&m, &imports).map_err(|e| js_err("shim", e))?;
    Reflect::get(&inst.exports(), &field_key(shim::SHIM_EXPORT)).map_err(|e| js_err("shim", e))
}

/// A core function with `imp`'s lowered signature that reports `name` and
/// traps when called.
fn trap_stub<T: 'static>(store: &mut Store<T>, imp: &LoweredImport, name: &str) -> Result<JsValue> {
    let sig = crate::shared::abi::flatten_func(
        &imp.sig.params,
        &imp.sig.results,
        crate::shared::abi::Direction::Lower,
    );
    let id = host_func::register_stub(name);
    let wasm = shim::trap_shim(id as i32, &sig.params, &sig.results);
    let m = store.engine.adapter_module(&wasm)?;
    let imports = Object::new();
    let ns = Object::new();
    let f = store.funcref(host_func::cc_stub_called as *const () as usize, "stub")?;
    Reflect::set(&ns, &field_key(shim::SHIM_IMPORT.1), &f).map_err(|e| js_err("stub", e))?;
    Reflect::set(&imports, &field_key(shim::SHIM_IMPORT.0), &ns).map_err(|e| js_err("stub", e))?;
    let inst = WebAssembly::Instance::new(&m, &imports).map_err(|e| js_err("stub", e))?;
    Reflect::get(&inst.exports(), &field_key(shim::SHIM_EXPORT)).map_err(|e| js_err("stub", e))
}

/// An empty memory for adapters that import the caller's memory only to keep
/// memory indices fixed. It's never accessed: anything that would touch it
/// (pointers, spilled values) requires a real `memory` canonical option,
/// which the component validator enforces.
fn placeholder_memory() -> Result<JsValue> {
    thread_local! {
        // One per thread: each `WebAssembly.Memory` reserves address space,
        // and engines cap how many can exist.
        static PLACEHOLDER: std::cell::OnceCell<JsValue> = const { std::cell::OnceCell::new() };
    }
    PLACEHOLDER.with(|cell| {
        if let Some(m) = cell.get() {
            return Ok(m.clone());
        }
        let desc = Object::new();
        Reflect::set(&desc, &field_key("initial"), &JsValue::from(0))
            .map_err(|e| js_err("memory", e))?;
        let m: JsValue = WebAssembly::Memory::new(&desc)
            .map_err(|e| js_err("placeholder memory", e))?
            .into();
        let _ = cell.set(m.clone());
        Ok(m)
    })
}
