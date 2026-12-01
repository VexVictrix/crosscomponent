//! Conformance tests that build and run unchanged on both backends:
//! natively (wasmtime, `cargo test`) and in the browser
//! (`cargo test --target wasm32-unknown-unknown`).

use crosscomponent::wasi::{self, WasiCtx, WasiView};
use crosscomponent::{
    Borrow, Component, Config, Engine, Error, Instance, Linker, Resource, Store, StoreContextMut,
    Type, TypedFunc, Val,
};

#[cfg(target_arch = "wasm32")]
use wasm_bindgen_test::wasm_bindgen_test as portable_test;
#[cfg(target_arch = "wasm32")]
wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);
#[cfg(not(target_arch = "wasm32"))]
use tokio::test as portable_test;

fn engine() -> Engine {
    Engine::new(&Config::default()).unwrap()
}

fn component(engine: &Engine, wat: &str) -> Component {
    Component::new(engine, &wat::parse_str(wat).unwrap()).unwrap()
}

// ---- WASI: a real Rust std program ----

const HELLO: &[u8] = include_bytes!("fixtures/hello_wasip2.wasm");

fn run_export(c: &Component) -> String {
    c.exports()
        .into_iter()
        .map(|(n, _)| n)
        .find(|n| n.starts_with("wasi:cli/run@") && n.ends_with("#run"))
        .expect("wasi:cli/run export")
}

