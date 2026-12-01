//! Phase 5: async host functions (JSPI), `call_async`, catchable traps, and
//! a real Rust std guest whose `thread::sleep` suspends instead of freezing
//! the page.
#![cfg(target_arch = "wasm32")]

use std::cell::Cell;
use std::rc::Rc;

use crosscomponent::web::wasi::{self, WasiCtx};
use crosscomponent::{Component, Config, Engine, Error, Linker, Store, StoreContextMut};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

async fn sleep_ms(ms: i32) {
    let p = js_sys::Promise::new(&mut |resolve, _| {
        web_sys::window()
            .unwrap()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms)
            .unwrap();
    });
    wasm_bindgen_futures::JsFuture::from(p).await.unwrap();
}

fn now() -> f64 {
    web_sys::window().unwrap().performance().unwrap().now()
}

/// Counts event-loop turns while it runs: proof the page isn't frozen.
fn ticker() -> Rc<Cell<u32>> {
    let ticks = Rc::new(Cell::new(0));
    let t = ticks.clone();
    wasm_bindgen_futures::spawn_local(async move {
        for _ in 0..200 {
            sleep_ms(2).await;
            t.set(t.get() + 1);
        }
    });
    ticks
}

const GUEST: &str = r#"
(component
  (import "my:host/net@1.0.0" (instance $net
    (export "fetch-len" (func (param "url" string) (result u32)))
    (export "note" (func (param "n" u32)))))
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
  (core func $note (canon lower (func $net "note")))
  (core module $m
    (import "libc" "memory" (memory 1))
    (import "net" "fetch-len" (func $fetch (param i32 i32) (result i32)))
    (import "net" "note" (func $note (param i32)))
    ;; two async host calls with a sync host call in between
    (func (export "run") (param $p i32) (param $n i32) (result i32) (local $a i32)
      local.get $p local.get $n call $fetch local.set $a
      local.get $a call $note
      local.get $a local.get $p local.get $n call $fetch i32.add)
    (func (export "boom") (result i32) unreachable)
    (func (export "ok") (result i32) i32.const 7))
  (core instance $i (instantiate $m
    (with "libc" (instance $libc))
    (with "net" (instance (export "fetch-len" (func $fetch)) (export "note" (func $note))))))
  (func (export "run") (param "url" string) (result u32)
    (canon lift (core func $i "run") (memory $mem) (realloc $realloc)))
  (func (export "boom") (result u32) (canon lift (core func $i "boom")))
  (func (export "ok") (result u32) (canon lift (core func $i "ok"))))
"#;

#[derive(Default)]
struct Net {
    notes: Vec<u32>,
    fetches: u32,
}

async fn net_guest() -> (Store<Net>, crosscomponent::Instance) {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, Net::default());
    let mut linker = Linker::new(&engine);
    linker
        .instance("my:host/net@1.0.0")
        .unwrap()
        .func_wrap_async(
            "fetch-len",
            |mut cx: StoreContextMut<'_, Net>, (url,): (String,)| {
                Box::new(async move {
                    sleep_ms(20).await; // stands in for real I/O
                    // The store is still usable after the await.
                    cx.data_mut().fetches += 1;
                    Ok((url.len() as u32 * 10,))
                })
            },
        )
        .unwrap()
        .func_wrap("note", |mut cx: StoreContextMut<'_, Net>, (n,): (u32,)| {
            cx.data_mut().notes.push(n);
            Ok(())
        })
        .unwrap();
    let c = Component::new(&engine, &wat::parse_str(GUEST).unwrap()).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    (store, inst)
}

#[wasm_bindgen_test]
async fn guest_suspends_on_async_host_function() {
    let (mut store, inst) = net_guest().await;
    let run = inst
        .get_typed_func::<(&str,), (u32,)>(&mut store, "run")
        .unwrap();
    let ticks = ticker();
    let t0 = now();
    let (n,) = run.call_async(&mut store, ("https://x",)).await.unwrap();
    let ms = now() - t0;

    assert_eq!(n, 180);
    assert_eq!(
        store.data().notes,
        [90],
        "sync host call between suspensions"
    );
    assert_eq!(store.data().fetches, 2);
    assert!(ms >= 38.0, "two 20 ms suspensions, took {ms:.1} ms");
    assert!(
        ticks.get() >= 5,
        "event loop kept running: {} ticks",
        ticks.get()
    );
}

