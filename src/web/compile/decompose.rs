//! Component binary → [`LinkPlan`].
//!
//! Built on `wasmtime-environ`'s component translator, the same foundation
//! `js-component-bindgen` uses. The translator flattens nested components
//! into one ordered list of core-instance initializers. We convert that list
//! into our own plain-data plan, which has no wasmtime types in it, so it can
//! be built ahead of time and serialised later (phase 6).
//!
//! Core instances and their exports are referenced by **name**, because names
//! are all the browser's `WebAssembly.Instance.exports` gives us.

use wasmtime_environ::component::{
    self as wc, ComponentTypes, ComponentTypesBuilder, CoreDef, ExportItem, GlobalInitializer,
    InstantiateModule, InterfaceType, StringEncoding, Translator,
};
use wasmtime_environ::{EntityIndex, ModuleTranslation, PrimaryMap, ScopeVec, Tunables};

use crate::shared::abi::ValType;
use crate::shared::error::{Error, Result};

/// Everything needed to instantiate a component, without any browser state.
#[derive(Debug, Default)]
pub struct LinkPlan {
    /// Core module binaries, by static module index.
    pub modules: Vec<CoreModule>,
    /// Ordered instantiation steps. The n-th `Instantiate` creates runtime core
    /// instance n.
    pub initializers: Vec<Initializer>,
    /// Runtime memory index → the core export that holds it.
    pub memories: Vec<CoreItem>,
    /// Runtime realloc index → its source.
    pub reallocs: Vec<CoreSource>,
    /// Runtime post-return index → its source.
    pub post_returns: Vec<CoreSource>,
    /// Lowered index → the import it lowers.
    pub lowered_imports: Vec<LoweredImport>,
    pub exports: Vec<ExportFunc>,
}

#[derive(Debug)]
pub struct CoreModule {
    pub wasm: Vec<u8>,
    /// `(module, field)` of each import, in order. `Instantiate.args` lines
    /// up with this list.
    pub imports: Vec<(String, String)>,
}

/// A named export of a runtime core instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreItem {
    pub instance: u32,
    pub name: String,
}

/// Where a core item (usually a function) passed to an instance comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreSource {
    Export(CoreItem),
    /// A lowered import (host function or another component's export),
    /// indexed into [`LinkPlan::lowered_imports`].
    Lowered(u32),
    /// A canon builtin we don't support yet (resource.*, transcoders, ...).
    Unsupported(String),
}

#[derive(Debug)]
pub enum Initializer {
    Instantiate { module: u32, args: Vec<CoreSource> },
}

#[derive(Debug, Clone, Default)]
pub struct CanonOptions {
    pub memory: Option<u32>,
    pub realloc: Option<u32>,
    pub post_return: Option<u32>,
    pub is_async: bool,
}

#[derive(Debug)]
pub struct LoweredImport {
    /// Top-level import name: an interface (`ns:pkg/iface@ver`) or a root function name.
    pub import: String,
    /// The function's path inside that import (empty for a root function).
    pub func: String,
    pub sig: FuncSig,
    pub options: CanonOptions,
}

#[derive(Debug)]
pub struct ExportFunc {
    /// Enclosing exported interface, or `None` for a root-level function.
    pub interface: Option<String>,
    pub name: String,
    pub sig: FuncSig,
    /// The core function being lifted.
    pub core: CoreSource,
    pub options: CanonOptions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuncSig {
    pub params: Vec<ValType>,
    pub results: Vec<ValType>,
    pub is_async: bool,
}

impl LinkPlan {
    pub fn find_export(&self, interface: Option<&str>, name: &str) -> Option<&ExportFunc> {
        self.exports
            .iter()
            .find(|e| e.interface.as_deref() == interface && e.name == name)
    }