#[portable_test]
async fn wasi_hello_world() {
    let engine = engine();
    let c = Component::new(&engine, HELLO).unwrap();
    let mut store = Store::new(&engine, WasiCtx::capturing());
    store.data_mut().args = vec!["hello".into(), "--flag".into()];
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst
        .get_typed_func::<(), (Result<(), ()>,)>(&mut store, &run_export(&c))
        .unwrap();
    assert_eq!(run.call_async(&mut store, ()).await.unwrap(), (Ok(()),));
    let out = store.data().captured();
    for line in [
        "hello from wasm32-wasip2",
        "args=2",
        "sum=55",
        "map=42",
        "clock_ok=true",
        "héllo wörld 🌍",
        "this goes to stderr",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
}

const EXITER: &str = r#"
(component
  (import "wasi:cli/exit@0.2.0" (instance $exit
    (export "exit" (func (param "status" (result))))))
  (core func $exit (canon lower (func $exit "exit")))
  (core module $m
    (import "x" "exit" (func $exit (param i32)))
    (func (export "run") (param i32) local.get 0 call $exit unreachable))
  (core instance $i (instantiate $m (with "x" (instance (export "exit" (func $exit))))))
  (func (export "run") (param "fail" bool) (canon lift (core func $i "run"))))
"#;

#[portable_test]
async fn wasi_exit_status() {
    let engine = engine();
    let mut store = Store::new(&engine, WasiCtx::capturing());
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    let inst = linker
        .instantiate_async(&mut store, &component(&engine, EXITER))
        .await
        .unwrap();
    let run = inst
        .get_typed_func::<(bool,), ()>(&mut store, "run")
        .unwrap();
    let err = run.call_async(&mut store, (true,)).await.unwrap_err();
    assert!(matches!(err, Error::Exit(1)), "{err}");
}

// ---- WASI stdin ----

const CAT: &[u8] = include_bytes!("fixtures/cat_wasip2.wasm");

#[portable_test]
async fn wasi_stdin_is_read_to_the_end() {
    let engine = engine();
    let c = Component::new(&engine, CAT).unwrap();
    let mut store = Store::new(&engine, WasiCtx::capturing());
    let input = "line one\nline two: héllo 🌍\n".repeat(500);
    store.data_mut().set_stdin(input.clone());
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst
        .get_typed_func::<(), (Result<(), ()>,)>(&mut store, &run_export(&c))
        .unwrap();
    assert_eq!(run.call_async(&mut store, ()).await.unwrap(), (Ok(()),));
    assert_eq!(store.data().captured(), input);
}

// ---- Host functions: store access, errors, callbacks, flags ----

crosscomponent::flags! {
    struct Perms { const READ = "read"; const WRITE = "write"; const EXEC = "exec"; }
}

const APP: &str = r#"
(component
  (import "my:host/env@1.0.0" (instance $env
    (type $perms (flags "read" "write" "exec"))
    (export "perms" (type $p (eq $perms)))
    (export "fail" (func (param "code" u32) (result u32)))
    (export "callback" (func (param "x" u32) (result u32)))
    (export "check" (func (param "p" $p) (result $p)))))
  (alias export $env "perms" (type $perms))
  (core func $fail (canon lower (func $env "fail")))
  (core func $callback (canon lower (func $env "callback")))
  (core func $check (canon lower (func $env "check")))
  (core module $m
    (import "env" "fail" (func $fail (param i32) (result i32)))
    (import "env" "callback" (func $callback (param i32) (result i32)))
    (import "env" "check" (func $check (param i32) (result i32)))
    (func (export "try-fail") (param i32) (result i32) local.get 0 call $fail)
    (func (export "via-host") (param i32) (result i32) local.get 0 call $callback)
    (func (export "toggle") (param i32) (result i32) local.get 0 i32.const 2 i32.xor)
    (func (export "round-trip") (param i32) (result i32) local.get 0 call $check)
    (func (export "add1") (param i32) (result i32) local.get 0 i32.const 1 i32.add))
  (core instance $i (instantiate $m
    (with "env" (instance
      (export "fail" (func $fail)) (export "callback" (func $callback)) (export "check" (func $check))))))
  (export $pe "perms" (type $perms))
  (func (export "try-fail") (param "code" u32) (result u32) (canon lift (core func $i "try-fail")))
  (func (export "via-host") (param "x" u32) (result u32) (canon lift (core func $i "via-host")))
  (func (export "toggle") (param "p" $pe) (result $pe) (canon lift (core func $i "toggle")))
  (func (export "round-trip") (param "p" $pe) (result $pe) (canon lift (core func $i "round-trip")))
  (func (export "add1") (param "x" u32) (result u32) (canon lift (core func $i "add1"))))
"#;

const DOUBLER: &str = r#"
(component
  (core module $m
    (func (export "double") (param i32) (result i32) local.get 0 i32.const 2 i32.mul))
  (core instance $i (instantiate $m))
  (func (export "double") (param "x" u32) (result u32) (canon lift (core func $i "double"))))
"#;

#[derive(Default)]
struct State {
    target: Option<TypedFunc<(u32,), (u32,)>>,
    calls: Vec<String>,
}

async fn host_setup() -> (Store<State>, Instance, Instance) {
    let engine = engine();
    let mut store = Store::new(&engine, State::default());
    let mut linker = Linker::new(&engine);
    linker
        .instance("my:host/env@1.0.0")
        .unwrap()
        .func_wrap(
            "fail",
            |mut cx: StoreContextMut<'_, State>, (code,): (u32,)| {
                cx.data_mut().calls.push(format!("fail {code}"));
                if code != 0 {
                    return Err(Error::msg(format!("host refused code {code}")));
                }
                Ok((0u32,))
            },
        )
        .unwrap()
        .func_wrap(
            "callback",
            |mut cx: StoreContextMut<'_, State>, (x,): (u32,)| {
                let f = cx.data().target.clone().expect("no target");
                let (y,) = f.call(&mut cx, (x,))?;
                cx.data_mut().calls.push(format!("callback {x} -> {y}"));
                Ok((y,))
            },
        )
        .unwrap()
        .func_wrap("check", |_: StoreContextMut<'_, State>, (p,): (Perms,)| {
            Ok((p | Perms::EXEC,))
        })
        .unwrap();
    let app = linker
        .instantiate_async(&mut store, &component(&engine, APP))
        .await
        .unwrap();
    let doubler = linker
        .instantiate_async(&mut store, &component(&engine, DOUBLER))
        .await
        .unwrap();
    (store, app, doubler)
}

