//! Host functions: store access, calling back into guests, errors that trap
//! the guest, re-entry checks, async functions that use the store, `flags`,
//! and `wasi:cli/exit`.
#![cfg(target_arch = "wasm32")]

use crosscomponent::web::wasi::{self, WasiCtx};
use crosscomponent::{
    Component, Config, Engine, Error, Instance, Linker, Store, StoreContextMut, TypedFunc,
};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

crosscomponent::flags! {
    /// flags perms { read, write, exec }
    struct Perms { const READ = "read"; const WRITE = "write"; const EXEC = "exec"; }
}

crosscomponent::flags! {
    /// Ten flags: a 16-bit canonical layout.
    struct Wide {
        const W0 = "w0"; const W1 = "w1"; const W2 = "w2"; const W3 = "w3"; const W4 = "w4";
        const W5 = "w5"; const W6 = "w6"; const W7 = "w7"; const W8 = "w8"; const W9 = "w9";
    }
}

const APP: &str = r#"
(component
  (import "my:host/env@1.0.0" (instance $env
    (type $perms (flags "read" "write" "exec"))
    (export "perms" (type $p (eq $perms)))
    (export "fail" (func (param "code" u32) (result u32)))
    (export "callback" (func (param "x" u32) (result u32)))
    (export "callback-async" (func (param "x" u32) (result u32)))
    (export "check" (func (param "p" $p) (result $p)))
    (export "fail-async" (func (param "ms" u32) (result string)))))
  (alias export $env "perms" (type $perms))
  (type $wide (flags "w0" "w1" "w2" "w3" "w4" "w5" "w6" "w7" "w8" "w9"))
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
  (core func $fail (canon lower (func $env "fail")))
  (core func $callback (canon lower (func $env "callback")))
  (core func $callback_async (canon lower (func $env "callback-async")))
  (core func $check (canon lower (func $env "check")))
  (core func $fail_async (canon lower (func $env "fail-async") (memory $mem) (realloc $realloc)))
  (core module $m
    (import "libc" "memory" (memory 1))
    (import "env" "fail" (func $fail (param i32) (result i32)))
    (import "env" "callback" (func $callback (param i32) (result i32)))
    (import "env" "callback-async" (func $callback_async (param i32) (result i32)))
    (import "env" "check" (func $check (param i32) (result i32)))
    (import "env" "fail-async" (func $fail_async (param i32 i32)))
    (func (export "try-fail") (param i32) (result i32) local.get 0 call $fail)
    (func (export "via-host") (param i32) (result i32) local.get 0 call $callback)
    (func (export "via-host-async") (param i32) (result i32) local.get 0 call $callback_async)
    (func (export "toggle") (param i32) (result i32) local.get 0 i32.const 2 i32.xor)
    (func (export "wide-not") (param i32) (result i32) local.get 0 i32.const 0x3ff i32.xor)
    (func (export "round-trip") (param i32) (result i32) local.get 0 call $check)
    (func (export "wait") (param i32) (result i32)
      local.get 0 i32.const 64 call $fail_async i32.const 64)
    (func (export "add1") (param i32) (result i32) local.get 0 i32.const 1 i32.add))
  (core instance $i (instantiate $m
    (with "libc" (instance $libc))
    (with "env" (instance
      (export "fail" (func $fail))
      (export "callback" (func $callback))
      (export "callback-async" (func $callback_async))
      (export "check" (func $check))
      (export "fail-async" (func $fail_async))))))
  (export $pe "perms" (type $perms))
  (export $we "wide" (type $wide))
  (func (export "try-fail") (param "code" u32) (result u32) (canon lift (core func $i "try-fail")))
  (func (export "via-host") (param "x" u32) (result u32) (canon lift (core func $i "via-host")))
  (func (export "via-host-async") (param "x" u32) (result u32)
    (canon lift (core func $i "via-host-async")))
  (func (export "toggle") (param "p" $pe) (result $pe) (canon lift (core func $i "toggle")))
  (func (export "wide-not") (param "w" $we) (result $we) (canon lift (core func $i "wide-not")))
  (func (export "round-trip") (param "p" $pe) (result $pe) (canon lift (core func $i "round-trip")))
  (func (export "wait") (param "ms" u32) (result string)
    (canon lift (core func $i "wait") (memory $mem) (realloc $realloc)))
  (func (export "add1") (param "x" u32) (result u32) (canon lift (core func $i "add1"))))
"#;

