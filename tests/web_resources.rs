//! Phase 4: resources. A provider component defines `counter` (with a
//! destructor). A consumer imports it, creates one, borrows it twice and
//! drops it. The host can also hold one (`ResourceAny`), lend it, and drop it.
#![cfg(target_arch = "wasm32")]

use crosscomponent::{
    BorrowAny, Component, Config, Engine, Instance, Linker, ResourceAny, Store, StoreContextMut,
};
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
        .get_typed_func::<(u32,), (u32,)>(&mut store, "run")
        .unwrap();
    let drops = provider
        .get_typed_func::<(), (u32,)>(&mut store, "drops")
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
        .get_typed_func::<(u32,), (ResourceAny,)>(&mut store, "keep")
        .unwrap();
    let get = provider
        .get_typed_func::<(BorrowAny,), (u32,)>(&mut store, "get")
        .unwrap();
    let drops = provider
        .get_typed_func::<(), (u32,)>(&mut store, "drops")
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
        .get_typed_func::<(u32,), (u32,)>(&mut store, "run")
        .unwrap();
    let keep = consumer
        .get_typed_func::<(u32,), (ResourceAny,)>(&mut store, "keep")
        .unwrap();
    let get = provider
        .get_typed_func::<(BorrowAny,), (u32,)>(&mut store, "get")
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

// ---- host-defined resources ----

use crosscomponent::{Borrow, Resource};

/// Host state: a table of open "files" (name, size); reps index into it.
#[derive(Default)]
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

#[wasm_bindgen_test]
async fn guest_uses_host_defined_resource() {
    let engine = Engine::new(&Config::default()).unwrap();
    let mut store = Store::new(&engine, Files::default());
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
                // Ownership came back to the host: free it ourselves.
                let f = cx.data_mut();
                let (name, _) = f.open[file.rep() as usize].take().unwrap();
                f.log.push(format!("close {name}#{}", file.rep()));
                Ok(())
            },
        )
        .unwrap();

    let c = Component::new(&engine, &wat::parse_str(FILE_USER).unwrap()).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst
        .get_typed_func::<(&str,), (u32,)>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, ("notes",)).unwrap(), (100,));
    assert_eq!(store.data().log, ["close notes#0", "dtor notes#1"]);
    assert!(store.data().open.iter().all(Option::is_none));
}