#[portable_test]
async fn host_errors_are_returned_and_the_store_stays_usable() {
    let (mut store, app, doubler) = host_setup().await;
    let try_fail = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "try-fail")
        .unwrap();
    let add1 = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "add1")
        .unwrap();
    assert_eq!(try_fail.call_async(&mut store, (0,)).await.unwrap(), (0,));
    let err = try_fail.call_async(&mut store, (7,)).await.unwrap_err();
    assert!(
        matches!(&err, Error::Host(e) if e.to_string() == "host refused code 7"),
        "{err}"
    );
    // A trap poisons the whole store, on both backends.
    assert!(add1.call_async(&mut store, (1,)).await.is_err());
    let double = doubler
        .get_typed_func::<(u32,), (u32,)>(&mut store, "double")
        .unwrap();
    assert!(double.call_async(&mut store, (4,)).await.is_err());
    assert_eq!(store.data().calls, ["fail 0", "fail 7"]);
}

#[portable_test]
async fn host_function_calls_another_instance() {
    let (mut store, app, doubler) = host_setup().await;
    let double = doubler
        .get_typed_func::<(u32,), (u32,)>(&mut store, "double")
        .unwrap();
    store.data_mut().target = Some(double);
    let via = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "via-host")
        .unwrap();
    assert_eq!(via.call(&mut store, (21,)).unwrap(), (42,));
    assert_eq!(store.data().calls, ["callback 21 -> 42"]);
}

#[portable_test]
async fn reentering_the_caller_is_an_error() {
    let (mut store, app, _) = host_setup().await;
    let add1 = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "add1")
        .unwrap();
    store.data_mut().target = Some(add1.clone());
    let via = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "via-host")
        .unwrap();
    let err = via.call_async(&mut store, (1,)).await.unwrap_err();
    assert!(
        matches!(&err, Error::Trap(m) if m.contains("on the stack")),
        "{err}"
    );
}

#[portable_test]
async fn flags_both_ways() {
    let (mut store, app, _) = host_setup().await;
    let toggle = app
        .get_typed_func::<(Perms,), (Perms,)>(&mut store, "toggle")
        .unwrap();
    let round = app
        .get_typed_func::<(Perms,), (Perms,)>(&mut store, "round-trip")
        .unwrap();
    assert_eq!(
        toggle.call(&mut store, (Perms::READ,)).unwrap(),
        (Perms::READ | Perms::WRITE,)
    );
    assert_eq!(
        round.call(&mut store, (Perms::WRITE,)).unwrap(),
        (Perms::WRITE | Perms::EXEC,)
    );
}

// ---- Async host functions ----

const ASYNC_GUEST: &str = r#"
(component
  (import "my:host/net@1.0.0" (instance $net
    (export "fetch-len" (func (param "url" string) (result u32)))))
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
  (core func $fetch (canon lower (func $net "fetch-len") (memory $mem) (realloc $realloc)))
  (core module $m
    (import "net" "fetch-len" (func $fetch (param i32 i32) (result i32)))
    (func (export "run") (param i32 i32) (result i32)
      local.get 0 local.get 1 call $fetch local.get 0 local.get 1 call $fetch i32.add))
  (core instance $i (instantiate $m (with "net" (instance (export "fetch-len" (func $fetch))))))
  (func (export "run") (param "url" string) (result u32)
    (canon lift (core func $i "run") (memory $mem) (realloc $realloc))))
"#;

/// A future that's pending once, so the guest really suspends.
async fn yield_once() {
    let mut first = true;
    std::future::poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await
}

#[portable_test]
async fn async_host_function_uses_store_after_await() {
    let engine = engine();
    let mut store = Store::new(&engine, 0u32);
    let mut linker = Linker::new(&engine);
    linker
        .instance("my:host/net@1.0.0")
        .unwrap()
        .func_wrap_async(
            "fetch-len",
            |mut cx: StoreContextMut<'_, u32>, (url,): (String,)| {
                Box::new(async move {
                    yield_once().await;
                    *cx.data_mut() += 1;
                    Ok((url.len() as u32 * 10,))
                })
            },
        )
        .unwrap();
    let inst = linker
        .instantiate_async(&mut store, &component(&engine, ASYNC_GUEST))
        .await
        .unwrap();
    let run = inst
        .get_typed_func::<(&str,), (u32,)>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call_async(&mut store, ("abc",)).await.unwrap(), (60,));
    assert_eq!(*store.data(), 2);
}

