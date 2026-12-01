//! Phase 1: decompose a real component in the browser, instantiate it with
//! the public API, and call a scalar export through the host table.
#![cfg(target_arch = "wasm32")]

use crosscomponent::{Component, Config, Engine, Error, Linker, Store};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

const MATH: &str = r#"
(component
  (core module $m
    (func (export "add") (param i32 i32) (result i32)
      local.get 0 local.get 1 i32.add)
    (func (export "mul") (param f64 f64) (result f64)
      local.get 0 local.get 1 f64.mul)
    (func (export "is-even") (param i64) (result i32)
      local.get 0 i64.const 1 i64.and i64.eqz))
  (core instance $i (instantiate $m))
  (func (export "add") (param "a" u32) (param "b" u32) (result u32)
    (canon lift (core func $i "add")))
  (func $mul (param "a" f64) (param "b" f64) (result f64)
    (canon lift (core func $i "mul")))
  (func $even (param "n" u64) (result bool)
    (canon lift (core func $i "is-even")))
  (instance $ops (export "mul" (func $mul)) (export "is-even" (func $even)))
  (export "my:math/ops@1.0.0" (instance $ops)))
"#;

async fn setup() -> (Store<()>, crosscomponent::Instance) {
    let engine = Engine::new(&Config::default()).expect("multi-memory supported");
    let component = Component::new(&engine, &wat::parse_str(MATH).unwrap()).unwrap();
    let mut store = Store::new(&engine, ());
    let linker = Linker::new(&engine);
    let instance = linker
        .instantiate_async(&mut store, &component)
        .await
        .unwrap();
    (store, instance)
}

#[wasm_bindgen_test]
async fn calls_root_and_interface_exports() {
    let (mut store, inst) = setup().await;

    let add = inst
        .get_typed_func::<(u32, u32), (u32,), _>(&mut store, "add")
        .unwrap();
    assert_eq!(add.call_async(&mut store, (40, 2)).await.unwrap(), (42,));
    // u32 wraps the same as the guest's i32.add
    assert_eq!(add.call(&mut store, (u32::MAX, 2)).unwrap(), (1,));

    let mul = inst
        .get_typed_func::<(f64, f64), (f64,), _>(&mut store, "my:math/ops@1.0.0#mul")
        .unwrap();
    assert_eq!(mul.call(&mut store, (1.5, 4.0)).unwrap(), (6.0,));

    let even = inst
        .get_typed_func::<(u64,), (bool,), _>(&mut store, "my:math/ops@1.0.0#is-even")
        .unwrap();
    assert_eq!(even.call(&mut store, (10,)).unwrap(), (true,));
    assert_eq!(even.call(&mut store, (7,)).unwrap(), (false,));
}

#[wasm_bindgen_test]
async fn rejects_wrong_types_and_names() {
    let (mut store, inst) = setup().await;
    assert!(matches!(
        inst.get_typed_func::<(i32, i32), (i32,), _>(&mut store, "add"),
        Err(Error::TypeMismatch { .. })
    ));
    assert!(matches!(
        inst.get_typed_func::<(), (), _>(&mut store, "nope"),
        Err(Error::UnresolvedImport { .. })
    ));
}

#[wasm_bindgen_test]
async fn bench_scalar_call() {
    let (mut store, inst) = setup().await;
    let direct = inst
        .get_direct_func::<(u32, u32), (u32,), _>(&mut store, "add")
        .unwrap();
    let typed = inst
        .get_typed_func::<(u32, u32), (u32,), _>(&mut store, "add")
        .unwrap();
    let perf = web_sys::window().unwrap().performance().unwrap();
    let iters = 5_000_000u32;
    let expected = (0..iters).fold(0u32, |a, i| a.wrapping_add(i));

    let t0 = perf.now();
    let mut acc = 0u32;
    for i in 0..iters {
        acc = direct.call(&mut store, (acc, i)).unwrap().0;
    }
    let d = perf.now() - t0;
    assert_eq!(acc, expected);

    let t0 = perf.now();
    let mut acc = 0u32;
    for i in 0..iters {
        acc = typed.call(&mut store, (acc, i)).unwrap().0;
    }
    let t = perf.now() - t0;
    assert_eq!(acc, expected);
    console_log!(
        "scalar add: direct {:.2} ns/call | typed (adapter) {:.2} ns/call",
        d * 1e6 / iters as f64,
        t * 1e6 / iters as f64
    );
}
