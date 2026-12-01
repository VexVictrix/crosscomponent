//! Phase 3: dynamic linking. A UTF-8 "app" component imports a Rust host
//! function and a greeter interface; a UTF-16 "greeter" component provides
//! that interface at a newer compatible version. App → greeter calls go
//! wasm → adapter → wasm (with transcoding); app → host calls go wasm →
//! adapter → Rust, with no JS on either path.
#![cfg(target_arch = "wasm32")]

use crosscomponent::{Component, Config, Engine, Error, Instance, Linker, Store, StoreContextMut};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

/// A libc-style core module: memory plus a bump `realloc` that grows memory
/// and keeps old contents, and `reset` for post-return.
const LIBC: &str = r#"
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 1024))
  (func $realloc (export "realloc") (param i32 i32 i32 i32) (result i32)
    (local $p i32)
    global.get $bump local.get 2 i32.add i32.const 1 i32.sub
    i32.const 0 local.get 2 i32.sub i32.and local.set $p
    local.get $p local.get 3 i32.add global.set $bump
    global.get $bump memory.size i32.const 16 i32.shl i32.gt_u
    if
      global.get $bump memory.size i32.const 16 i32.shl i32.sub
      i32.const 65535 i32.add i32.const 16 i32.shr_u memory.grow drop
    end
    local.get 0
    if
      local.get $p local.get 0
      local.get 1 local.get 3 local.get 1 local.get 3 i32.lt_u select
      memory.copy
    end
    local.get $p)
  (func (export "reset") (param i32) i32.const 1024 global.set $bump)
"#;

/// UTF-16 greeter: `greet(name) -> "Hi, " + name`, `add(a, b) -> a + b`.
fn greeter() -> String {
    format!(
        r#"
(component
  (core module $m {LIBC}
    (func (export "greet") (param $p i32) (param $n i32) (result i32)
      (local $d i32) (local $ret i32)
      ;; d = realloc(2 * (n + 4)); "Hi, " as UTF-16 then the name's units
      i32.const 0 i32.const 0 i32.const 2
      local.get $n i32.const 4 i32.add i32.const 1 i32.shl
      call $realloc local.set $d
      local.get $d i32.const 0x48 i32.store16
      local.get $d i32.const 0x69 i32.store16 offset=2
      local.get $d i32.const 0x2C i32.store16 offset=4
      local.get $d i32.const 0x20 i32.store16 offset=6
      local.get $d i32.const 8 i32.add local.get $p local.get $n i32.const 1 i32.shl memory.copy
      i32.const 0 i32.const 0 i32.const 4 i32.const 8 call $realloc local.set $ret
      local.get $ret local.get $d i32.store
      local.get $ret local.get $n i32.const 4 i32.add i32.store offset=4
      local.get $ret)
    (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))
  (core instance $i (instantiate $m))
  (alias core export $i "memory" (core memory $mem))
  (alias core export $i "realloc" (core func $realloc))
  (alias core export $i "reset" (core func $reset))
  (func $greet (param "name" string) (result string)
    (canon lift (core func $i "greet") (memory $mem) (realloc $realloc) (post-return $reset)
      string-encoding=utf16))
  (func $add (param "a" u32) (param "b" u32) (result u32)
    (canon lift (core func $i "add")))
  (instance $api (export "greet" (func $greet)) (export "add" (func $add)))
  (export "my:greeter/api@1.2.3" (instance $api)))
"#
    )
}

