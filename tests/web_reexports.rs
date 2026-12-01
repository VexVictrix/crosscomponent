//! Components that pass imports through: top-level re-exports (as `wac`
//! compositions emit), lowered imports lifted as exports, and exports nested
//! more than one instance deep.
#![cfg(target_arch = "wasm32")]

use crosscomponent::{Component, Config, Engine, Error, Linker, Store, StoreContextMut, Val};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

/// Exports `my:math/ops@1.0.0` with `double`.
const MATH: &str = r#"
(component
  (core module $m
    (func (export "double") (param i32) (result i32) local.get 0 i32.const 2 i32.mul))
  (core instance $i (instantiate $m))
  (func $double (param "x" u32) (result u32) (canon lift (core func $i "double")))
  (instance $ops (export "double" (func $double)))
  (export "my:math/ops@1.0.0" (instance $ops)))
"#;

/// Imports the math interface and a host `ping`, and re-exports both
/// unchanged, next to a function of its own.
const PASS: &str = r#"
(component
  (import "my:math/ops@1.0.0" (instance $ops (export "double" (func (param "x" u32) (result u32)))))
  (import "ping" (func $ping (result u32)))
  (core module $m (func (export "own") (result i32) i32.const 5))
  (core instance $i (instantiate $m))
  (func $own (result u32) (canon lift (core func $i "own")))
  (export "own" (func $own))
  (export "my:math/ops@1.0.0" (instance $ops))
  (export "ping" (func $ping)))
"#;

/// Imports `my:math/ops@1.0.0#double` and `ping`, and calls both.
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

fn ping_linker(engine: &Engine) -> Linker<u32> {
    let mut linker = Linker::new(engine);
    linker
        .root()
        .func_wrap("ping", |mut cx: StoreContextMut<'_, u32>, (): ()| {
            *cx.data_mut() += 1;
            Ok((100u32,))
        })
        .unwrap();
    linker
}

#[wasm_bindgen_test]
async fn reexported_imports_forward_to_their_providers() {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, 0u32);
    let mut linker = ping_linker(&engine);
    let math = Component::new(&engine, &wat::parse_str(MATH).unwrap()).unwrap();
    let math = linker.instantiate_async(&mut store, &math).await.unwrap();
    linker.define_instance_exports(&store, &math).unwrap();

    let pass_c = Component::new(&engine, &wat::parse_str(PASS).unwrap()).unwrap();
    assert_eq!(pass_c.plan().reexports.len(), 2);
    let pass = linker.instantiate_async(&mut store, &pass_c).await.unwrap();

    // The host can call the re-exported interface through `pass`; it runs
    // in `math`.
    let double = pass
        .get_typed_func::<(u32,), (u32,)>(&mut store, "my:math/ops@1.0.0#double")
        .unwrap();
    assert_eq!(double.call(&mut store, (21,)).unwrap(), (42,));
    let own = pass
        .get_typed_func::<(), (u32,)>(&mut store, "own")
        .unwrap();
    assert_eq!(own.call(&mut store, ()).unwrap(), (5,));
    let names: Vec<String> = pass.exports(&store).into_iter().map(|(n, _)| n).collect();
    assert!(
        names.contains(&"my:math/ops@1.0.0#double".to_string()),
        "{names:?}"
    );

    // A host function re-exported back to the host isn't callable that way.
    let err = pass
        .get_typed_func::<(), (u32,)>(&mut store, "ping")
        .err()
        .unwrap();
    assert!(matches!(err, Error::Unimplemented(_)), "{err}");

    // Another component links against `pass`'s re-exports, getting the
    // original providers (math's export and the host function).
    let mut via_pass = Linker::new(&engine);
    via_pass.define_instance_exports(&store, &pass).unwrap();
    let user = Component::new(&engine, &wat::parse_str(USER).unwrap()).unwrap();
    let user = via_pass.instantiate_async(&mut store, &user).await.unwrap();
    let run = user
        .get_typed_func::<(u32,), (u32,)>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, (4,)).unwrap(), (108,));
    assert_eq!(*store.data(), 1);
}

