//! Phase 4: resources. A provider component defines `counter` (with a
//! destructor). A consumer imports it, creates one, borrows it twice and
//! drops it. The host can also hold one (`ResourceAny`), lend it, and drop it.
#![cfg(target_arch = "wasm32")]

use crosscomponent::{BorrowAny, Component, Config, Engine, Instance, Linker, ResourceAny, Store};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

/// rep = the start value; get(c) = rep + 1000; the dtor counts drops.
const PROVIDER: &str = r#"
(component
  (core module $impl
    (global $drops (mut i32) (i32.const 0))
    (func (export "dtor") (param i32)
      global.get $drops i32.const 1 i32.add global.set $drops)
    (func (export "get") (param i32) (result i32) local.get 0 i32.const 1000 i32.add)
    (func (export "drops") (result i32) global.get $drops))
  (core instance $impl (instantiate $impl))
  (alias core export $impl "dtor" (core func $dtor))
  (type $counter (resource (rep i32) (dtor (core func $dtor))))
  (core func $new (canon resource.new $counter))
  (core module $glue
    (import "rt" "new" (func $new (param i32) (result i32)))
    (func (export "make") (param i32) (result i32) local.get 0 call $new))
  (core instance $glue (instantiate $glue (with "rt" (instance (export "new" (func $new))))))
  (export $c "counter" (type $counter))
  (func (export "make") (param "start" u32) (result (own $c))
    (canon lift (core func $glue "make")))
  (func (export "get") (param "c" (borrow $c)) (result u32)
    (canon lift (core func $impl "get")))
  (func (export "drops") (result u32)
    (canon lift (core func $impl "drops"))))
"#;

const CONSUMER: &str = r#"
(component
  (import "counter" (type $c (sub resource)))
  (import "make" (func $make-c (param "start" u32) (result (own $c))))
  (import "get" (func $get-c (param "c" (borrow $c)) (result u32)))
  (core func $make (canon lower (func $make-c)))
  (core func $get (canon lower (func $get-c)))
  (core func $drop (canon resource.drop $c))
  (core module $m
    (import "i" "make" (func $make (param i32) (result i32)))
    (import "i" "get" (func $get (param i32) (result i32)))
    (import "i" "drop" (func $drop (param i32)))
    ;; run(start) = get(h) + get(h), then drop(h)
    (func (export "run") (param $s i32) (result i32) (local $h i32) (local $v i32)
      local.get $s call $make local.set $h
      local.get $h call $get local.get $h call $get i32.add local.set $v
      local.get $h call $drop
      local.get $v)
    ;; keep(start) -> own<counter>: hand a new counter to the caller
    (func (export "keep") (param i32) (result i32) local.get 0 call $make))
  (core instance $i (instantiate $m (with "i" (instance
    (export "make" (func $make)) (export "get" (func $get)) (export "drop" (func $drop))))))
  (func (export "run") (param "start" u32) (result u32) (canon lift (core func $i "run")))
  (func (export "keep") (param "start" u32) (result (own $c)) (canon lift (core func $i "keep"))))
"#;

async fn setup() -> (Store<()>, Instance, Instance) {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    let comp = |w: &str| Component::new(&engine, &wat::parse_str(w).unwrap()).unwrap();
    let provider = linker
        .instantiate_async(&mut store, &comp(PROVIDER))
        .await
        .unwrap();
    linker.define_instance_exports(&store, &provider).unwrap();
    let consumer = linker
        .instantiate_async(&mut store, &comp(CONSUMER))
        .await
        .unwrap();
    (store, provider, consumer)
}

#[wasm_bindgen_test]
async fn consumer_creates_borrows_and_drops() {
    let (mut store, provider, consumer) = setup().await;
    let run = consumer
        .get_typed_func::<(u32,), (u32,), _>(&mut store, "run")
        .unwrap();
    let drops = provider
        .get_typed_func::<(), (u32,), _>(&mut store, "drops")
        .unwrap();

    // make(5): handle moves provider → consumer. get(h) twice: borrows lent
    // back into the provider arrive as the rep (5). drop(h): destructor runs.
    assert_eq!(run.call(&mut store, (5,)).unwrap(), (2010,));
    assert_eq!(drops.call(&mut store, ()).unwrap(), (1,));
    assert_eq!(run.call(&mut store, (1,)).unwrap(), (2002,));
    assert_eq!(drops.call(&mut store, ()).unwrap(), (2,));
}

#[wasm_bindgen_test]
async fn host_holds_lends_and_drops_a_resource() {
    let (mut store, provider, consumer) = setup().await;
    let keep = consumer
        .get_typed_func::<(u32,), (ResourceAny,), _>(&mut store, "keep")
        .unwrap();
    let get = provider
        .get_typed_func::<(BorrowAny,), (u32,), _>(&mut store, "get")
        .unwrap();
    let drops = provider
        .get_typed_func::<(), (u32,), _>(&mut store, "drops")
        .unwrap();

    // provider → consumer → host: the handle moves twice.
    let (r,) = keep.call(&mut store, (7,)).unwrap();
    assert_eq!(get.call(&mut store, (r.borrow(),)).unwrap(), (1007,));
    assert_eq!(get.call(&mut store, (r.borrow(),)).unwrap(), (1007,));
    assert_eq!(drops.call(&mut store, ()).unwrap(), (0,));
    r.resource_drop(&mut store);
    assert_eq!(drops.call(&mut store, ()).unwrap(), (1,));
}

#[wasm_bindgen_test]
async fn bench_resource_calls() {
    let (mut store, provider, consumer) = setup().await;
    let run = consumer
        .get_typed_func::<(u32,), (u32,), _>(&mut store, "run")
        .unwrap();
    let keep = consumer
        .get_typed_func::<(u32,), (ResourceAny,), _>(&mut store, "keep")
        .unwrap();
    let get = provider
        .get_typed_func::<(BorrowAny,), (u32,), _>(&mut store, "get")
        .unwrap();
    let perf = web_sys::window().unwrap().performance().unwrap();

    let n = 200_000;
    let t0 = perf.now();
    for i in 0..n {
        run.call(&mut store, (i,)).unwrap();
    }
    let run_ns = (perf.now() - t0) * 1e6 / n as f64;

    let (r,) = keep.call(&mut store, (1,)).unwrap();
    let t0 = perf.now();
    for _ in 0..n {
        get.call(&mut store, (r.borrow(),)).unwrap();
    }
    let get_ns = (perf.now() - t0) * 1e6 / n as f64;
    console_log!(
        "resources: run (new + move + 2 borrows + drop w/ dtor, guest↔guest) {run_ns:.1} ns | host borrow call {get_ns:.1} ns"
    );
}
