//! Phase 0 spike (docs/DESIGN.md §12): prove the no-JS call path in a real
//! browser.
//!
//! - host → guest: a generated adapter is inserted into the host's own
//!   function table and called as a Rust `extern "C" fn` (`call_indirect`).
//! - host memory → guest memory: the adapter copies the string with
//!   multi-memory `memory.copy`, using the host's memory as memory 0.
//! - guest → host: the guest's import is the funcref of a Rust `extern "C" fn`
//!   read back out of the host table.
//!
//! Run: `cargo test --target wasm32-unknown-unknown --test web_spike`
//! (needs wasm-bindgen-test-runner, plus chromedriver or geckodriver).
#![cfg(target_arch = "wasm32")]

use std::sync::atomic::{AtomicI32, Ordering};

use crosscomponent::web::compile::fact::adapter::{self, string_param_adapter};
use crosscomponent::web::runtime::table::{HostTable, host_memory};
use js_sys::{Function, Object, Reflect, Uint8Array, WebAssembly};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

static OBSERVED: AtomicI32 = AtomicI32::new(-1);

/// Host function the guest calls directly (guest → host, no JS).
extern "C" fn observe(len: i32) {
    OBSERVED.store(len, Ordering::Relaxed);
}

type AdapterFn = extern "C" fn(i32, i32) -> i32;

fn obj(pairs: &[(&str, &JsValue)]) -> Object {
    let o = Object::new();
    for (k, v) in pairs {
        Reflect::set(&o, &JsValue::from_str(k), v).unwrap();
    }
    o
}

fn get(o: &JsValue, k: &str) -> JsValue {
    Reflect::get(o, &JsValue::from_str(k)).unwrap()
}

async fn instantiate(bytes: &[u8], imports: &Object) -> Object {
    let buf = Uint8Array::from(bytes);
    let module: WebAssembly::Module =
        wasm_bindgen_futures::JsFuture::from(WebAssembly::compile(&buf))
            .await
            .unwrap()
            .unchecked_into();
    let inst: WebAssembly::Instance =
        wasm_bindgen_futures::JsFuture::from(WebAssembly::instantiate_module(&module, imports))
            .await
            .unwrap()
            .unchecked_into();
    inst.exports()
}

struct Linked {
    adapter_js: Function,
    call: AdapterFn,
}

async fn link(table: &mut HostTable, export: &str) -> Linked {
    // guest → host: hand the guest our own function's funcref.
    let observe_ref = table.funcref_of(observe as *const () as usize).unwrap();
    let callee_wasm = wat::parse_str(include_str!("fixtures/sum_bytes.wat")).unwrap();
    let callee = instantiate(
        &callee_wasm,
        &obj(&[("host", &obj(&[("observe", &observe_ref)]).into())]),
    )
    .await;

    // Adapter between host memory and callee memory.
    let caller_ns = obj(&[(adapter::MEMORY, &host_memory().into())]);
    let callee_ns = obj(&[
        (adapter::MEMORY, &get(&callee, "memory")),
        (adapter::REALLOC, &get(&callee, "realloc")),
        (adapter::FUNC, &get(&callee, export)),
    ]);
    let exports = instantiate(
        &string_param_adapter(),
        &obj(&[
            (adapter::CALLER, &caller_ns.into()),
            (adapter::CALLEE, &callee_ns.into()),
        ]),
    )
    .await;
    let adapter_js: Function = get(&exports, adapter::EXPORT).unchecked_into();

    // host → guest: put the adapter in our table and call it as a fn pointer.
    let idx = table.insert(&adapter_js).unwrap();
    // SAFETY: on wasm32 a fn pointer is a table index, and the adapter's core
    // type is exactly (i32, i32) -> i32.
    let call: AdapterFn = unsafe { std::mem::transmute::<usize, AdapterFn>(idx as usize) };
    Linked { adapter_js, call }
}

fn expected_sum(s: &[u8]) -> i32 {
    s.iter().map(|&b| b as i32).sum()
}

#[wasm_bindgen_test]
async fn host_guest_roundtrip_without_js() {
    let mut table = HostTable::new();
    let linked = link(&mut table, "sum_bytes").await;

    let s = "hello, component";
    OBSERVED.store(-1, Ordering::Relaxed);
    let sum = (linked.call)(s.as_ptr() as i32, s.len() as i32);

    assert_eq!(sum, expected_sum(s.as_bytes()));
    assert_eq!(
        OBSERVED.load(Ordering::Relaxed),
        s.len() as i32,
        "guest → host call"
    );
}

fn now() -> f64 {
    web_sys::window().unwrap().performance().unwrap().now()
}

#[wasm_bindgen_test]
async fn bench_call_path() {
    let mut table = HostTable::new();
    for export in ["copy_only", "sum_bytes"] {
        let linked = link(&mut table, export).await;
        console_log!("-- callee: {export}");
        for &(size, iters) in &[(16usize, 1_000_000u32), (1024, 200_000), (1 << 20, 500)] {
            let data = vec![1u8; size];
            let (ptr, len) = (data.as_ptr() as i32, data.len() as i32);

            // Direct: call_indirect through the host table.
            let t0 = now();
            let mut acc = 0i64;
            for _ in 0..iters {
                acc += (linked.call)(ptr, len) as i64;
            }
            let direct = now() - t0;
            assert_eq!(acc, iters as i64 * size as i64);

            // Baseline: same adapter, but invoked through JS `Function.call`.
            let (jp, jl) = (JsValue::from(ptr), JsValue::from(len));
            let t0 = now();
            for _ in 0..iters {
                linked.adapter_js.call2(&JsValue::NULL, &jp, &jl).unwrap();
            }
            let via_js = now() - t0;

            let ns = |ms: f64| ms * 1e6 / iters as f64;
            let gbps = |ms: f64| (size as f64 * iters as f64) / (ms / 1e3) / 1e9;
            console_log!(
                "size {size:>8} B: table call {:>9.1} ns/call ({:>6.2} GB/s) | via JS {:>9.1} ns/call",
                ns(direct),
                gbps(direct),
                ns(via_js),
            );
        }
    }
}