// ---- Host-defined resources ----

struct Files {
    open: Vec<Option<(String, u32)>>,
    log: Vec<String>,
}

struct File;

const FILE_USER: &str = r#"
(component
  (import "my:host/files@1.0.0" (instance $files
    (export "file" (type (sub resource)))
    (export "open" (func (param "name" string) (result (own 0))))
    (export "[method]file.size" (func (param "self" (borrow 0)) (result u32)))
    (export "close" (func (param "f" (own 0))))))
  (alias export $files "file" (type $file))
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
  (core func $open (canon lower (func $files "open") (memory $mem) (realloc $realloc)))
  (core func $size (canon lower (func $files "[method]file.size")))
  (core func $close (canon lower (func $files "close")))
  (core func $drop (canon resource.drop $file))
  (core module $m
    (import "libc" "memory" (memory 1))
    (import "f" "open" (func $open (param i32 i32) (result i32)))
    (import "f" "size" (func $size (param i32) (result i32)))
    (import "f" "close" (func $close (param i32)))
    (import "f" "drop" (func $drop (param i32)))
    ;; open a file, read its size twice; close one, drop the other
    (func (export "run") (param $p i32) (param $n i32) (result i32)
      (local $a i32) (local $b i32) (local $s i32)
      local.get $p local.get $n call $open local.set $a
      local.get $p local.get $n call $open local.set $b
      local.get $a call $size local.get $b call $size i32.add local.set $s
      local.get $a call $close
      local.get $b call $drop
      local.get $s))
  (core instance $i (instantiate $m
    (with "libc" (instance $libc))
    (with "f" (instance (export "open" (func $open)) (export "size" (func $size))
                        (export "close" (func $close)) (export "drop" (func $drop))))))
  (func (export "run") (param "name" string) (result u32)
    (canon lift (core func $i "run") (memory $mem) (realloc $realloc))))
"#;

#[portable_test]
async fn guest_uses_host_defined_resource() {
    let engine = engine();
    let mut store = Store::new(
        &engine,
        Files {
            open: vec![],
            log: vec![],
        },
    );
    let mut linker = Linker::new(&engine);
    linker
        .instance("my:host/files@1.0.0")
        .unwrap()
        .resource::<File>("file", |f: &mut Files, rep| {
            let (name, _) = f.open[rep as usize].take().unwrap();
            f.log.push(format!("dtor {name}#{rep}"));
        })
        .unwrap()
        .func_wrap(
            "open",
            |mut cx: StoreContextMut<'_, Files>, (name,): (String,)| {
                let f = cx.data_mut();
                let size = name.len() as u32 * 10;
                f.open.push(Some((name, size)));
                Ok((Resource::<File>::new_own(f.open.len() as u32 - 1),))
            },
        )
        .unwrap()
        .func_wrap(
            "[method]file.size",
            |cx: StoreContextMut<'_, Files>, (file,): (Borrow<File>,)| {
                Ok((cx.data().open[file.rep() as usize].as_ref().unwrap().1,))
            },
        )
        .unwrap()
        .func_wrap(
            "close",
            |mut cx: StoreContextMut<'_, Files>, (file,): (Resource<File>,)| {
                let f = cx.data_mut();
                let (name, _) = f.open[file.rep() as usize].take().unwrap();
                f.log.push(format!("close {name}#{}", file.rep()));
                Ok(())
            },
        )
        .unwrap();
    let inst = linker
        .instantiate_async(&mut store, &component(&engine, FILE_USER))
        .await
        .unwrap();
    let run = inst
        .get_typed_func::<(&str,), (u32,)>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, ("notes",)).unwrap(), (100,));
    assert_eq!(store.data().log, ["close notes#0", "dtor notes#1"]);
}

// ---- Linking instances ----

const MATH: &str = r#"
(component
  (core module $m
    (func (export "double") (param i32) (result i32) local.get 0 i32.const 2 i32.mul))
  (core instance $i (instantiate $m))
  (func $double (param "x" u32) (result u32) (canon lift (core func $i "double")))
  (instance $ops (export "double" (func $double)))
  (export "my:math/ops@1.0.0" (instance $ops)))