/// UTF-8 app. Imports `my:greeter/api@1.2.0` and `my:host/log@1.0.0`.
fn app() -> String {
    format!(
        r#"
(component
  (import "my:greeter/api@1.2.0" (instance $greeter
    (export "greet" (func (param "name" string) (result string)))
    (export "add" (func (param "a" u32) (param "b" u32) (result u32)))))
  (import "my:host/log@1.0.0" (instance $log
    (export "write" (func (param "msg" string) (result u32)))))

  (core module $libc {LIBC})
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $mem))
  (alias core export $libc "realloc" (core func $realloc))

  (core func $greet (canon lower (func $greeter "greet") (memory $mem) (realloc $realloc)))
  (core func $add (canon lower (func $greeter "add")))
  (core func $write (canon lower (func $log "write") (memory $mem) (realloc $realloc)))

  (core module $main
    (import "libc" "memory" (memory 1))
    (import "imports" "greet" (func $greet (param i32 i32 i32)))
    (import "imports" "add" (func $add (param i32 i32) (result i32)))
    (import "imports" "write" (func $write (param i32 i32) (result i32)))
    ;; run(name) -> string: greet(name), log it, return the greeting.
    (func (export "run") (param $p i32) (param $n i32) (result i32)
      local.get $p local.get $n i32.const 16 call $greet
      i32.const 16 i32.load i32.const 20 i32.load call $write drop
      i32.const 16)
    ;; sum3(a, b, c) = add(add(a, b), c): scalar import, linked directly.
    (func (export "sum3") (param i32 i32 i32) (result i32)
      local.get 0 local.get 1 call $add local.get 2 call $add)
    ;; loop-greet(name, n) -> u32: call greet n times (benchmark).
    (func (export "loop-greet") (param $p i32) (param $n i32) (param $k i32) (result i32)
      (local $i i32)
      block loop
        local.get $i local.get $k i32.ge_u br_if 1
        local.get $p local.get $n i32.const 16 call $greet
        local.get $i i32.const 1 i32.add local.set $i
        br 0
      end end
      local.get $k)
    ;; loop-add(k) -> u32: call add k times (benchmark).
    (func (export "loop-add") (param $k i32) (result i32)
      (local $i i32) (local $a i32)
      block loop
        local.get $i local.get $k i32.ge_u br_if 1
        local.get $a local.get $i call $add local.set $a
        local.get $i i32.const 1 i32.add local.set $i
        br 0
      end end
      local.get $a))
  (core instance $main (instantiate $main
    (with "libc" (instance $libc))
    (with "imports" (instance
      (export "greet" (func $greet))
      (export "add" (func $add))
      (export "write" (func $write))))))

  (func (export "run") (param "name" string) (result string)
    (canon lift (core func $main "run") (memory $mem) (realloc $realloc)))
  (func (export "sum3") (param "a" u32) (param "b" u32) (param "c" u32) (result u32)
    (canon lift (core func $main "sum3")))
  (func (export "loop-greet") (param "name" string) (param "k" u32) (result u32)
    (canon lift (core func $main "loop-greet") (memory $mem) (realloc $realloc)))
  (func (export "loop-add") (param "k" u32) (result u32)
    (canon lift (core func $main "loop-add"))))
"#
    )
}

type Log = Vec<String>;

fn engine() -> Engine {
    Engine::new(&Config::default()).unwrap()
}

fn component(engine: &Engine, wat: &str) -> Component {
    Component::new(engine, &wat::parse_str(wat).unwrap()).unwrap()
}

async fn linked() -> (Store<Log>, Instance) {
    let engine = engine();
    let mut store = Store::new(&engine, Log::new());
    let mut linker = Linker::new(&engine);
    linker
        .instance("my:host/log@1.0.0")
        .unwrap()
        .func_wrap(
            "write",
            |mut cx: StoreContextMut<'_, Log>, (msg,): (String,)| {
                let n = msg.len() as u32;
                cx.data_mut().push(msg);
                Ok((n,))
            },
        )
        .unwrap();

    let greeter = linker
        .instantiate_async(&mut store, &component(&engine, &greeter()))
        .await
        .unwrap();
    linker.define_instance_exports(&store, &greeter).unwrap();
    let app = linker
        .instantiate_async(&mut store, &component(&engine, &app()))
        .await
        .unwrap();
    (store, app)
}

#[wasm_bindgen_test]
async fn guest_to_guest_and_guest_to_host() {
    let (mut store, app) = linked().await;
    let run = app
        .get_typed_func::<(&str,), (String,)>(&mut store, "run")
        .unwrap();

    // host → app (UTF-8) → greeter (UTF-16, transcoded) → back → host log
    let (out,) = run.call(&mut store, ("wörld 🌍",)).unwrap();
    assert_eq!(out, "Hi, wörld 🌍");
    assert_eq!(store.data(), &vec!["Hi, wörld 🌍".to_string()]);

    run.call(&mut store, ("again",)).unwrap();
    assert_eq!(store.data().len(), 2);
}

