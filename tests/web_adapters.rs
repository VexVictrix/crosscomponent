//! Phase 2: host → guest calls with strings, lists, options and results,
//! through generated multi-memory adapters.
#![cfg(target_arch = "wasm32")]

use crosscomponent::{Component, Config, Engine, Instance, Linker, Store};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

fn component_wat() -> String {
    format!(
        r#"
(component
  (core module $m {core})
  (core instance $i (instantiate $m))
  (alias core export $i "memory" (core memory $mem))
  (alias core export $i "realloc" (core func $realloc))
  (alias core export $i "reset" (core func $reset))

  (func (export "concat") (param "a" string) (param "b" string) (result string)
    (canon lift (core func $i "concat") (memory $mem) (realloc $realloc) (post-return $reset)))
  (func (export "list-sum") (param "xs" (list string)) (result u32)
    (canon lift (core func $i "list_sum") (memory $mem) (realloc $realloc)))
  (func (export "pick") (param "o" (option string)) (param "r" (result u64 (error string))) (result u32)
    (canon lift (core func $i "pick") (memory $mem) (realloc $realloc)))
  (func (export "make-list") (param "n" u32) (result (list string))
    (canon lift (core func $i "make_list") (memory $mem) (realloc $realloc) (post-return $reset)))
  (func (export "echo8") (param "s" string) (result string)
    (canon lift (core func $i "echo8") (memory $mem) (realloc $realloc) (post-return $reset)))
  (func (export "echo16") (param "s" string) (result string)
    (canon lift (core func $i "echo16") (memory $mem) (realloc $realloc) (post-return $reset)
      string-encoding=utf16))
  (func (export "add") (param "a" u32) (param "b" u32) (result u32)
    (canon lift (core func $i "add"))))
"#,
        core = module_body(include_str!("fixtures/adapt_callee.wat"))
    )
}

/// The fields of a `(module ...)` text, so it can be nested as a core module.
fn module_body(wat: &str) -> &str {
    let start = wat.find("(module").unwrap() + "(module".len();
    wat[start..].trim_end().strip_suffix(')').unwrap()
}

async fn setup() -> (Store<()>, Instance) {
    let engine = Engine::new(&Config::default()).unwrap();
    let component = Component::new(&engine, &wat::parse_str(component_wat()).unwrap()).unwrap();
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_async(&mut store, &component)
        .await
        .unwrap();
    (store, instance)
}

fn sum(s: &str) -> u32 {
    s.bytes().map(u32::from).sum()
}

#[wasm_bindgen_test]
async fn strings_in_and_out() {
    let (mut store, inst) = setup().await;
    let concat = inst
        .get_typed_func::<(&str, &str), (String,), _>(&mut store, "concat")
        .unwrap();
    let (s,) = concat.call(&mut store, ("cross", "component")).unwrap();
    assert_eq!(s, "crosscomponent");
    let (s,) = concat.call(&mut store, ("", "")).unwrap();
    assert_eq!(s, "");
    let (s,) = concat.call(&mut store, ("héllo ", "wörld 🌍")).unwrap();
    assert_eq!(s, "héllo wörld 🌍");
}

#[wasm_bindgen_test]
async fn list_of_strings_param() {
    let (mut store, inst) = setup().await;
    let f = inst
        .get_typed_func::<(Vec<String>,), (u32,), _>(&mut store, "list-sum")
        .unwrap();
    let words: Vec<String> = ["alpha", "", "gamma", "δ"].map(String::from).to_vec();
    let expected = words.iter().map(|w| sum(w)).sum();
    assert_eq!(f.call(&mut store, (words,)).unwrap(), (expected,));
}

#[wasm_bindgen_test]
async fn option_and_result_params() {
    let (mut store, inst) = setup().await;
    let f = inst
        .get_typed_func::<(Option<&str>, Result<u64, &str>), (u32,), _>(&mut store, "pick")
        .unwrap();
    assert_eq!(
        f.call(&mut store, (Some("hi"), Err("xyz"))).unwrap(),
        (sum("hi") + sum("xyz"),)
    );
    assert_eq!(f.call(&mut store, (None, Ok(0x1_0000_0007))).unwrap(), (7,));
}