"#;
const USER: &str = r#"
(component
  (import "my:math/ops@1.0.0" (instance $ops (export "double" (func (param "x" u32) (result u32)))))
  (import "ping" (func $ping (result u32)))
  (core func $double (canon lower (func $ops "double")))
  (core func $p (canon lower (func $ping)))
  (core module $m
    (import "x" "double" (func $double (param i32) (result i32)))
    (import "x" "ping" (func $ping (result i32)))
    (func (export "run") (param i32) (result i32)
      local.get 0 call $double call $ping i32.add))
  (core instance $i (instantiate $m
    (with "x" (instance (export "double" (func $double)) (export "ping" (func $p))))))
  (func (export "run") (param "x" u32) (result u32) (canon lift (core func $i "run"))))
"#;

#[portable_test]
async fn one_instance_satisfies_another() {
    let engine = engine();
    let mut store = Store::new(&engine, 0u32);
    let mut linker = Linker::new(&engine);
    linker
        .root()
        .func_wrap("ping", |mut cx: StoreContextMut<'_, u32>, (): ()| {
            *cx.data_mut() += 1;
            Ok((100u32,))
        })
        .unwrap();
    let math = linker
        .instantiate_async(&mut store, &component(&engine, MATH))
        .await
        .unwrap();
    linker.define_instance_exports(&store, &math).unwrap();
    let user = linker
        .instantiate_async(&mut store, &component(&engine, USER))
        .await
        .unwrap();
    let run = user
        .get_typed_func::<(u32,), (u32,)>(&mut store, "run")
        .unwrap();
    // `call_async`: natively, imports linked from an instance are async.
    assert_eq!(run.call_async(&mut store, (4,)).await.unwrap(), (108,));
    assert_eq!(*store.data(), 1);
}

const NESTED: &str = r#"
(component
  (core module $m
    (func (export "f") (result i32) i32.const 9)
    (func (export "g") (result i32) i32.const 11))
  (core instance $i (instantiate $m))
  (func $f (result u32) (canon lift (core func $i "f")))
  (func $g (result u32) (canon lift (core func $i "g")))
  (instance $deep (export "g" (func $g)))
  (instance $inner (export "f" (func $f)) (export "deep" (instance $deep)))
  (instance $outer (export "inner" (instance $inner)))
  (export "my:outer/api@1.0.0" (instance $outer)))
"#;

#[portable_test]
async fn nested_exports_by_path() {
    let engine = engine();
    let mut store = Store::new(&engine, ());
    let linker = Linker::new(&engine);
    let c = component(&engine, NESTED);
    let mut names: Vec<String> = c.exports().into_iter().map(|(n, _)| n).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "my:outer/api@1.0.0#inner/deep/g",
            "my:outer/api@1.0.0#inner/f"
        ]
    );
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let g = inst
        .get_typed_func::<(), (u32,)>(&mut store, "my:outer/api@1.0.0#inner/deep/g")
        .unwrap();
    assert_eq!(g.call(&mut store, ()).unwrap(), (11,));
}

// ---- The greeter (a wit-bindgen guest): bindgen! and dynamic values ----

crosscomponent::bindgen!({ path: "tests/wit/greeter.wit", world: "greeter" });

use my_greeter_types::{Mood, Perms as GPerms, Person, Shape};

struct Greet {
    wasi: WasiCtx,
    log: Vec<String>,
}

impl WasiView for Greet {
    fn wasi(&mut self) -> &mut WasiCtx {
        &mut self.wasi
    }
}

impl my_greeter_host::Host for Greet {
    fn log(&mut self, msg: String) {
        self.log.push(msg);
    }
    fn lookup(&mut self, name: String) -> Result<Person, String> {
        match name.as_str() {
            "ada" => Ok(Person {
                name,
                age: 36,
                tags: vec!["math".into()],
            }),
            _ => Err(format!("no such person: {name}")),
        }
    }
    fn allowed(&mut self, name: String) -> GPerms {
        if name == "root" {
            GPerms::all()
        } else {
            GPerms::READ
        }
    }
}