const DOUBLER: &str = r#"
(component
  (core module $m
    (func (export "double") (param i32) (result i32) local.get 0 i32.const 2 i32.mul))
  (core instance $i (instantiate $m))
  (func (export "double") (param "x" u32) (result u32) (canon lift (core func $i "double"))))
"#;

type U32Fn = TypedFunc<(u32,), (u32,)>;

#[derive(Default)]
struct State {
    /// What `callback` calls.
    target: Option<U32Fn>,
    calls: Vec<String>,
}

async fn sleep_ms(ms: i32) {
    let p = js_sys::Promise::new(&mut |resolve, _| {
        web_sys::window()
            .unwrap()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms)
            .unwrap();
    });
    wasm_bindgen_futures::JsFuture::from(p).await.unwrap();
}

fn linker(engine: &Engine) -> Linker<State> {
    let mut linker = Linker::new(engine);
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
                // Calls a guest export from inside a host function.
                let (y,) = f.call(&mut cx, (x,))?;
                cx.data_mut().calls.push(format!("callback {x} -> {y}"));
                Ok((y,))
            },
        )
        .unwrap()
        .func_wrap_async(
            "callback-async",
            |mut cx: StoreContextMut<'_, State>, (x,): (u32,)| {
                Box::new(async move {
                    sleep_ms(5).await;
                    let f = cx.data().target.clone().expect("no target");
                    let (y,) = f.call_async(&mut cx, (x,)).await?;
                    cx.data_mut()
                        .calls
                        .push(format!("callback-async {x} -> {y}"));
                    Ok((y,))
                })
            },
        )
        .unwrap()
        .func_wrap("check", |_: StoreContextMut<'_, State>, (p,): (Perms,)| {
            Ok((p | Perms::EXEC,))
        })
        .unwrap()
        .func_wrap_async(
            "fail-async",
            |mut cx: StoreContextMut<'_, State>, (ms,): (u32,)| {
                Box::new(async move {
                    sleep_ms(ms as i32).await;
                    cx.data_mut().calls.push(format!("waited {ms}"));
                    if ms > 10 {
                        return Err(Error::msg("too slow"));
                    }
                    Ok((format!("slept {ms} ms"),))
                })
            },
        )
        .unwrap();
    linker
}

async fn setup() -> (Store<State>, Instance, Instance) {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, State::default());
    let mut linker = linker(&engine);
    let app = Component::new(&engine, &wat::parse_str(APP).unwrap()).unwrap();
    let doubler = Component::new(&engine, &wat::parse_str(DOUBLER).unwrap()).unwrap();
    let app = linker.instantiate_async(&mut store, &app).await.unwrap();
    let doubler = linker
        .instantiate_async(&mut store, &doubler)
        .await
        .unwrap();
    // Unused, but shows instances can be linked while host functions exist.
    linker.define_instance_exports(&store, &doubler).unwrap();
    (store, app, doubler)
}

#[wasm_bindgen_test]
async fn host_error_traps_guest_and_is_returned() {
    let (mut store, app, doubler) = setup().await;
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
    // The guest trapped, so nothing in the store may be entered again.
    assert!(add1.call_async(&mut store, (2,)).await.is_err());
    let double = doubler
        .get_typed_func::<(u32,), (u32,)>(&mut store, "double")
        .unwrap();
    assert!(double.call_async(&mut store, (4,)).await.is_err());
    assert_eq!(store.data().calls, ["fail 0", "fail 7"]);
}

#[wasm_bindgen_test]
async fn host_function_calls_another_instance() {
    let (mut store, app, doubler) = setup().await;
    let double = doubler
        .get_typed_func::<(u32,), (u32,)>(&mut store, "double")
        .unwrap();
    store.data_mut().target = Some(double);
    let via = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "via-host")
        .unwrap();
    // app -> host -> doubler, synchronously and through call_async.
    assert_eq!(via.call(&mut store, (21,)).unwrap(), (42,));
    assert_eq!(via.call_async(&mut store, (5,)).await.unwrap(), (10,));
    assert_eq!(
        store.data().calls,
        ["callback 21 -> 42", "callback 5 -> 10"]
    );
}

#[wasm_bindgen_test]
async fn async_host_function_awaits_another_instance() {
    let (mut store, app, doubler) = setup().await;
    let double = doubler
        .get_typed_func::<(u32,), (u32,)>(&mut store, "double")
        .unwrap();
    store.data_mut().target = Some(double);
    let via = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "via-host-async")
        .unwrap();
    assert_eq!(via.call_async(&mut store, (8,)).await.unwrap(), (16,));
    assert_eq!(store.data().calls, ["callback-async 8 -> 16"]);
}

