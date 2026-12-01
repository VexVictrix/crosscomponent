//! Dynamic values: calling exports and defining host functions whose types
//! are only known at runtime, against the real wit-bindgen greeter guest.
#![cfg(target_arch = "wasm32")]

use crosscomponent::web::wasi::{self, WasiCtx, WasiView};
use crosscomponent::{
    Component, Config, Engine, Error, Instance, Linker, Store, StoreContextMut, Type, Val,
};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

const API: &str = "my:greeter/api@1.2.3";
const HOST: &str = "my:greeter/host@1.2.3";

#[derive(Default)]
struct State {
    wasi: WasiCtx,
    log: Vec<String>,
    /// Make `lookup` return a value of the wrong type.
    bad_lookup: bool,
}

impl WasiView for State {
    fn wasi(&mut self) -> &mut WasiCtx {
        &mut self.wasi
    }
}

fn s(x: &str) -> Val {
    Val::String(x.into())
}

fn person(name: &str, age: u32, tags: &[&str]) -> Val {
    Val::Record(vec![
        ("name".into(), s(name)),
        ("age".into(), Val::U32(age)),
        (
            "tags".into(),
            Val::List(tags.iter().map(|t| s(t)).collect()),
        ),
    ])
}

/// The greeter's host interface, defined only with `func_new`: no Rust
/// types for its WIT anywhere.
fn host_linker(engine: &Engine) -> Linker<State> {
    let mut linker = Linker::new(engine);
    wasi::add_to_linker(&mut linker).unwrap();
    linker
        .instance(HOST)
        .unwrap()
        .func_new("log", |mut cx: StoreContextMut<'_, State>, params, _| {
            let [Val::String(msg)] = params else {
                return Err(Error::msg(format!("log: {params:?}")));
            };
            cx.data_mut().log.push(msg.clone());
            Ok(())
        })
        .unwrap()
        .func_new(
            "lookup",
            |cx: StoreContextMut<'_, State>, params, results| {
                let [Val::String(name)] = params else {
                    return Err(Error::msg("lookup: bad params"));
                };
                results[0] = if cx.data().bad_lookup {
                    Val::U32(7)
                } else if name == "ada" {
                    Val::Result(Ok(Some(Box::new(person("ada", 36, &["math"])))))
                } else {
                    Val::Result(Err(Some(Box::new(s(&format!("no such person: {name}"))))))
                };
                Ok(())
            },
        )
        .unwrap()
        .func_new(
            "allowed",
            |_: StoreContextMut<'_, State>, params, results| {
                let root = params == [s("root")];
                let flags: &[&str] = if root {
                    &["read", "write", "exec"]
                } else {
                    &["read"]
                };
                results[0] = Val::Flags(flags.iter().map(|f| f.to_string()).collect());
                Ok(())
            },
        )
        .unwrap();
    linker
}

async fn setup() -> (Store<State>, Instance) {
    let engine = Engine::new(&Config::default()).unwrap();
    let component =
        Component::new(&engine, include_bytes!("fixtures/greeter_wasip2.wasm")).unwrap();
    let mut store = Store::new(&engine, State::default());
    let linker = host_linker(&engine);
    let inst = linker
        .instantiate_async(&mut store, &component)
        .await
        .unwrap();
    (store, inst)
}

fn api(f: &str) -> String {
    format!("{API}#{f}")
}

#[wasm_bindgen_test]
async fn reflection_lists_names_and_types() {
    let engine = Engine::new(&Config::default()).unwrap();
    let c = Component::new(&engine, include_bytes!("fixtures/greeter_wasip2.wasm")).unwrap();
    let exports = c.exports();
    let (_, greet) = exports.iter().find(|(n, _)| *n == api("greet")).unwrap();
    let (pname, pty) = &greet.params[0];
    assert_eq!(pname, "p");
    let Type::Record(fields) = pty else {
        panic!("{pty:?}")
    };
    let names: Vec<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["name", "age", "tags"]);
    assert_eq!(greet.results, [Type::String]);
    let imports = c.imports();
    assert!(
        imports.iter().any(|(i, f, _)| i == HOST && f == "lookup"),
        "{imports:?}"
    );
}