const GREETER: &[u8] = include_bytes!("fixtures/greeter_wasip2.wasm");

fn greet_store(engine: &Engine) -> Store<Greet> {
    Store::new(
        engine,
        Greet {
            wasi: WasiCtx::capturing(),
            log: vec![],
        },
    )
}

#[portable_test]
async fn bindgen_greeter() {
    let engine = engine();
    let c = Component::new(&engine, GREETER).unwrap();
    let mut store = greet_store(&engine);
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    Greeter::add_to_linker(&mut linker).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let g = Greeter::new(&mut store, &inst).unwrap();
    let p = Person {
        name: "Ada".into(),
        age: 36,
        tags: vec!["a".into(), "bé".into()],
    };
    assert_eq!(
        g.api.call_greet_async(&mut store, p).await.unwrap(),
        "Hello, Ada (36) [a, bé]"
    );
    assert_eq!(store.data().log, ["greeting Ada"]);
    assert_eq!(
        g.api.call_classify_async(&mut store, 70).await.unwrap(),
        Mood::Sad
    );
    let area = g
        .api
        .call_area_async(&mut store, Shape::Rect((2.0, 3.5)))
        .await
        .unwrap();
    assert_eq!(area, 7.0);
    let found = g
        .api
        .call_find_async(&mut store, "ada".into())
        .await
        .unwrap();
    assert_eq!(found.unwrap().tags, ["math", "found"]);
    let err = g
        .api
        .call_find_async(&mut store, "bob".into())
        .await
        .unwrap();
    assert_eq!(err, Err("no such person: bob".into()));
    let p = g
        .api
        .call_grant_async(&mut store, "root".into(), GPerms::empty())
        .await
        .unwrap();
    assert_eq!(p, GPerms::READ | GPerms::WRITE);
}

fn s(x: &str) -> Val {
    Val::String(x.into())
}

#[portable_test]
async fn dynamic_values_with_func_new() {
    let engine = engine();
    let c = Component::new(&engine, GREETER).unwrap();
    let (_, greet_ty) = c
        .exports()
        .into_iter()
        .find(|(n, _)| n == "my:greeter/api@1.2.3#greet")
        .unwrap();
    assert!(matches!(&greet_ty.params[0].1, Type::Record(f) if f.len() == 3));

    let mut store = greet_store(&engine);
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    linker
        .instance("my:greeter/host@1.2.3")
        .unwrap()
        .func_new("log", |mut cx: StoreContextMut<'_, Greet>, params, _| {
            if let [Val::String(m)] = params {
                cx.data_mut().log.push(m.clone());
            }
            Ok(())
        })
        .unwrap()
        .func_new(
            "lookup",
            |_: StoreContextMut<'_, Greet>, params, results| {
                results[0] = Val::Result(Err(Some(Box::new(s(&format!("none: {params:?}"))))));
                Ok(())
            },
        )
        .unwrap()
        .func_new("allowed", |_: StoreContextMut<'_, Greet>, _, results| {
            results[0] = Val::Flags(vec!["read".into()]);
            Ok(())
        })
        .unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let greet = inst
        .get_func(&mut store, "my:greeter/api@1.2.3#greet")
        .unwrap();
    let person = Val::Record(vec![
        ("name".into(), s("Ada")),
        ("age".into(), Val::U32(36)),
        ("tags".into(), Val::List(vec![s("x")])),
    ]);
    let mut out = [Val::Bool(false)];
    greet
        .call_async(&mut store, &[person], &mut out)
        .await
        .unwrap();
    assert_eq!(out[0], s("Hello, Ada (36) [x]"));
    assert_eq!(store.data().log, ["greeting Ada"]);
    let grant = inst
        .get_func(&mut store, "my:greeter/api@1.2.3#grant")
        .unwrap();
    grant
        .call_async(
            &mut store,
            &[s("x"), Val::Flags(vec!["write".into()])],
            &mut out,
        )
        .await
        .unwrap();
    assert_eq!(out[0], Val::Flags(vec!["read".into(), "write".into()]));
}