#[wasm_bindgen_test]
async fn reentering_the_caller_is_an_error() {
    let (mut store, app, _) = setup().await;
    // The host function tries to call back into the instance calling it.
    let add1 = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "add1")
        .unwrap();
    store.data_mut().target = Some(add1.clone());
    let via = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "via-host")
        .unwrap();
    let err = via.call_async(&mut store, (1,)).await.unwrap_err();
    assert!(
        matches!(&err, Error::Trap(m) if m.contains("already on the stack")),
        "{err}"
    );
    // The host function returned that error, which trapped the store.
    assert!(add1.call_async(&mut store, (1,)).await.is_err());
}

#[wasm_bindgen_test]
async fn async_host_function_uses_store_and_fails() {
    let (mut store, app, _) = setup().await;
    let wait = app
        .get_typed_func::<(u32,), (String,)>(&mut store, "wait")
        .unwrap();
    let (s,) = wait.call_async(&mut store, (3,)).await.unwrap();
    assert_eq!(s, "slept 3 ms");
    let err = wait.call_async(&mut store, (15,)).await.unwrap_err();
    assert!(
        matches!(&err, Error::Host(e) if e.to_string() == "too slow"),
        "{err}"
    );
    assert_eq!(store.data().calls, ["waited 3", "waited 15"]);
    // The failure trapped the store.
    assert!(wait.call_async(&mut store, (1,)).await.is_err());
}

#[wasm_bindgen_test]
async fn flags_cross_both_ways() {
    let (mut store, app, _) = setup().await;
    let toggle = app
        .get_typed_func::<(Perms,), (Perms,)>(&mut store, "toggle")
        .unwrap();
    let round = app
        .get_typed_func::<(Perms,), (Perms,)>(&mut store, "round-trip")
        .unwrap();
    let wide = app
        .get_typed_func::<(Wide,), (Wide,)>(&mut store, "wide-not")
        .unwrap();

    let (p,) = toggle.call(&mut store, (Perms::READ,)).unwrap();
    assert_eq!(p, Perms::READ | Perms::WRITE);
    let (p,) = round.call(&mut store, (Perms::WRITE,)).unwrap();
    assert_eq!(p, Perms::WRITE | Perms::EXEC);
    let (w,) = wide.call(&mut store, (Wide::W0 | Wide::W9,)).unwrap();
    assert_eq!(w, !(Wide::W0 | Wide::W9));
    assert!(w.contains(Wide::W8) && !w.contains(Wide::W9));
    // A flags type with the wrong number of labels doesn't match.
    assert!(
        app.get_typed_func::<(Wide,), (Wide,)>(&mut store, "toggle")
            .is_err()
    );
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

#[wasm_bindgen_test]
async fn wasi_exit_is_an_error_with_the_status() {
    let engine = Engine::new(&Config::default()).unwrap();
    let c = Component::new(&engine, &wat::parse_str(EXITER).unwrap()).unwrap();
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    // Exiting unwinds the guest like a trap, so each run gets a fresh store.
    for (fail, code) in [(false, 0), (true, 1)] {
        let mut store = Store::new(&engine, WasiCtx::capturing());
        let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
        let run = inst
            .get_typed_func::<(bool,), ()>(&mut store, "run")
            .unwrap();
        let err = run.call_async(&mut store, (fail,)).await.unwrap_err();
        assert!(matches!(err, Error::Exit(c) if c == code), "{err}");
    }
}

#[wasm_bindgen_test]
async fn bench_host_callback() {
    let (mut store, app, doubler) = setup().await;
    let double = doubler
        .get_typed_func::<(u32,), (u32,)>(&mut store, "double")
        .unwrap();
    store.data_mut().target = Some(double.clone());
    let via = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "via-host")
        .unwrap();
    let add1 = app
        .get_typed_func::<(u32,), (u32,)>(&mut store, "add1")
        .unwrap();
    let perf = web_sys::window().unwrap().performance().unwrap();
    let n = 20_000;
    let t0 = perf.now();
    for i in 0..n {
        add1.call(&mut store, (i,)).unwrap();
    }
    let plain = (perf.now() - t0) * 1e6 / n as f64;
    store.data_mut().calls.clear();
    let t0 = perf.now();
    for i in 0..n {
        via.call(&mut store, (i,)).unwrap();
        store.data_mut().calls.clear();
    }
    let cb = (perf.now() - t0) * 1e6 / n as f64;
    console_log!("typed call {plain:.1} ns | guest -> host -> other guest -> back {cb:.1} ns");
}