    /// Decompose a component binary into a plan.
    pub fn from_component(bytes: &[u8]) -> Result<Self> {
        let features = wasmparser::WasmFeatures::default() | super::required_features();
        let mut validator = wasmparser::Validator::new_with_features(features);
        let mut types = ComponentTypesBuilder::new(&validator);
        let tunables = Tunables::default_host();
        let scope = ScopeVec::new();
        let (translation, modules) = Translator::new(&tunables, &mut validator, &mut types, &scope)
            .translate(bytes)
            .map_err(|e| Error::InvalidComponent(format!("{e:#}")))?;
        let (types, _) = types.finish(&translation.component);
        Builder {
            translation: &translation,
            modules: &modules,
            types: &types,
            instance_modules: Vec::new(),
        }
        .build()
    }
}

struct Builder<'a, 'data> {
    translation: &'a wc::ComponentTranslation,
    modules: &'a PrimaryMap<wasmtime_environ::StaticModuleIndex, ModuleTranslation<'data>>,
    types: &'a ComponentTypes,
    /// Runtime instance index → static module index, to resolve export indices to names.
    instance_modules: Vec<wasmtime_environ::StaticModuleIndex>,
}

impl Builder<'_, '_> {
    fn build(mut self) -> Result<LinkPlan> {
        let component = &self.translation.component;
        let mut plan = LinkPlan {
            modules: self
                .modules
                .values()
                .map(|m| CoreModule {
                    wasm: m.wasm.to_vec(),
                    imports: m
                        .module
                        .imports()
                        .map(|(module, field, _)| (module.to_string(), field.to_string()))
                        .collect(),
                })
                .collect(),
            ..Default::default()
        };

        for init in component.initializers.iter() {
            match init {
                GlobalInitializer::InstantiateModule(InstantiateModule::Static(idx, args), _) => {
                    let args = args.iter().map(|d| self.core_source(d)).collect::<Result<_>>()?;
                    self.instance_modules.push(*idx);
                    plan.initializers.push(Initializer::Instantiate {
                        module: idx.as_u32(),
                        args,
                    });
                }
                GlobalInitializer::InstantiateModule(InstantiateModule::Import(..), _) => {
                    return Err(Error::Unimplemented("components that import core modules"));
                }
                GlobalInitializer::LowerImport { index, import } => {
                    debug_assert_eq!(index.as_u32() as usize, plan.lowered_imports.len());
                    let (import_idx, path) = &component.imports[*import];
                    let (name, _) = &component.import_types[*import_idx];
                    let (ty, options) = self.lowered_type_and_options(*index)?;
                    plan.lowered_imports.push(LoweredImport {
                        import: name.to_string(),
                        func: path.iter().map(|s| s.to_string()).collect::<Vec<_>>().join("/"),
                        sig: self.func_sig(ty)?,
                        options,
                    });
                }
                GlobalInitializer::ExtractMemory(m) => {
                    let item = self.core_item(m.export.instance, &m.export.item, |i| {
                        EntityIndex::Memory(i)
                    })?;
                    plan.memories.push(item);
                }
                GlobalInitializer::ExtractRealloc(r) => {
                    plan.reallocs.push(self.core_source(&r.def)?);
                }
                GlobalInitializer::ExtractPostReturn(p) => {
                    plan.post_returns.push(self.core_source(&p.def)?);
                }
                GlobalInitializer::ExtractCallback(_) => {
                    return Err(Error::Unimplemented("async callbacks (WASI p3)"));
                }
                GlobalInitializer::ExtractTable(_) => {
                    return Err(Error::Unimplemented("thread.spawn-indirect tables"));
                }
                GlobalInitializer::Resource(_) => {
                    return Err(Error::Unimplemented("resources (phase 4)"));
                }
            }
        }

        let mut exports = Vec::new();
        self.collect_exports(None, &component.exports, &mut exports)?;
        plan.exports = exports;
        Ok(plan)
    }