#[wasm_bindgen_test]
async fn unresolved_reexport_is_an_error() {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, 0u32);
    let linker = ping_linker(&engine);
    // The math interface isn't defined: even though `pass` never calls it,
    // its re-export can't be satisfied.
    let pass = Component::new(&engine, &wat::parse_str(PASS).unwrap()).unwrap();
    let err = linker
        .instantiate_async(&mut store, &pass)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&err, Error::UnresolvedImport { name } if name.contains("my:math/ops")),
        "{err}"
    );
}

/// Lifts the lowered host import `count` as its own export `count2`.
const LIFT_LOWERED: &str = r#"
(component
  (import "my:host/env@1.0.0" (instance $env
    (export "count" (func (param "s" string) (result u32)))))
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
  (core func $count (canon lower (func $env "count") (memory $mem) (realloc $realloc)))
  (func (export "count2") (param "s" string) (result u32)
    (canon lift (core func $count) (memory $mem) (realloc $realloc))))
"#;

#[wasm_bindgen_test]
async fn lowered_import_lifted_as_export() {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, 0u32);
    let mut linker = Linker::new(&engine);
    linker
        .instance("my:host/env@1.0.0")
        .unwrap()
        .func_wrap(
            "count",
            |mut cx: StoreContextMut<'_, u32>, (s,): (String,)| {
                *cx.data_mut() += 1;
                Ok((s.chars().count() as u32,))
            },
        )
        .unwrap();
    let c = Component::new(&engine, &wat::parse_str(LIFT_LOWERED).unwrap()).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    // host -> component's lift (its memory) -> its lowered import -> host.
    let count = inst
        .get_typed_func::<(&str,), (u32,)>(&mut store, "count2")
        .unwrap();
    assert_eq!(count.call(&mut store, ("héllo",)).unwrap(), (5,));
    let f = inst.get_func(&mut store, "count2").unwrap();
    let mut out = [Val::Bool(false)];
    f.call(&mut store, &[Val::String("abc".into())], &mut out)
        .unwrap();
    assert_eq!(out[0], Val::U32(3));
    assert_eq!(*store.data(), 2);
}

/// Exports `my:outer/api@1.0.0` holding instance `inner` holding `deep`
/// (another instance) and `f`.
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

const NESTED_USER: &str = r#"
(component
  (import "my:outer/api@1.0.0" (instance $api
    (export "inner" (instance
      (export "f" (func (result u32)))
      (export "deep" (instance (export "g" (func (result u32)))))))))
  (alias export $api "inner" (instance $inner))
  (alias export $inner "deep" (instance $deep))
  (core func $f (canon lower (func $inner "f")))
  (core func $g (canon lower (func $deep "g")))
  (core module $m
    (import "x" "f" (func $f (result i32)))
    (import "x" "g" (func $g (result i32)))
    (func (export "sum") (result i32) call $f call $g i32.add))
  (core instance $i (instantiate $m (with "x" (instance (export "f" (func $f)) (export "g" (func $g))))))
  (func (export "sum") (result u32) (canon lift (core func $i "sum"))))
"#;

#[wasm_bindgen_test]
async fn exports_nested_two_levels_deep() {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    let c = Component::new(&engine, &wat::parse_str(NESTED).unwrap()).unwrap();
    let names: Vec<String> = c.exports().into_iter().map(|(n, _)| n).collect();
    assert_eq!(
        names,
        [
            "my:outer/api@1.0.0#inner/f",
            "my:outer/api@1.0.0#inner/deep/g"
        ]
    );
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let g = inst
        .get_typed_func::<(), (u32,)>(&mut store, "my:outer/api@1.0.0#inner/deep/g")
        .unwrap();
    assert_eq!(g.call(&mut store, ()).unwrap(), (11,));

    // An importer of the nested interface links function by path.
    linker.define_instance_exports(&store, &inst).unwrap();
    let user = Component::new(&engine, &wat::parse_str(NESTED_USER).unwrap()).unwrap();
    let user = linker.instantiate_async(&mut store, &user).await.unwrap();
    let sum = user
        .get_typed_func::<(), (u32,)>(&mut store, "sum")
        .unwrap();
    assert_eq!(sum.call(&mut store, ()).unwrap(), (20,));
}
