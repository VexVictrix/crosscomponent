//! `bindgen!`: generate typed crosscomponent host bindings from WIT.
//!
//! ```ignore
//! crosscomponent::bindgen!({ path: "wit/greeter.wit", world: "greeter" });
//! ```
//!
//! For the selected world this generates, at the call site:
//! - one module per interface involved (`my_greeter_types`, ...), named
//!   `<namespace>_<package>_<interface>`, holding its types as Rust types
//!   (records → structs, enums → enums, variants → enums with payloads) with
//!   their canonical-ABI `ComponentType` / `Lower` / `Lift` impls;
//! - for each **imported** interface: a `Host` trait and
//!   `add_to_linker::<T: Host>(&mut Linker<T>)`;
//! - for each **exported** interface: an `Exports` struct with typed
//!   `call_<func>` / `call_<func>_async` methods;
//! - a world struct (`Greeter`) with `new(store, instance)` and a combined
//!   `add_to_linker`.
//!
//! Not supported yet: resources, futures/streams, async functions.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::{Ident, LitStr, Token, braced};
use wit_parser::{
    Function, Interface, InterfaceId, Resolve, Type, TypeDefKind, TypeId, TypeOwner, WorldItem,
};

struct Input {
    path: String,
    world: Option<String>,
}

impl Parse for Input {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let content;
        braced!(content in input);
        let (mut path, mut world) = (None, None);
        while !content.is_empty() {
            let key: Ident = content.parse()?;
            content.parse::<Token![:]>()?;
            let value: LitStr = content.parse()?;
            match key.to_string().as_str() {
                "path" => path = Some(value.value()),
                "world" => world = Some(value.value()),
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown option `{other}`"),
                    ));
                }
            }
            if !content.is_empty() {
                content.parse::<Token![,]>()?;
            }
        }
        Ok(Self {
            path: path.ok_or_else(|| content.error("missing `path`"))?,
            world,
        })
    }
}

#[proc_macro]
pub fn bindgen(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = syn::parse_macro_input!(input as Input);
    match generate(&input) {
        Ok(ts) => ts.into(),
        Err(e) => syn::Error::new(Span::call_site(), e)
            .to_compile_error()
            .into(),
    }
}

fn generate(input: &Input) -> Result<TokenStream, String> {
    let root = std::env::var("CARGO_MANIFEST_DIR").map_err(|e| e.to_string())?;
    let path = PathBuf::from(root).join(&input.path);
    let mut resolve = Resolve::default();
    let (pkg, sources) = resolve
        .push_path(&path)
        .map_err(|e| format!("{}: {e:#}", path.display()))?;
    let world = resolve
        .select_world(&[pkg], input.world.as_deref())
        .map_err(|e| format!("{e:#}"))?;
    let mut g = Gen {
        resolve: &resolve,
        mods: BTreeMap::new(),
        emitted: HashSet::new(),
    };
    let out = g.world(world)?;
    // Rebuild when the WIT changes.
    let tracked = sources.paths().map(|p| {
        let p = p.display().to_string();
        quote!(
            const _: &str = include_str!(#p);
        )
    });
    let mods = g.mods.iter().map(|(name, items)| {
        let name = format_ident!("{}", name);
        quote! {
            #[allow(dead_code, clippy::all)]
            pub mod #name {
                #[allow(unused_imports)]
                use ::crosscomponent::shared::typed::ComponentType as _;
                #(#items)*
            }
        }
    });
    Ok(quote! {
        #(#tracked)*
        #(#mods)*
        #out
    })
}

/// Paths into the runtime, used by generated code.
fn rt() -> TokenStream {
    quote!(::crosscomponent)
}

fn snake(s: &str) -> Ident {
    let s = s.replace('-', "_");
    match syn::parse_str::<Ident>(&s) {
        Ok(i) if !matches!(s.as_str(), "self" | "super" | "crate" | "Self") => i,
        _ => Ident::new_raw(&s, Span::call_site()),
    }
}

fn camel(s: &str) -> Ident {
    let c: String = s
        .split('-')
        .map(|w| {
            let mut ch = w.chars();
            ch.next()
                .map(|f| f.to_ascii_uppercase().to_string() + ch.as_str())
                .unwrap_or_default()
        })
        .collect();
    format_ident!("{}", c)
}

struct Gen<'a> {
    resolve: &'a Resolve,
    /// Module name → items.
    mods: BTreeMap<String, Vec<TokenStream>>,
    emitted: HashSet<TypeId>,
}