#[wasm_bindgen_test]
async fn adapters_are_cached_per_engine() {
    let engine = engine();
    let greeter_c = component(&engine, &greeter());
    let app_c = component(&engine, &app());
    let mut counts = Vec::new();
    for _ in 0..2 {
        let mut store = Store::new(&engine, Log::new());
        let mut linker = Linker::new(&engine);
        linker
            .instance("my:host/log@1.0.0")
            .unwrap()
            .func_wrap("write", |_: StoreContextMut<'_, Log>, (_m,): (String,)| {
                Ok((0u32,))
            })
            .unwrap();
        let g = linker
            .instantiate_async(&mut store, &greeter_c)
            .await
            .unwrap();
        linker.define_instance_exports(&store, &g).unwrap();
        linker.instantiate_async(&mut store, &app_c).await.unwrap();
        counts.push(engine.adapter_cache_len());
    }
    // The second link of the same pair compiles nothing new.
    assert!(counts[0] > 0);
    assert_eq!(counts[0], counts[1]);
}

#[wasm_bindgen_test]
async fn scalar_imports_link_directly() {
    let (mut store, app) = linked().await;
    let sum3 = app
        .get_direct_func::<(u32, u32, u32), (u32,)>(&mut store, "sum3")
        .unwrap();
    assert_eq!(sum3.call(&mut store, (1, 2, 39)).unwrap(), (42,));
}

#[wasm_bindgen_test]
async fn unresolved_import_is_reported() {
    let engine = engine();
    let mut store = Store::new(&engine, Log::new());
    let linker = Linker::new(&engine);
    let err = linker
        .instantiate_async(&mut store, &component(&engine, &app()))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, Error::UnresolvedImport { .. }), "{err}");
}

#[wasm_bindgen_test]
async fn semver_incompatible_provider_is_not_used() {
    let engine = engine();
    let mut store = Store::new(&engine, Log::new());
    let mut linker = Linker::new(&engine);
    linker
        .instance("my:host/log@1.0.0")
        .unwrap()
        .func_wrap("write", |_: StoreContextMut<'_, Log>, (_m,): (String,)| {
            Ok((0u32,))
        })
        .unwrap();
    // A 2.x greeter can't satisfy an import of 1.2.0.
    let v2 = greeter().replace("my:greeter/api@1.2.3", "my:greeter/api@2.0.0");
    let g = linker
        .instantiate_async(&mut store, &component(&engine, &v2))
        .await
        .unwrap();
    linker.define_instance_exports(&store, &g).unwrap();
    let err = linker
        .instantiate_async(&mut store, &component(&engine, &app()))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, Error::UnresolvedImport { .. }), "{err}");
}

#[wasm_bindgen_test]
async fn host_signature_mismatch_is_reported() {
    let engine = engine();
    let mut store = Store::new(&engine, Log::new());
    let mut linker = Linker::new(&engine);
    linker
        .instance("my:host/log@1.0.0")
        .unwrap()
        .func_wrap("write", |_: StoreContextMut<'_, Log>, (_m,): (String,)| {
            Ok((0u64,))
        }) // u64, not u32
        .unwrap();
    let g = linker
        .instantiate_async(&mut store, &component(&engine, &greeter()))
        .await
        .unwrap();
    linker.define_instance_exports(&store, &g).unwrap();
    let err = linker
        .instantiate_async(&mut store, &component(&engine, &app()))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, Error::TypeMismatch { .. }), "{err}");
}

#[wasm_bindgen_test]
async fn bench_guest_to_guest() {
    let (mut store, app) = linked().await;
    let loop_greet = app
        .get_typed_func::<(&str, u32), (u32,)>(&mut store, "loop-greet")
        .unwrap();
    let loop_add = app
        .get_direct_func::<(u32,), (u32,)>(&mut store, "loop-add")
        .unwrap();
    let perf = web_sys::window().unwrap().performance().unwrap();

    let k = 10_000_000u32;
    let t0 = perf.now();
    loop_add.call(&mut store, (k,)).unwrap();
    let add_ns = (perf.now() - t0) * 1e6 / k as f64;

    let k = 100_000u32;
    let t0 = perf.now();
    loop_greet.call(&mut store, ("benchmark name", k)).unwrap();
    let greet_ns = (perf.now() - t0) * 1e6 / k as f64;

    console_log!(
        "guest→guest: scalar add (direct link) {add_ns:.2} ns/call | greet(14-char string, utf8→utf16→utf8) {greet_ns:.1} ns/call"
    );
}