#[wasm_bindgen_test]
async fn records_lists_variants_and_host_calls() {
    let (mut store, inst) = setup().await;
    let greet = inst.get_func(&mut store, &api("greet")).unwrap();
    let mut out = [Val::Bool(false)];
    greet
        .call(&mut store, &[person("Ada", 36, &["a", "bé"])], &mut out)
        .unwrap();
    assert_eq!(out[0], s("Hello, Ada (36) [a, bé]"));
    assert_eq!(store.data().log, ["greeting Ada"]);

    let classify = inst.get_func(&mut store, &api("classify")).unwrap();
    classify
        .call(&mut store, &[Val::U32(70)], &mut out)
        .unwrap();
    assert_eq!(out[0], Val::Enum("sad".into()));

    let area = inst.get_func(&mut store, &api("area")).unwrap();
    let rect = Val::Variant(
        "rect".into(),
        Some(Box::new(Val::Tuple(vec![
            Val::Float64(2.0),
            Val::Float64(3.5),
        ]))),
    );
    area.call(&mut store, &[rect], &mut out).unwrap();
    assert_eq!(out[0], Val::Float64(7.0));
    area.call(&mut store, &[Val::Variant("dot".into(), None)], &mut out)
        .unwrap();
    assert_eq!(out[0], Val::Float64(0.0));

    let oldest = inst.get_func(&mut store, &api("oldest")).unwrap();
    let people = Val::List(vec![person("a", 3, &[]), person("b", 90, &["x"])]);
    oldest.call(&mut store, &[people], &mut out).unwrap();
    assert_eq!(out[0], Val::Option(Some(Box::new(person("b", 90, &["x"])))));
    oldest
        .call(&mut store, &[Val::List(vec![])], &mut out)
        .unwrap();
    assert_eq!(out[0], Val::Option(None));
}

#[wasm_bindgen_test]
async fn results_and_flags_through_dynamic_host_functions() {
    let (mut store, inst) = setup().await;
    let find = inst.get_func(&mut store, &api("find")).unwrap();
    let mut out = [Val::Bool(false)];
    find.call(&mut store, &[s("ada")], &mut out).unwrap();
    assert_eq!(
        out[0],
        Val::Result(Ok(Some(Box::new(person("ada", 36, &["math", "found"])))))
    );
    find.call_async(&mut store, &[s("bob")], &mut out)
        .await
        .unwrap();
    assert_eq!(
        out[0],
        Val::Result(Err(Some(Box::new(s("no such person: bob")))))
    );

    let grant = inst.get_func(&mut store, &api("grant")).unwrap();
    let flags = |f: &[&str]| Val::Flags(f.iter().map(|x| x.to_string()).collect());
    grant
        .call(&mut store, &[s("ada"), flags(&["write"])], &mut out)
        .unwrap();
    assert_eq!(out[0], flags(&["read", "write"]));
    grant
        .call(&mut store, &[s("root"), flags(&[])], &mut out)
        .unwrap();
    assert_eq!(out[0], flags(&["read", "write"]));
}

#[wasm_bindgen_test]
async fn bad_values_are_errors_before_the_call() {
    let (mut store, inst) = setup().await;
    let greet = inst.get_func(&mut store, &api("greet")).unwrap();
    let mut out = [Val::Bool(false)];
    let wrong_field = Val::Record(vec![
        ("nom".into(), s("x")),
        ("age".into(), Val::U32(1)),
        ("tags".into(), Val::List(vec![])),
    ]);
    let cases = [
        (vec![], "expected 1 values"),
        (vec![Val::U32(1)], "got a u32"),
        (vec![wrong_field], "expected field `name`"),
        (
            vec![person("x", 1, &[]), Val::Bool(true)],
            "expected 1 values",
        ),
    ];
    for (params, want) in cases {
        let err = greet.call(&mut store, &params, &mut out).unwrap_err();
        assert!(err.to_string().contains(want), "{err}");
    }
    let classify = inst.get_func(&mut store, &api("classify")).unwrap();
    assert!(classify.call(&mut store, &[Val::U32(1)], &mut []).is_err());
    // Nothing ran, and the instance is still usable.
    assert!(store.data().log.is_empty());
    classify.call(&mut store, &[Val::U32(1)], &mut out).unwrap();
    assert_eq!(out[0], Val::Enum("happy".into()));
}