    fn collect_exports(
        &self,
        interface: Option<&str>,
        map: &wc::NameMap<wasmtime_environ::prelude::TryString, (wc::ExportIndex, wc::ComponentExternData)>,
        out: &mut Vec<ExportFunc>,
    ) -> Result<()> {
        for (name, (idx, _)) in map.raw_iter() {
            match &self.translation.component.export_items[*idx] {
                wc::Export::LiftedFunction { ty, func, options } => out.push(ExportFunc {
                    interface: interface.map(str::to_string),
                    name: name.to_string(),
                    sig: self.func_sig(*ty)?,
                    core: self.core_source(func)?,
                    options: self.options(*options)?,
                }),
                wc::Export::Instance { exports, .. } => {
                    if interface.is_some() {
                        return Err(Error::Unimplemented("nested instance exports"));
                    }
                    self.collect_exports(Some(&name.to_string()), exports, out)?;
                }
                // Types and modules carry no runtime behaviour for us.
                wc::Export::Type(_) | wc::Export::ModuleStatic { .. } | wc::Export::ModuleImport { .. } => {}
            }
        }
        Ok(())
    }

    fn lowered_type_and_options(
        &self,
        index: wc::LoweredIndex,
    ) -> Result<(wc::TypeFuncIndex, CanonOptions)> {
        for t in self.translation.trampolines.values() {
            if let wc::Trampoline::LowerImport {
                index: i,
                lower_ty,
                options,
            } = t
                && *i == index
            {
                return Ok((*lower_ty, self.options(*options)?));
            }
        }
        Err(Error::InvalidComponent(format!("no trampoline for lowered import {index:?}")))
    }

    fn options(&self, idx: wc::OptionsIndex) -> Result<CanonOptions> {
        let o = &self.translation.component.options[idx];
        if o.string_encoding != StringEncoding::Utf8 {
            return Err(Error::InvalidComponent(format!(
                "string encoding {:?} is not supported; crosscomponent is UTF-8 only",
                o.string_encoding
            )));
        }
        let (memory, realloc) = match o.data_model {
            wc::CanonicalOptionsDataModel::LinearMemory(m) => {
                (m.memory.map(|m| m.as_u32()), m.realloc.map(|r| r.as_u32()))
            }
            wc::CanonicalOptionsDataModel::Gc {} => {
                return Err(Error::Unimplemented("GC canonical ABI data model"));
            }
        };
        Ok(CanonOptions {
            memory,
            realloc,
            post_return: o.post_return.map(|p| p.as_u32()),
            is_async: o.async_,
        })
    }

    fn core_source(&self, def: &CoreDef) -> Result<CoreSource> {
        Ok(match def {
            CoreDef::Export(e) => CoreSource::Export(self.core_item(e.instance, &e.item, |i| i)?),
            CoreDef::Trampoline(t) => match &self.translation.trampolines[*t] {
                wc::Trampoline::LowerImport { index, .. } => CoreSource::Lowered(index.as_u32()),
                other => CoreSource::Unsupported(format!("{other:?}")),
            },
            other => CoreSource::Unsupported(format!("{other:?}")),
        })
    }

    /// Resolve an export-by-index into an export-by-name, since the browser
    /// only exposes exports by name.
    fn core_item<T: Copy>(
        &self,
        instance: wc::RuntimeInstanceIndex,
        item: &ExportItem<T>,
        to_entity: impl Fn(T) -> EntityIndex,
    ) -> Result<CoreItem> {
        let name = match item {
            ExportItem::Name(n) => n.to_string(),
            ExportItem::Index(i) => {
                let module_idx = self.instance_modules[instance.as_u32() as usize];
                let module = &self.modules[module_idx].module;
                let want = to_entity(*i);
                module
                    .exports
                    .iter()
                    .find(|(_, e)| **e == want)
                    .map(|(atom, _)| module.strings[*atom].to_string())
                    .ok_or_else(|| {
                        Error::InvalidComponent(format!("core item {want:?} is not exported"))
                    })?
            }
        };
        Ok(CoreItem {
            instance: instance.as_u32(),
            name,
        })
    }