#[wasm_bindgen_test]
async fn list_of_strings_result() {
    let (mut store, inst) = setup().await;
    let f = inst
        .get_typed_func::<(u32,), (Vec<String>,), _>(&mut store, "make-list")
        .unwrap();
    let (v,) = f.call(&mut store, (4,)).unwrap();
    assert_eq!(v, vec!["a", "bb", "ccc", "dddd"]);
    let (v,) = f.call(&mut store, (0,)).unwrap();
    assert!(v.is_empty());
}

#[wasm_bindgen_test]
async fn type_mismatch_is_an_error() {
    let (mut store, inst) = setup().await;
    assert!(
        inst.get_typed_func::<(String,), (String,), _>(&mut store, "concat")
            .is_err()
    );
    assert!(
        inst.get_direct_func::<(u32,), (u32,), _>(&mut store, "make-list")
            .is_err()
    );
}

#[wasm_bindgen_test]
async fn bench_strings() {
    let (mut store, inst) = setup().await;
    // Inputs must outlive the TypedFunc, since P = (&str, &str) borrows them.
    let cases: Vec<(String, u32)> = [(8usize, 500_000u32), (1024, 200_000), (64 * 1024, 5_000)]
        .into_iter()
        .map(|(len, iters)| ("x".repeat(len), iters))
        .collect();
    let concat = inst
        .get_typed_func::<(&str, &str), (String,), _>(&mut store, "concat")
        .unwrap();
    let perf = web_sys::window().unwrap().performance().unwrap();
    for (a, iters) in &cases {
        let (len, iters) = (a.len(), *iters);
        let t0 = perf.now();
        for _ in 0..iters {
            let (s,) = concat.call(&mut store, (a.as_str(), "!")).unwrap();
            debug_assert_eq!(s.len(), len + 1);
        }
        let ms = perf.now() - t0;
        console_log!(
            "concat({len:>6} B, 1 B) -> string: {:>9.1} ns/call ({:.2} GB/s moved, in+out)",
            ms * 1e6 / iters as f64,
            (2.0 * len as f64 * iters as f64) / (ms / 1e3) / 1e9
        );
    }
}

#[wasm_bindgen_test]
async fn utf16_guest_from_utf8_host() {
    let (mut store, inst) = setup().await;
    let echo = inst
        .get_typed_func::<(&str,), (String,), _>(&mut store, "echo16")
        .unwrap();
    for s in [
        "",
        "a",
        "héllo",
        "wörld 🌍",
        "日本語",
        "\u{7FF}\u{800}\u{FFFF}\u{10000}\u{10FFFF}",
    ] {
        assert_eq!(echo.call(&mut store, (s,)).unwrap().0, s);
    }
}

#[wasm_bindgen_test]
async fn bench_utf8_vs_utf16_echo() {
    let (mut store, inst) = setup().await;
    let inputs: Vec<String> = [16usize, 1024, 64 * 1024]
        .map(|n| "aé🌍".repeat(n / 7 + 1))
        .to_vec();
    let e8 = inst
        .get_typed_func::<(&str,), (String,), _>(&mut store, "echo8")
        .unwrap();
    let e16 = inst
        .get_typed_func::<(&str,), (String,), _>(&mut store, "echo16")
        .unwrap();
    let perf = web_sys::window().unwrap().performance().unwrap();
    for s in &inputs {
        let iters = (2_000_000 / s.len()).clamp(200, 200_000) as u32;
        let mut ns = [0.0f64; 2];
        for (k, f) in [&e8, &e16].into_iter().enumerate() {
            let t0 = perf.now();
            for _ in 0..iters {
                let (r,) = f.call(&mut store, (s.as_str(),)).unwrap();
                debug_assert_eq!(r.len(), s.len());
            }
            ns[k] = (perf.now() - t0) * 1e6 / iters as f64;
        }
        let [a, b] = ns;
        console_log!(
            "echo {:>6} B: utf8 guest {a:>9.1} ns | utf16 guest (transcoded both ways) {b:>9.1} ns",
            s.len()
        );
    }
}
