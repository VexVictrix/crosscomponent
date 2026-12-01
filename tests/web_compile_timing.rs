//! Where load time goes, per component: decomposing, compiling the core
//! modules (cold, then again), the first instantiation (adapter generation
//! and compiles), the first run, and warm instantiate + run.
//!
//! Measures whether a compiled-code cache would save CPU time. Everything is
//! in one test so the order is fixed: the browser keeps compiled modules for
//! identical bytes in memory, so only the first compile of each fixture is
//! truly cold.
#![cfg(target_arch = "wasm32")]

use crosscomponent::web::wasi::{self, WasiCtx};
use crosscomponent::{Component, Config, Engine, Linker, Store};
use js_sys::{Uint8Array, WebAssembly};
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

const FIXTURES: &[(&str, &[u8])] = &[
    ("hello", include_bytes!("fixtures/hello_wasip2.wasm")),
    ("big", include_bytes!("fixtures/big_wasip2.wasm")),
];

fn now() -> f64 {
    web_sys::window().unwrap().performance().unwrap().now()
}

fn run_export(c: &Component) -> Option<String> {
    c.plan()
        .exports
        .iter()
        .find(|e| {
            e.name == "run"
                && e.interface
                    .as_deref()
                    .is_some_and(|i| i.starts_with("wasi:cli/run@"))
        })
        .map(|e| format!("{}#run", e.interface.as_deref().unwrap()))
}

async fn compile_all(c: &Component) -> f64 {
    let t0 = now();
    for m in &c.plan().modules {
        JsFuture::from(WebAssembly::compile(&Uint8Array::from(m.wasm.as_slice())))
            .await
            .unwrap();
    }
    now() - t0
}

/// Instantiate (and, for commands, run) once. Returns (instantiate, run) ms.
async fn instantiate_and_run(engine: &Engine, component: &Component) -> (f64, f64) {
    let mut store = Store::new(engine, WasiCtx::capturing());
    let mut linker = Linker::new(engine);
    wasi::add_to_linker(&mut linker).unwrap();
    linker.allow_wasi_stubs();
    let t0 = now();
    let inst = linker
        .instantiate_async(&mut store, component)
        .await
        .unwrap_or_else(|e| panic!("instantiate: {e}"));
    let t1 = now();
    let Some(name) = run_export(component) else {
        return (t1 - t0, 0.0);
    };
    let run = inst
        .get_typed_func::<(), (Result<(), ()>,), _>(&mut store, &name)
        .unwrap();
    run.call_async(&mut store, ()).await.unwrap().0.unwrap();
    (t1 - t0, now() - t1)
}

#[wasm_bindgen_test]
async fn where_load_time_goes() {
    let mut report = String::from(
        "component      size | decompose | compile cold | compile again | \
         1st instantiate | 1st run | warm inst | warm run   (ms)\n",
    );
    for (name, bytes) in FIXTURES {
        let engine = Engine::new(&Config::default()).unwrap();
        let t0 = now();
        let component = Component::new(&engine, bytes).unwrap();
        let decompose = now() - t0;
        let code: usize = component.plan().modules.iter().map(|m| m.wasm.len()).sum();

        let cold = compile_all(&component).await;
        let again = compile_all(&component).await;

        // A fresh engine and component, so nothing is cached in our code:
        // adapters are generated and compiled, core modules compiled again.
        let engine = Engine::new(&Config::default()).unwrap();
        let component = Component::new(&engine, bytes).unwrap();
        let (inst1, run1) = instantiate_and_run(&engine, &component).await;

        let n = 5;
        let (mut inst_w, mut run_w) = (0.0, 0.0);
        for _ in 0..n {
            let (i, r) = instantiate_and_run(&engine, &component).await;
            inst_w += i;
            run_w += r;
        }
        report += &format!(
            "{name:<8} {:>7} KB | {decompose:>9.2} | {cold:>12.2} | {again:>13.2} | \
             {inst1:>15.2} | {run1:>7.2} | {:>9.2} | {:>8.2}   ({} core modules, {} KB code)\n",
            bytes.len() / 1024,
            inst_w / n as f64,
            run_w / n as f64,
            component.plan().modules.len(),
            code / 1024,
        );
    }
    console_log!("{report}");
}