#[wasm_bindgen_test]
async fn wrong_result_from_dynamic_host_function_traps() {
    let (mut store, inst) = setup().await;
    store.data_mut().bad_lookup = true;
    let find = inst.get_func(&mut store, &api("find")).unwrap();
    let mut out = [Val::Bool(false)];
    let err = find
        .call_async(&mut store, &[s("ada")], &mut out)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::TypeMismatch { .. }), "{err}");
}

const NET: &str = r#"
(component
  (import "my:host/net@1.0.0" (instance $net
    (export "fetch" (func (param "url" string) (result string)))))
  (core module $libc
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 1024))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      global.get $bump local.set $p
      global.get $bump local.get 3 i32.add global.set $bump
      local.get $p))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $mem))
  (alias core export $libc "realloc" (core func $realloc))
  (core func $fetch (canon lower (func $net "fetch") (memory $mem) (realloc $realloc)))
  (core module $m
    (import "net" "fetch" (func $fetch (param i32 i32 i32)))
    (func (export "run") (param i32 i32) (result i32)
      local.get 0 local.get 1 i32.const 64 call $fetch i32.const 64))
  (core instance $i (instantiate $m (with "net" (instance (export "fetch" (func $fetch))))))
  (func (export "run") (param "url" string) (result string)
    (canon lift (core func $i "run") (memory $mem) (realloc $realloc))))
"#;

#[wasm_bindgen_test]
async fn async_dynamic_host_function() {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, 0u32);
    let mut linker = Linker::new(&engine);
    linker
        .instance("my:host/net@1.0.0")
        .unwrap()
        .func_new_async(
            "fetch",
            |mut cx: StoreContextMut<'_, u32>, params, results| {
                Box::new(async move {
                    let p = js_sys::Promise::resolve(&wasm_bindgen::JsValue::from(1));
                    wasm_bindgen_futures::JsFuture::from(p).await.unwrap();
                    *cx.data_mut() += 1;
                    let [Val::String(url)] = params else {
                        return Err(Error::msg("bad params"));
                    };
                    results[0] = Val::String(format!("body of {url}"));
                    Ok(())
                })
            },
        )
        .unwrap();
    let c = Component::new(&engine, &wat::parse_str(NET).unwrap()).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst.get_func(&mut store, "run").unwrap();
    let mut out = [Val::Bool(false)];
    run.call_async(&mut store, &[s("x.test")], &mut out)
        .await
        .unwrap();
    assert_eq!(out[0], s("body of x.test"));
    assert_eq!(*store.data(), 1);
}

#[wasm_bindgen_test]
async fn bench_dynamic_vs_typed() {
    let (mut store, inst) = setup().await;
    let typed = inst
        .get_typed_func::<(u32,), (u32,)>(&mut store, &api("classify"))
        .err();
    // classify returns an enum, which has no plain Rust type here; compare
    // on `greet` (record in, string out) and `classify` dynamically only.
    assert!(typed.is_some());
    let classify = inst.get_func(&mut store, &api("classify")).unwrap();
    let greet = inst.get_func(&mut store, &api("greet")).unwrap();
    let perf = web_sys::window().unwrap().performance().unwrap();
    let mut out = [Val::Bool(false)];
    let n = 100_000;
    let t0 = perf.now();
    for i in 0..n {
        classify
            .call(&mut store, &[Val::U32(i % 100)], &mut out)
            .unwrap();
    }
    let c_ns = (perf.now() - t0) * 1e6 / n as f64;
    let p = [person("Ada", 36, &["a", "b"])];
    let n = 20_000;
    let t0 = perf.now();
    for _ in 0..n {
        greet.call(&mut store, &p, &mut out).unwrap();
        store.data_mut().log.clear();
    }
    let g_ns = (perf.now() - t0) * 1e6 / n as f64;
    console_log!(
        "dynamic Val: classify(u32) -> enum {c_ns:.1} ns | greet(record) -> string, with dynamic host log {g_ns:.1} ns"
    );
}
