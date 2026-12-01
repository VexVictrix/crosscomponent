//! WASI p2: run a real `wasm32-wasip2` Rust std program (tests/guests/hello)
//! against the browser WASI host, with output captured.
#![cfg(target_arch = "wasm32")]

use crosscomponent::web::wasi::{self, WasiCtx};
use crosscomponent::{Component, Config, Engine, Linker, Store};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

const HELLO: &[u8] = include_bytes!("fixtures/hello_wasip2.wasm");

fn run_export(c: &Component) -> String {
    let e = c
        .plan()
        .exports
        .iter()
        .find(|e| {
            e.name == "run"
                && e.interface
                    .as_deref()
                    .is_some_and(|i| i.starts_with("wasi:cli/run@"))
        })
        .expect("wasi:cli/run export");
    format!("{}#run", e.interface.as_deref().unwrap())
}

#[wasm_bindgen_test]
async fn rust_std_hello_world_runs() {
    let engine = Engine::new(&Config::default()).unwrap();
    let component = Component::new(&engine, HELLO).unwrap();
    let mut store = Store::new(&engine, WasiCtx::capturing());
    store.data_mut().args = vec!["hello".into(), "--flag".into()];
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();

    let instance = linker
        .instantiate_async(&mut store, &component)
        .await
        .unwrap();
    let run = instance
        .get_typed_func::<(), (Result<(), ()>,)>(&mut store, &run_export(&component))
        .unwrap();
    let (status,) = run.call(&mut store, ()).unwrap();
    assert_eq!(status, Ok(()));

    let out = store.data().captured();
    console_log!("captured guest output:\n{out}");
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

#[wasm_bindgen_test]
async fn without_wasi_imports_are_unresolved() {
    let engine = Engine::new(&Config::default()).unwrap();
    let component = Component::new(&engine, HELLO).unwrap();
    let mut store = Store::new(&engine, WasiCtx::new());
    let linker = Linker::new(&engine);
    let err = linker
        .instantiate_async(&mut store, &component)
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("wasi:"), "{err}");
}

#[wasm_bindgen_test]
async fn bench_instantiate_and_run() {
    let engine = Engine::new(&Config::default()).unwrap();
    let component = Component::new(&engine, HELLO).unwrap();
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    let perf = web_sys::window().unwrap().performance().unwrap();
    let name = run_export(&component);

    // Each run creates fresh guest memories; keep the count modest so the
    // engine's memory-reservation limit isn't hit before GC runs.
    let n = 20;
    let t0 = perf.now();
    for _ in 0..n {
        let mut store = Store::new(&engine, WasiCtx::capturing());
        let inst = linker
            .instantiate_async(&mut store, &component)
            .await
            .unwrap();
        let run = inst
            .get_typed_func::<(), (Result<(), ()>,)>(&mut store, &name)
            .unwrap();
        run.call(&mut store, ()).unwrap().0.unwrap();
    }
    console_log!(
        "wasip2 hello: instantiate + link 20 WASI imports + run: {:.2} ms (warm caches)",
        (perf.now() - t0) / n as f64
    );
}

#[wasm_bindgen_test]
fn decompose_in_browser_timing() {
    let engine = Engine::new(&Config::default()).unwrap();
    let perf = web_sys::window().unwrap().performance().unwrap();
    let t0 = perf.now();
    let component = Component::new(&engine, HELLO).unwrap();
    let t1 = perf.now();
    assert!(!component.plan().lowered_imports.is_empty());
    console_log!("hello_wasip2: decompose {:.2} ms", t1 - t0);
}

// ---- stdin and wasi:http ----

/// Run `guest` with `args`; returns the run result and captured output.
#[cfg(feature = "wasi-http")]
async fn run_fetcher(args: &[&str]) -> (Result<(), crosscomponent::Error>, String) {
    const FETCHER: &[u8] = include_bytes!("fixtures/fetcher_wasip2.wasm");
    let engine = Engine::new(&Config::default()).unwrap();
    let c = Component::new(&engine, FETCHER).unwrap();
    let mut store = Store::new(&engine, WasiCtx::capturing());
    store.data_mut().args = std::iter::once("fetcher")
        .chain(args.iter().copied())
        .map(String::from)
        .collect();
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    crosscomponent::wasi::http::add_to_linker(&mut linker).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run = inst
        .get_typed_func::<(), (Result<(), ()>,)>(&mut store, &run_export(&c))
        .unwrap();
    let r = run.call_async(&mut store, ()).await.map(|_| ());
    let out = store.data().captured();
    console_log!("fetcher {args:?}:\n{out}");
    (r, out)
}

/// The test runner's own origin, e.g. `http://127.0.0.1:8000`.
#[cfg(feature = "wasi-http")]
fn origin() -> String {
    let loc = js_sys::Reflect::get(&js_sys::global(), &"location".into()).unwrap();
    js_sys::Reflect::get(&loc, &"origin".into())
        .unwrap()
        .as_string()
        .unwrap()
}

#[cfg(feature = "wasi-http")]
#[wasm_bindgen_test]
async fn http_get_streams_the_response() {
    let (r, out) = run_fetcher(&["get", &format!("{}/", origin())]).await;
    r.unwrap();
    assert!(out.contains("status=200"), "{out}");
    assert!(out.contains("content-type=text/html"), "{out}");
    let len: usize = out
        .lines()
        .find_map(|l| l.strip_prefix("body-len="))
        .unwrap()
        .parse()
        .unwrap();
    assert!(len > 0, "{out}");
}

#[cfg(feature = "wasi-http")]
#[wasm_bindgen_test]
async fn http_post_sends_once_the_body_is_finished() {
    // The runner doesn't accept POSTs, but any status proves the request
    // (with its body written after `handle`) went out.
    let (r, out) = run_fetcher(&["post", &format!("{}/nowhere", origin()), "payload"]).await;
    r.unwrap();
    assert!(out.contains("status="), "{out}");
}

#[cfg(feature = "wasi-http")]
#[wasm_bindgen_test]
async fn http_network_errors_become_error_codes() {
    // Port 1 is on the browsers' blocked-port list: fetch fails at once.
    let (r, out) = run_fetcher(&["get", "http://127.0.0.1:1/"]).await;
    assert!(matches!(r, Err(crosscomponent::Error::Exit(2))), "{r:?}");
    assert!(out.contains("error=ErrorCode::HttpRequestDenied"), "{out}");
}
