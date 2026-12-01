//! Compositions made by the real `wac` CLI (sources in tests/wac, rebuilt
//! by `python tests/guests/build.py --wac`).
#![cfg(target_arch = "wasm32")]

use crosscomponent::{Component, Config, Engine, Linker, Store, StoreContextMut};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

fn setup() -> (Engine, Store<u32>, Linker<u32>) {
    let engine = Engine::new(&Config::default()).unwrap();
    let store = Store::new(&engine, 0u32);
    let mut linker = Linker::new(&engine);
    linker
        .root()
        .func_wrap("ping", |mut cx: StoreContextMut<'_, u32>, (): ()| {
            *cx.data_mut() += 1;
            Ok((100u32,))
        })
        .unwrap();
    (engine, store, linker)
}

/// `wac plug user.wasm --plug math.wasm`: two nested components, one
/// instance's export wired into the other's import.
#[wasm_bindgen_test]
async fn wac_plug() {
    let (engine, mut store, linker) = setup();
    let c = Component::new(&engine, include_bytes!("fixtures/wac/plugged.wasm")).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst
        .get_typed_func::<(u32,), (u32,)>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, (4,)).unwrap(), (108,));
}

/// tests/wac/reexport.wac: re-exports the composition's own `ping` import
/// as `ping2`, next to nested instances' exports.
#[wasm_bindgen_test]
async fn wac_reexported_import() {
    let (engine, mut store, linker) = setup();
    let c = Component::new(&engine, include_bytes!("fixtures/wac/reexport.wasm")).unwrap();
    assert_eq!(c.plan().reexports.len(), 1, "{:?}", c.plan().reexports);
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst
        .get_typed_func::<(u32,), (u32,)>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, (1,)).unwrap(), (102,));
    let double = inst
        .get_typed_func::<(u32,), (u32,)>(&mut store, "my:math/ops@1.0.0#double")
        .unwrap();
    assert_eq!(double.call(&mut store, (8,)).unwrap(), (16,));

    // Another component importing `ping` links through the re-export
    // straight to the host function.
    let mut via = Linker::new(&engine);
    via.define_instance_exports(&store, &inst).unwrap();
    let user = Component::new(
        &engine,
        &wat::parse_str(
            r#"(component
                 (import "ping2" (func $p (result u32)))
                 (core func $pc (canon lower (func $p)))
                 (core module $m (import "x" "p" (func $p (result i32)))
                   (func (export "go") (result i32) call $p))
                 (core instance $i (instantiate $m (with "x" (instance (export "p" (func $pc))))))
                 (func (export "go") (result u32) (canon lift (core func $i "go"))))"#,
        )
        .unwrap(),
    )
    .unwrap();
    let user = via.instantiate_async(&mut store, &user).await.unwrap();
    let go = user.get_typed_func::<(), (u32,)>(&mut store, "go").unwrap();
    assert_eq!(go.call(&mut store, ()).unwrap(), (100,));
    assert_eq!(*store.data(), 2);
}

/// tests/wac/instreexport.wac: exports an instance that a nested component
/// re-exported from its own import.
#[wasm_bindgen_test]
async fn wac_nested_reexport() {
    let (engine, mut store, linker) = setup();
    let c = Component::new(&engine, include_bytes!("fixtures/wac/instreexport.wasm")).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let double = inst
        .get_typed_func::<(u32,), (u32,)>(&mut store, "my:math/ops@1.0.0#double")
        .unwrap();
    assert_eq!(double.call(&mut store, (5,)).unwrap(), (10,));
    let own = inst
        .get_typed_func::<(), (u32,)>(&mut store, "own")
        .unwrap();
    assert_eq!(own.call(&mut store, ()).unwrap(), (5,));
}

/// `wac plug counter_user.wasm --plug counter.wasm`: a resource defined in
/// one nested component, created, borrowed and dropped by another (through
/// wasmtime's fused adapters and our resource-transfer hooks).
#[wasm_bindgen_test]
async fn wac_plug_with_resources() {
    let (engine, mut store, linker) = setup();
    let c = Component::new(&engine, include_bytes!("fixtures/wac/counter_plugged.wasm")).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst
        .get_typed_func::<(u32,), (u32,)>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, (5,)).unwrap(), (2010,));
    assert_eq!(run.call_async(&mut store, (1,)).await.unwrap(), (2002,));
}

fn log_linker(engine: &Engine) -> Linker<u32> {
    let mut linker = Linker::new(engine);
    linker
        .instance("my:host/log@1.0.0")
        .unwrap()
        .func_wrap(
            "write",
            |mut cx: StoreContextMut<'_, u32>, (msg,): (String,)| {
                *cx.data_mut() += 1;
                Ok((msg.len() as u32,))
            },
        )
        .unwrap();
    linker
}

/// `wac plug app.wasm --plug greeter8.wasm`: strings between nested
/// components (UTF-8 on both sides).
#[wasm_bindgen_test]
async fn wac_plug_with_strings() {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, 0u32);
    let linker = log_linker(&engine);
    let c = Component::new(&engine, include_bytes!("fixtures/wac/strings8.wasm")).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst
        .get_typed_func::<(&str,), (String,)>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, ("wasm",)).unwrap().0, "Hi, wasm");
    assert_eq!(*store.data(), 1);
}

/// `wac plug app.wasm --plug greeter16.wasm`: the greeter is UTF-16, so
/// wasmtime's fused adapter transcodes.
#[wasm_bindgen_test]
async fn wac_plug_with_transcoding() {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, 0u32);
    let linker = log_linker(&engine);
    let c = Component::new(&engine, include_bytes!("fixtures/wac/strings16.wasm")).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst
        .get_typed_func::<(&str,), (String,)>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, ("wäsm",)).unwrap().0, "Hi, wäsm");
}