#[wasm_bindgen_test]
async fn traps_are_errors_with_call_async() {
    let (mut store, inst) = net_guest().await;
    let boom = inst
        .get_typed_func::<(), (u32,)>(&mut store, "boom")
        .unwrap();
    let ok = inst.get_typed_func::<(), (u32,)>(&mut store, "ok").unwrap();
    let err = boom.call_async(&mut store, ()).await.unwrap_err();
    assert!(
        matches!(&err, Error::Trap(m) if m.contains("unreachable")),
        "{err}"
    );
    // After a trap nothing in the store may be entered again (as in
    // wasmtime); a new store works.
    let err = ok.call_async(&mut store, ()).await.unwrap_err();
    assert!(err.to_string().contains("trapped"), "{err}");
    let (mut store, inst) = net_guest().await;
    let ok = inst.get_typed_func::<(), (u32,)>(&mut store, "ok").unwrap();
    assert_eq!(ok.call_async(&mut store, ()).await.unwrap(), (7,));
}

#[wasm_bindgen_test]
async fn two_stores_suspended_at_once() {
    let (mut s1, i1) = net_guest().await;
    let (mut s2, i2) = net_guest().await;
    let r1 = i1
        .get_typed_func::<(&str,), (u32,)>(&mut s1, "run")
        .unwrap();
    let r2 = i2
        .get_typed_func::<(&str,), (u32,)>(&mut s2, "run")
        .unwrap();
    // Interleaved suspensions: each resume must find its own store.
    let (a, b) = futures_join(
        r1.call_async(&mut s1, ("a",)),
        r2.call_async(&mut s2, ("bbbb",)),
    )
    .await;
    assert_eq!(a.unwrap(), (20,));
    assert_eq!(b.unwrap(), (80,));
    assert_eq!(s1.data().notes, [10]);
    assert_eq!(s2.data().notes, [40]);
}

/// Minimal join of two futures (avoids a `futures` dependency).
async fn futures_join<A: std::future::Future, B: std::future::Future>(
    a: A,
    b: B,
) -> (A::Output, B::Output) {
    use std::pin::pin;
    use std::task::Poll;
    let (mut a, mut b) = (pin!(a), pin!(b));
    let (mut ra, mut rb) = (None, None);
    std::future::poll_fn(|cx| {
        if ra.is_none() {
            if let Poll::Ready(v) = a.as_mut().poll(cx) {
                ra = Some(v);
            }
        }
        if rb.is_none() {
            if let Poll::Ready(v) = b.as_mut().poll(cx) {
                rb = Some(v);
            }
        }
        if ra.is_some() && rb.is_some() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    (ra.unwrap(), rb.unwrap())
}

#[wasm_bindgen_test]
async fn rust_thread_sleep_suspends_instead_of_freezing() {
    let engine = Engine::new(&Config::default()).unwrap();
    let component =
        Component::new(&engine, include_bytes!("fixtures/sleeper_wasip2.wasm")).unwrap();
    let mut store = Store::new(&engine, WasiCtx::capturing());
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    let inst = linker
        .instantiate_async(&mut store, &component)
        .await
        .unwrap();
    let name = component
        .plan()
        .exports
        .iter()
        .find(|e| e.name == "run")
        .map(|e| format!("{}#run", e.interface.as_deref().unwrap()))
        .unwrap();
    let run = inst
        .get_typed_func::<(), (Result<(), ()>,)>(&mut store, &name)
        .unwrap();

    let ticks = ticker();
    let t0 = now();
    run.call_async(&mut store, ()).await.unwrap().0.unwrap();
    let ms = now() - t0;
    let out = store.data().captured();
    console_log!("sleeper ({ms:.1} ms, {} ticker turns):\n{out}", ticks.get());
    assert!(out.contains("tick 3"), "{out}");
    assert!(ms >= 70.0, "three 25 ms sleeps took {ms:.1} ms");
    assert!(
        ticks.get() >= 10,
        "page stayed responsive: {} ticks",
        ticks.get()
    );
}

#[wasm_bindgen_test]
async fn bench_call_async_overhead() {
    let (mut store, inst) = net_guest().await;
    let ok = inst.get_typed_func::<(), (u32,)>(&mut store, "ok").unwrap();
    // Enough iterations for V8 to optimize the loop (fewer measure baseline code).
    let n = 200_000;
    let t0 = now();
    for _ in 0..n {
        ok.call(&mut store, ()).unwrap();
    }
    let sync_ns = (now() - t0) * 1e6 / n as f64;
    let t0 = now();
    for _ in 0..n {
        ok.call_async(&mut store, ()).await.unwrap();
    }
    let async_ns = (now() - t0) * 1e6 / n as f64;
    console_log!(
        "no-op export: call {sync_ns:.1} ns | call_async (promising + promise) {async_ns:.1} ns"
    );
}