    fn func_sig(&self, ty: wc::TypeFuncIndex) -> Result<FuncSig> {
        let f = &self.types[ty];
        let tuple = |t: wc::TypeTupleIndex| -> Result<Vec<ValType>> {
            self.types[t].types.iter().map(|t| self.val_type(t)).collect()
        };
        Ok(FuncSig {
            params: tuple(f.params)?,
            results: tuple(f.results)?,
            is_async: f.async_,
        })
    }

    fn val_type(&self, ty: &InterfaceType) -> Result<ValType> {
        let t = self.types;
        let boxed = |ty: &InterfaceType| self.val_type(ty).map(Box::new);
        Ok(match ty {
            InterfaceType::Bool => ValType::Bool,
            InterfaceType::S8 => ValType::S8,
            InterfaceType::U8 => ValType::U8,
            InterfaceType::S16 => ValType::S16,
            InterfaceType::U16 => ValType::U16,
            InterfaceType::S32 => ValType::S32,
            InterfaceType::U32 => ValType::U32,
            InterfaceType::S64 => ValType::S64,
            InterfaceType::U64 => ValType::U64,
            InterfaceType::Float32 => ValType::F32,
            InterfaceType::Float64 => ValType::F64,
            InterfaceType::Char => ValType::Char,
            InterfaceType::String => ValType::String,
            InterfaceType::List(i) => ValType::List(boxed(&t[*i].element)?),
            InterfaceType::Record(i) => ValType::Record(
                t[*i].fields.iter().map(|f| self.val_type(&f.ty)).collect::<Result<_>>()?,
            ),
            InterfaceType::Tuple(i) => ValType::Tuple(
                t[*i].types.iter().map(|ty| self.val_type(ty)).collect::<Result<_>>()?,
            ),
            InterfaceType::Variant(i) => ValType::Variant(
                t[*i]
                    .cases
                    .values()
                    .map(|c| c.as_ref().map(|ty| self.val_type(ty)).transpose())
                    .collect::<Result<_>>()?,
            ),
            InterfaceType::Enum(i) => ValType::Enum(t[*i].names.len() as u32),
            InterfaceType::Flags(i) => ValType::Flags(t[*i].names.len() as u32),
            InterfaceType::Option(i) => ValType::Option(boxed(&t[*i].ty)?),
            InterfaceType::Result(i) => ValType::Result {
                ok: t[*i].ok.as_ref().map(boxed).transpose()?,
                err: t[*i].err.as_ref().map(boxed).transpose()?,
            },
            InterfaceType::Own(i) => ValType::Own(i.as_u32()),
            InterfaceType::Borrow(i) => ValType::Borrow(i.as_u32()),
            other => {
                return Err(Error::InvalidComponent(format!(
                    "unsupported type {other:?} (WASI p3 / newer proposals)"
                )));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const ADD_COMPONENT: &str = r#"
        (component
          (core module $m
            (func (export "add") (param i32 i32) (result i32)
              local.get 0 local.get 1 i32.add))
          (core instance $i (instantiate $m))
          (func (export "add") (param "a" u32) (param "b" u32) (result u32)
            (canon lift (core func $i "add"))))
    "#;

    #[test]
    fn decomposes_scalar_component() {
        let bytes = wat::parse_str(ADD_COMPONENT).unwrap();
        let plan = LinkPlan::from_component(&bytes).unwrap();

        assert_eq!(plan.modules.len(), 1);
        assert!(matches!(
            &plan.initializers[..],
            [Initializer::Instantiate { module: 0, args }] if args.is_empty()
        ));
        let add = plan.find_export(None, "add").unwrap();
        assert_eq!(add.sig.params, vec![ValType::U32, ValType::U32]);
        assert_eq!(add.sig.results, vec![ValType::U32]);
        assert_eq!(
            add.core,
            CoreSource::Export(CoreItem { instance: 0, name: "add".into() })
        );
    }

    /// Execute a plan with wasmtime's *core* API (no component support), the
    /// same way the browser runtime does. This checks the plan is complete.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn plan_runs_on_core_engine() {
        use wasmtime::{Engine, Extern, Instance, Module, Store};

        let plan = LinkPlan::from_component(&wat::parse_str(ADD_COMPONENT).unwrap()).unwrap();
        let engine = Engine::default();
        let mut store = Store::new(&engine, ());
        let mut instances: Vec<Instance> = Vec::new();
        for init in &plan.initializers {
            let Initializer::Instantiate { module, args } = init;
            let imports: Vec<Extern> = args
                .iter()
                .map(|a| match a {
                    CoreSource::Export(item) => instances[item.instance as usize]
                        .get_export(&mut store, &item.name)
                        .unwrap(),
                    other => panic!("unexpected {other:?}"),
                })
                .collect();
            let m = Module::new(&engine, &plan.modules[*module as usize].wasm).unwrap();
            instances.push(Instance::new(&mut store, &m, &imports).unwrap());
        }
        let CoreSource::Export(item) = &plan.find_export(None, "add").unwrap().core else {
            panic!()
        };
        let add = instances[item.instance as usize]
            .get_typed_func::<(i32, i32), i32>(&mut store, &item.name)
            .unwrap();
        assert_eq!(add.call(&mut store, (40, 2)).unwrap(), 42);
    }

    #[test]
    fn records_imports_memory_and_interfaces() {
        let bytes = wat::parse_str(
            r#"
            (component
              (import "my:host/log@1.0.0" (instance $log
                (export "write" (func (param "msg" string)))))
              (core module $libc
                (memory (export "memory") 1)
                (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0))
              (core instance $libc (instantiate $libc))
              (core func $write (canon lower (func $log "write")
                (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
              (core module $m
                (import "host" "write" (func (param i32 i32)))
                (func (export "len") (param i32 i32) (result i32) local.get 1))
              (core instance $i (instantiate $m
                (with "host" (instance (export "write" (func $write))))))
              (func $len (param "s" string) (result u32)
                (canon lift (core func $i "len") (memory (core memory $libc "memory"))
                  (realloc (core func $libc "realloc"))))
              (instance $api (export "len" (func $len)))
              (export "my:app/api@0.1.0" (instance $api)))
            "#,
        )
        .unwrap();
        let plan = LinkPlan::from_component(&bytes).unwrap();

        assert_eq!(plan.lowered_imports.len(), 1);
        let imp = &plan.lowered_imports[0];
        assert_eq!((imp.import.as_str(), imp.func.as_str()), ("my:host/log@1.0.0", "write"));
        assert_eq!(imp.sig.params, vec![ValType::String]);
        assert_eq!(imp.options.memory, Some(0));

        assert_eq!(plan.memories, vec![CoreItem { instance: 0, name: "memory".into() }]);
        let len = plan.find_export(Some("my:app/api@0.1.0"), "len").unwrap();
        assert_eq!(len.sig.params, vec![ValType::String]);

        let Initializer::Instantiate { args, .. } = &plan.initializers[1];
        assert_eq!(args, &vec![CoreSource::Lowered(0)]);
    }

    #[test]
    fn rejects_utf16() {
        let bytes = wat::parse_str(
            r#"
            (component
              (core module $m
                (memory (export "memory") 1)
                (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
                (func (export "f") (param i32 i32)))
              (core instance $i (instantiate $m))
              (func (export "f") (param "s" string)
                (canon lift (core func $i "f") (memory (core memory $i "memory"))
                  (realloc (core func $i "realloc")) string-encoding=utf16)))
            "#,
        )
        .unwrap();
        let err = LinkPlan::from_component(&bytes).unwrap_err().to_string();
        assert!(err.contains("UTF-8 only"), "{err}");
    }
}