impl Gen<'_> {
    fn iface_mod(&self, id: InterfaceId) -> String {
        let iface: &Interface = &self.resolve.interfaces[id];
        let name = iface.name.as_deref().unwrap_or("anon");
        let base = match iface.package {
            Some(p) => {
                let pn = &self.resolve.packages[p].name;
                format!("{}_{}_{}", pn.namespace, pn.name, name)
            }
            None => name.to_string(),
        };
        base.replace(['-', ':', '/', '.', '@'], "_")
    }

    fn owner_mod(&self, owner: TypeOwner) -> String {
        match owner {
            TypeOwner::Interface(i) => self.iface_mod(i),
            TypeOwner::World(_) | TypeOwner::None => "world_types".into(),
        }
    }

    /// The Rust type for `ty`, as written from module `from` (`None` = root).
    fn ty(&mut self, ty: &Type, from: Option<&str>) -> Result<TokenStream, String> {
        Ok(match ty {
            Type::Bool => quote!(bool),
            Type::U8 => quote!(u8),
            Type::U16 => quote!(u16),
            Type::U32 => quote!(u32),
            Type::U64 => quote!(u64),
            Type::S8 => quote!(i8),
            Type::S16 => quote!(i16),
            Type::S32 => quote!(i32),
            Type::S64 => quote!(i64),
            Type::F32 => quote!(f32),
            Type::F64 => quote!(f64),
            Type::Char => quote!(char),
            Type::String => quote!(String),
            Type::ErrorContext => return Err("error-context is not supported".into()),
            Type::Id(id) => {
                let td = &self.resolve.types[*id];
                if let Some(name) = &td.name {
                    self.emit(*id)?;
                    let m = self.owner_mod(td.owner);
                    let n = camel(name);
                    let mi = format_ident!("{}", m);
                    return Ok(match from {
                        Some(f) if f == m => quote!(#n),
                        Some(_) => quote!(super::#mi::#n),
                        None => quote!(#mi::#n),
                    });
                }
                match &td.kind {
                    TypeDefKind::Option(t) => {
                        let t = self.ty(t, from)?;
                        quote!(Option<#t>)
                    }
                    TypeDefKind::List(t) => {
                        let t = self.ty(t, from)?;
                        quote!(Vec<#t>)
                    }
                    TypeDefKind::Tuple(t) => {
                        let ts = t
                            .types
                            .iter()
                            .map(|t| self.ty(t, from))
                            .collect::<Result<Vec<_>, _>>()?;
                        quote!((#(#ts,)*))
                    }
                    TypeDefKind::Result(r) => {
                        let ok = match &r.ok {
                            Some(t) => self.ty(t, from)?,
                            None => quote!(()),
                        };
                        let err = match &r.err {
                            Some(t) => self.ty(t, from)?,
                            None => quote!(()),
                        };
                        quote!(Result<#ok, #err>)
                    }
                    TypeDefKind::Type(t) => self.ty(t, from)?,
                    other => return Err(format!("unsupported anonymous type {other:?}")),
                }
            }
        })
    }

    /// Emit a named type into its owner's module (once).
    fn emit(&mut self, id: TypeId) -> Result<(), String> {
        if !self.emitted.insert(id) {
            return Ok(());
        }
        let td = &self.resolve.types[id];
        let name = camel(td.name.as_deref().expect("named"));
        let m = self.owner_mod(td.owner);
        let rt = rt();
        let ct = quote!(#rt::shared::typed::ComponentType);
        let abi = quote!(#rt::web::runtime::host_abi);
        let typed = quote!(#rt::shared::typed);
        let vt = quote!(#rt::shared::abi::ValType);
        // Natively, wasmtime's derives (which also typecheck names).
        let wt = quote!(#rt::__private::wasmtime);
        let native_derive = |style: TokenStream| {
            quote! {
                #[cfg_attr(not(target_arch = "wasm32"), derive(
                    #wt::component::ComponentType, #wt::component::Lower, #wt::component::Lift
                ))]
                #[cfg_attr(not(target_arch = "wasm32"), component(#style))]
                #[cfg_attr(not(target_arch = "wasm32"), component(wasmtime_crate = #wt))]
            }
        };
        let web = quote!(#[cfg(target_arch = "wasm32")]);
        let item = match &td.kind {
            TypeDefKind::Type(t) => {
                let t = self.ty(t, Some(&m))?;
                quote!(pub type #name = #t;)
            }
            TypeDefKind::Record(r) => {
                let fields: Vec<Ident> = r.fields.iter().map(|f| snake(&f.name)).collect();
                let wit_fields: Vec<&str> = r.fields.iter().map(|f| f.name.as_str()).collect();
                let derive = native_derive(quote!(record));
                let tys = r
                    .fields
                    .iter()
                    .map(|f| self.ty(&f.ty, Some(&m)))
                    .collect::<Result<Vec<_>, _>>()?;
                quote! {
                    #[derive(Debug, Clone, PartialEq)]
                    #derive
                    pub struct #name {
                        #(
                            #[cfg_attr(not(target_arch = "wasm32"), component(name = #wit_fields))]
                            pub #fields: #tys,
                        )*
                    }

                    impl #ct for #name {
                        fn ty() -> #vt { #vt::Record(vec![#(<#tys as #ct>::ty()),*]) }
                        const SIZE: u32 = #typed::record_layout(&[#((<#tys as #ct>::SIZE, <#tys as #ct>::ALIGN)),*]).0;
                        const ALIGN: u32 = #typed::record_layout(&[#((<#tys as #ct>::SIZE, <#tys as #ct>::ALIGN)),*]).1;
                    }
                    #web
                    unsafe impl #abi::Lower for #name {
                        #[allow(unused_assignments, unused_mut)]
                        unsafe fn store(&self, dst: *mut u8, cx: &mut #abi::LowerCx) {
                            let mut off = 0u32;
                            #(
                                off = #typed::align_to(off, <#tys as #ct>::ALIGN);
                                unsafe { #abi::Lower::store(&self.#fields, dst.add(off as usize), cx) };
                                off += <#tys as #ct>::SIZE;
                            )*
                        }
                    }
                    #web
                    unsafe impl #abi::Lift for #name {
                        #[allow(unused_assignments, unused_mut)]
                        unsafe fn load(src: *const u8) -> Self {
                            let mut off = 0u32;
                            #(
                                off = #typed::align_to(off, <#tys as #ct>::ALIGN);
                                let #fields = unsafe { <#tys as #abi::Lift>::load(src.add(off as usize)) };
                                off += <#tys as #ct>::SIZE;
                            )*
                            Self { #(#fields,)* }
                        }
                    }
                }
            }
            TypeDefKind::Enum(e) => {
                let n = e.cases.len();
                let cases: Vec<Ident> = e.cases.iter().map(|c| camel(&c.name)).collect();
                let wit_cases: Vec<&str> = e.cases.iter().map(|c| c.name.as_str()).collect();
                let derive = native_derive(quote!(enum));
                let idx: Vec<u32> = (0..n as u32).collect();
                let (disc, size) = if n <= 256 {
                    (quote!(u8), 1u32)
                } else {
                    (quote!(u16), 2)
                };
                let n32 = n as u32;
                quote! {
                    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
                    #derive
                    #[repr(#disc)]
                    pub enum #name {
                        #(
                            #[cfg_attr(not(target_arch = "wasm32"), component(name = #wit_cases))]
                            #cases,
                        )*
                    }

                    impl #ct for #name {
                        fn ty() -> #vt { #vt::Enum(#n32) }
                        const SIZE: u32 = #size;
                        const ALIGN: u32 = #size;
                    }
                    #web
                    unsafe impl #abi::Lower for #name {
                        unsafe fn store(&self, dst: *mut u8, _: &mut #abi::LowerCx) {
                            let d: #disc = match self { #(Self::#cases => #idx as #disc,)* };
                            unsafe { (dst as *mut #disc).write_unaligned(d) }
                        }
                    }
                    #web
                    unsafe impl #abi::Lift for #name {
                        unsafe fn load(src: *const u8) -> Self {
                            match unsafe { (src as *const #disc).read_unaligned() } as u32 {
                                #(#idx => Self::#cases,)*
                                d => panic!("invalid {} discriminant {d}", stringify!(#name)),
                            }
                        }
                    }
                }
            }
            TypeDefKind::Variant(v) => {
                let n = v.cases.len();
                let (disc, dsize) = if n <= 256 {
                    (quote!(u8), 1u32)
                } else {
                    (quote!(u16), 2)
                };
                let mut decls = Vec::new();
                let mut ty_cases = Vec::new();
                let mut stores = Vec::new();
                let mut loads = Vec::new();
                let mut sizes = vec![quote!(0u32)];
                let mut aligns = vec![quote!(1u32)];
                for (i, c) in v.cases.iter().enumerate() {
                    let cn = camel(&c.name);
                    let wit_case = c.name.as_str();
                    let rename = quote!(#[cfg_attr(not(target_arch = "wasm32"), component(name = #wit_case))]);
                    let i = i as u32;
                    match &c.ty {
                        Some(t) => {
                            let t = self.ty(t, Some(&m))?;
                            decls.push(quote!(#rename #cn(#t)));
                            ty_cases.push(quote!(Some(<#t as #ct>::ty())));
                            stores.push(quote! {
                                Self::#cn(v) => unsafe {
                                    (dst as *mut #disc).write_unaligned(#i as #disc);
                                    #abi::Lower::store(v, dst.add(Self::PAYLOAD as usize), cx);
                                }
                            });
                            loads.push(quote!(#i => Self::#cn(unsafe { <#t as #abi::Lift>::load(src.add(Self::PAYLOAD as usize)) })));
                            sizes.push(quote!(<#t as #ct>::SIZE));
                            aligns.push(quote!(<#t as #ct>::ALIGN));
                        }
                        None => {
                            decls.push(quote!(#rename #cn));
                            ty_cases.push(quote!(None));
                            stores.push(quote!(Self::#cn => unsafe { (dst as *mut #disc).write_unaligned(#i as #disc) }));
                            loads.push(quote!(#i => Self::#cn));
                        }
                    }
                }
                let fold = |xs: &[TokenStream]| {
                    xs.iter()
                        .skip(1)
                        .fold(xs[0].clone(), |acc, x| quote!(#typed::max(#acc, #x)))
                };
                let (psize, palign) = (fold(&sizes), fold(&aligns));
                let derive = native_derive(quote!(variant));
                quote! {
                    #[derive(Debug, Clone, PartialEq)]
                    #derive
                    pub enum #name { #(#decls,)* }

                    impl #name {
                        const PAYLOAD_SIZE: u32 = #psize;
                        const PAYLOAD_ALIGN: u32 = #palign;
                        const PAYLOAD: u32 = #typed::align_to(#dsize, Self::PAYLOAD_ALIGN);
                    }
                    impl #ct for #name {
                        fn ty() -> #vt { #vt::Variant(vec![#(#ty_cases),*]) }
                        const SIZE: u32 = #typed::align_to(Self::PAYLOAD + Self::PAYLOAD_SIZE, Self::ALIGN);
                        const ALIGN: u32 = #typed::max(#dsize, Self::PAYLOAD_ALIGN);
                    }
                    #web
                    unsafe impl #abi::Lower for #name {
                        #[allow(unused_variables)]
                        unsafe fn store(&self, dst: *mut u8, cx: &mut #abi::LowerCx) {
                            match self { #(#stores,)* }
                        }
                    }
                    #web
                    unsafe impl #abi::Lift for #name {
                        unsafe fn load(src: *const u8) -> Self {
                            match unsafe { (src as *const #disc).read_unaligned() } as u32 {
                                #(#loads,)*
                                d => panic!("invalid {} discriminant {d}", stringify!(#name)),
                            }
                        }
                    }
                }
            }
            TypeDefKind::Flags(f) => {
                if f.flags.len() > 32 {
                    return Err(format!("flags `{name}`: at most 32 flags are allowed"));
                }
                let consts: Vec<Ident> = f
                    .flags
                    .iter()
                    .map(|fl| format_ident!("{}", fl.name.replace('-', "_").to_uppercase()))
                    .collect();
                let wit: Vec<&str> = f.flags.iter().map(|fl| fl.name.as_str()).collect();
                quote! {
                    #rt::flags! {
                        pub struct #name { #(const #consts = #wit;)* }
                    }
                }
            }
            other => return Err(format!("type `{name}`: {other:?} is not supported yet")),
        };
        self.mods.entry(m).or_default().push(item);
        Ok(())
    }

    /// Params as `(name, rust type)` and the result type (or `()`).
    fn sig(
        &mut self,
        f: &Function,
        from: Option<&str>,
    ) -> Result<(Vec<(Ident, TokenStream)>, Option<TokenStream>), String> {
        if !matches!(f.kind, wit_parser::FunctionKind::Freestanding) {
            return Err(format!(
                "`{}`: only freestanding sync functions are supported yet",
                f.name
            ));
        }
        let params = f
            .params
            .iter()
            .map(|p| Ok((snake(&p.name), self.ty(&p.ty, from)?)))
            .collect::<Result<Vec<_>, String>>()?;
        let result = f.result.as_ref().map(|t| self.ty(t, from)).transpose()?;
        Ok((params, result))
    }

    /// `trait Host` + `add_to_linker` for imported functions.
    fn imports(
        &mut self,
        funcs: &[&Function],
        namespace: Option<&str>,
        from: Option<&str>,
        trait_name: &Ident,
    ) -> Result<(TokenStream, TokenStream), String> {
        let rt = rt();
        let mut methods = Vec::new();
        let mut wraps = Vec::new();
        for f in funcs {
            let (params, result) = self.sig(f, from)?;
            let fname = snake(&f.name);
            let wit_name = &f.name;
            let names: Vec<&Ident> = params.iter().map(|p| &p.0).collect();
            let tys: Vec<&TokenStream> = params.iter().map(|p| &p.1).collect();
            let ret = result.as_ref().map(|r| quote!(-> #r));
            methods.push(quote!(fn #fname(&mut self, #(#names: #tys),*) #ret;));
            let body = match &result {
                Some(_) => quote!((host.#fname(#(#names),*),)),
                None => quote!(host.#fname(#(#names),*)),
            };
            wraps.push(quote! {
                inst.func_wrap(
                    #wit_name,
                    |mut cx: #rt::StoreContextMut<'_, T>, (#(#names,)*): (#(#tys,)*)| {
                        let host = cx.data_mut();
                        Ok(#body)
                    },
                )?;
            });
        }
        let instance = match namespace {
            Some(ns) => quote!(linker.instance(#ns)?),
            None => quote!(linker.root()),
        };
        let tr = quote! {
            pub trait #trait_name {
                #(#methods)*
            }
        };
        let add = quote! {
            #[allow(unused_mut, unused_variables)]
            pub fn add_to_linker<T: #trait_name + 'static>(linker: &mut #rt::Linker<T>) -> #rt::Result<()> {
                let mut inst = #instance;
                #(#wraps)*
                Ok(())
            }
        };
        Ok((tr, add))
    }

    /// Typed handles + `call_*` methods for exported functions.
    fn exports(
        &mut self,
        funcs: &[&Function],
        namespace: Option<&str>,
        from: Option<&str>,
        struct_name: &Ident,
    ) -> Result<TokenStream, String> {
        let rt = rt();
        let mut fields = Vec::new();
        let mut inits = Vec::new();
        let mut calls = Vec::new();
        for f in funcs {
            let (params, result) = self.sig(f, from)?;
            let field = snake(&f.name);
            let call = format_ident!("call_{}", field.to_string().trim_start_matches("r#"));
            let call_async = format_ident!("{}_async", call);
            let names: Vec<&Ident> = params.iter().map(|p| &p.0).collect();
            let tys: Vec<&TokenStream> = params.iter().map(|p| &p.1).collect();
            let (rtup, ret, unwrap) = match &result {
                Some(r) => (quote!((#r,)), quote!(#r), quote!(.map(|(r,)| r))),
                None => (quote!(()), quote!(()), quote!()),
            };
            let export_name = match namespace {
                Some(ns) => format!("{ns}#{}", f.name),
                None => f.name.clone(),
            };
            fields.push(quote!(#field: #rt::TypedFunc<(#(#tys,)*), #rtup>));
            inits.push(quote!(#field: instance.get_typed_func::<(#(#tys,)*), #rtup>(&mut store, #export_name)?));
            calls.push(quote! {
                pub fn #call(&self, store: impl #rt::AsContextMut, #(#names: #tys),*) -> #rt::Result<#ret> {
                    self.#field.call(store, (#(#names,)*))#unwrap
                }
                #[cfg(target_arch = "wasm32")]
                pub async fn #call_async(&self, store: impl #rt::AsContextMut, #(#names: #tys),*) -> #rt::Result<#ret> {
                    self.#field.call_async(store, (#(#names,)*)).await #unwrap
                }
                /// Natively the store's data must be `Send`.
                #[cfg(not(target_arch = "wasm32"))]
                pub async fn #call_async(&self, store: impl #rt::AsContextMut<Data: Send>, #(#names: #tys),*) -> #rt::Result<#ret> {
                    self.#field.call_async(store, (#(#names,)*)).await #unwrap
                }
            });
        }
        Ok(quote! {
            pub struct #struct_name { #(#fields,)* }
            impl #struct_name {
                #[allow(unused_mut)]
                pub fn new(mut store: impl #rt::AsContextMut, instance: &#rt::Instance) -> #rt::Result<Self> {
                    Ok(Self { #(#inits,)* })
                }
                #(#calls)*
            }
        })
    }

    fn world(&mut self, id: wit_parser::WorldId) -> Result<TokenStream, String> {
        let world = &self.resolve.worlds[id];
        let rt = rt();
        let world_name = camel(&world.name);
        let mut root_items = Vec::new();
        let mut host_bounds = Vec::new();
        let mut add_calls = Vec::new();
        let mut export_fields = Vec::new();
        let mut export_inits = Vec::new();
        let mut root_imports = Vec::new();
        let mut root_exports = Vec::new();

        for (key, item) in &world.imports {
            match item {
                WorldItem::Interface { id, .. } => {
                    let iface = &self.resolve.interfaces[*id];
                    let funcs: Vec<&Function> = iface.functions.values().collect();
                    // Emit the interface's own types even if unused.
                    for t in iface.types.values() {
                        self.emit(*t)?;
                    }
                    if funcs.is_empty() {
                        continue;
                    }
                    let m = self.iface_mod(*id);
                    let ns = self.resolve.name_world_key(key);
                    let (tr, add) =
                        self.imports(&funcs, Some(&ns), Some(&m), &format_ident!("Host"))?;
                    self.mods.entry(m.clone()).or_default().extend([tr, add]);
                    let mi = format_ident!("{}", m);
                    host_bounds.push(quote!(#mi::Host));
                    add_calls.push(quote!(#mi::add_to_linker(linker)?;));
                }
                WorldItem::Function(f) => root_imports.push(f),
                WorldItem::Type { id: t, .. } => self.emit(*t)?,
            }
        }
        for (key, item) in &world.exports {
            match item {
                WorldItem::Interface { id, .. } => {
                    let iface = &self.resolve.interfaces[*id];
                    let funcs: Vec<&Function> = iface.functions.values().collect();
                    for t in iface.types.values() {
                        self.emit(*t)?;
                    }
                    let m = self.iface_mod(*id);
                    let ns = self.resolve.name_world_key(key);
                    let ex =
                        self.exports(&funcs, Some(&ns), Some(&m), &format_ident!("Exports"))?;
                    self.mods.entry(m.clone()).or_default().push(ex);
                    let mi = format_ident!("{}", m);
                    let field = snake(iface.name.as_deref().unwrap_or("exports"));
                    export_fields.push(quote!(pub #field: #mi::Exports));
                    export_inits.push(quote!(#field: #mi::Exports::new(&mut store, instance)?));
                }
                WorldItem::Function(f) => root_exports.push(f),
                WorldItem::Type { .. } => {}
            }
        }
        if !root_imports.is_empty() {
            let tn = format_ident!("{}Imports", world_name);
            let (tr, add) = self.imports(&root_imports, None, None, &tn)?;
            let mn = format_ident!(
                "{}_root_imports",
                snake(&world.name).to_string().trim_start_matches("r#")
            );
            root_items.push(quote!(#tr pub mod #mn { use super::*; #add }));
            host_bounds.push(quote!(#tn));
            add_calls.push(quote!(#mn::add_to_linker(linker)?;));
        }
        if !root_exports.is_empty() {
            let sn = format_ident!("{}RootExports", world_name);
            root_items.push(self.exports(&root_exports, None, None, &sn)?);
            export_fields.push(quote!(pub root: #sn));
            export_inits.push(quote!(root: #sn::new(&mut store, instance)?));
        }
        let bounds = if host_bounds.is_empty() {
            quote!('static)
        } else {
            quote!(#(#host_bounds)+* + 'static)
        };
        Ok(quote! {
            #(#root_items)*

            /// Typed access to an instance of this world.
            pub struct #world_name { #(#export_fields,)* }

            impl #world_name {
                /// Look up this world's exports on an instance.
                #[allow(unused_variables)]
                #[allow(unused_mut)]
                pub fn new(mut store: impl #rt::AsContextMut, instance: &#rt::Instance) -> #rt::Result<Self> {
                    Ok(Self { #(#export_inits,)* })
                }

                /// Define every imported interface on `linker`, implemented by `T`.
                #[allow(unused_variables)]
                pub fn add_to_linker<T: #bounds>(linker: &mut #rt::Linker<T>) -> #rt::Result<()> {
                    #(#add_calls)*
                    Ok(())
                }
            }
        })
    }
}
