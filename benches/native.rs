//! Native backend benchmarks (criterion). They mirror the browser `bench_*`
//! tests in `tests/web_*.rs` (same components), so the two backends can be
//! compared, and run raw `wasmtime::component` alongside the wrapper to show
//! what the wrapper costs.
//!
//!     cargo bench --bench native
//!     cargo bench --bench native -- concat     # only matching benchmarks

use std::hint::black_box;
use std::time::{Duration, Instant};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use crosscomponent::__private::wasmtime;
use crosscomponent::wasi::{self, WasiCtx};
use crosscomponent::{Component, Config, Engine, Instance, Linker, Store, StoreContextMut, Val};

/// The browser adapter tests' component (`tests/web_adapters.rs`).
fn adapter_wat() -> String {
    let core = include_str!("../tests/fixtures/adapt_callee.wat");
    let start = core.find("(module").unwrap() + "(module".len();
    let body = core[start..].trim_end().strip_suffix(')').unwrap();
    format!(
        r#"
(component
  (core module $m {body})
  (core instance $i (instantiate $m))
  (alias core export $i "memory" (core memory $mem))
  (alias core export $i "realloc" (core func $realloc))
  (alias core export $i "reset" (core func $reset))
  (func (export "concat") (param "a" string) (param "b" string) (result string)
    (canon lift (core func $i "concat") (memory $mem) (realloc $realloc) (post-return $reset)))
  (func (export "echo8") (param "s" string) (result string)
    (canon lift (core func $i "echo8") (memory $mem) (realloc $realloc) (post-return $reset)))
  (func (export "echo16") (param "s" string) (result string)
    (canon lift (core func $i "echo16") (memory $mem) (realloc $realloc) (post-return $reset)
      string-encoding=utf16))
  (func (export "add") (param "a" u32) (param "b" u32) (result u32)
    (canon lift (core func $i "add"))))
"#
    )
}

const HELLO: &[u8] = include_bytes!("../tests/fixtures/hello_wasip2.wasm");

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn engine() -> Engine {
    Engine::new(&Config::default()).unwrap()
}

fn adapter_instance(rt: &tokio::runtime::Runtime) -> (Store<()>, Instance) {
    let engine = engine();
    let c = Component::new(&engine, &wat::parse_str(adapter_wat()).unwrap()).unwrap();
    let mut store = Store::new(&engine, ());
    let inst = rt
        .block_on(Linker::new(&engine).instantiate_async(&mut store, &c))
        .unwrap();
    (store, inst)
}

/// Raw wasmtime on the same component, without the wrapper.
fn raw_adapter_instance() -> (wasmtime::Store<()>, wasmtime::component::Instance) {
    let engine = wasmtime::Engine::default();
    let bytes = wat::parse_str(adapter_wat()).unwrap();
    let c = wasmtime::component::Component::new(&engine, &bytes).unwrap();
    let mut store = wasmtime::Store::new(&engine, ());
    let inst = wasmtime::component::Linker::new(&engine)
        .instantiate(&mut store, &c)
        .unwrap();
    (store, inst)
}

fn scalar(c: &mut Criterion) {
    let rt = rt();
    let (mut store, inst) = adapter_instance(&rt);
    let typed = inst
        .get_typed_func::<(u32, u32), (u32,)>(&mut store, "add")
        .unwrap();
    let dynamic = inst.get_func(&mut store, "add").unwrap();
    let (mut raw_store, raw) = raw_adapter_instance();
    let raw_add = raw
        .get_typed_func::<(u32, u32), (u32,)>(&mut raw_store, "add")
        .unwrap();

    let mut g = c.benchmark_group("scalar add(u32, u32)");
    g.bench_function("raw wasmtime", |b| {
        b.iter(|| raw_add.call(&mut raw_store, black_box((1, 2))).unwrap())
    });
    g.bench_function("typed call", |b| {
        b.iter(|| typed.call(&mut store, black_box((1, 2))).unwrap())
    });
    g.bench_function("typed call_async", |b| {
        b.iter_custom(|n| {
            rt.block_on(async {
                let t = Instant::now();
                for _ in 0..n {
                    typed.call_async(&mut store, black_box((1, 2))).await.unwrap();
                }
                t.elapsed()
            })
        })
    });
    g.bench_function("dynamic Val call", |b| {
        let mut out = [Val::U32(0)];
        b.iter(|| {
            dynamic
                .call(&mut store, black_box(&[Val::U32(1), Val::U32(2)]), &mut out)
                .unwrap()
        })
    });
    g.finish();
}

fn strings(c: &mut Criterion) {
    let rt = rt();
    let (mut store, inst) = adapter_instance(&rt);
    let concat = inst
        .get_typed_func::<(&str, &str), (String,)>(&mut store, "concat")
        .unwrap();
    let (mut raw_store, raw) = raw_adapter_instance();
    let raw_concat = raw
        .get_typed_func::<(&str, &str), (String,)>(&mut raw_store, "concat")
        .unwrap();

    let mut g = c.benchmark_group("concat(a, \"!\")");
    for len in [8usize, 1024, 64 * 1024] {
        let a = "x".repeat(len);
        g.throughput(Throughput::Bytes(2 * len as u64));
        g.bench_with_input(BenchmarkId::new("raw wasmtime", len), &a, |b, a| {
            b.iter(|| raw_concat.call(&mut raw_store, (a.as_str(), "!")).unwrap())
        });
        g.bench_with_input(BenchmarkId::new("typed call", len), &a, |b, a| {
            b.iter(|| concat.call(&mut store, (a.as_str(), "!")).unwrap())
        });
    }
    g.finish();

    let e8 = inst
        .get_typed_func::<(&str,), (String,)>(&mut store, "echo8")
        .unwrap();
    let e16 = inst
        .get_typed_func::<(&str,), (String,)>(&mut store, "echo16")
        .unwrap();
    let mut g = c.benchmark_group("echo (UTF-8 vs UTF-16 guest)");
    for len in [16usize, 1024, 64 * 1024] {
        let s = "aé🌍".repeat(len / 7 + 1);
        g.throughput(Throughput::Bytes(s.len() as u64));
        g.bench_with_input(BenchmarkId::new("utf8", s.len()), &s, |b, s| {
            b.iter(|| e8.call(&mut store, (s.as_str(),)).unwrap())
        });
        g.bench_with_input(BenchmarkId::new("utf16", s.len()), &s, |b, s| {
            b.iter(|| e16.call(&mut store, (s.as_str(),)).unwrap())
        });
    }
    g.finish();
}

/// `user.run(x) = math.double(x) + host.ping()`: once composed by wac
/// (wasmtime fuses the guest → guest call), once linked at runtime through
/// `define_instance_exports` (forwarded by an async host function).
fn guest_to_guest(c: &mut Criterion) {
    let rt = rt();
    let engine = engine();
    let ping = |linker: &mut Linker<()>| {
        linker
            .root()
            .func_wrap("ping", |_: StoreContextMut<'_, ()>, (): ()| Ok((1u32,)))
            .unwrap();
    };

    // wac-composed.
    let plugged =
        Component::new(&engine, include_bytes!("../tests/fixtures/wac/plugged.wasm")).unwrap();
    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    ping(&mut linker);
    let inst = rt.block_on(linker.instantiate_async(&mut store, &plugged)).unwrap();
    let run_fused = inst.get_typed_func::<(u32,), (u32,)>(&mut store, "run").unwrap();

    // Linked at runtime.
    let math = Component::new(&engine, &wat::parse_file("tests/wac/math.wat").unwrap()).unwrap();
    let user = Component::new(&engine, &wat::parse_file("tests/wac/user.wat").unwrap()).unwrap();
    let mut store2 = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    ping(&mut linker);
    let m = rt.block_on(linker.instantiate_async(&mut store2, &math)).unwrap();
    linker.define_instance_exports(&store2, &m).unwrap();
    let u = rt.block_on(linker.instantiate_async(&mut store2, &user)).unwrap();
    let run_linked = u.get_typed_func::<(u32,), (u32,)>(&mut store2, "run").unwrap();

    let mut g = c.benchmark_group("guest -> guest + host ping");
    g.bench_function("wac-composed (call)", |b| {
        b.iter(|| run_fused.call(&mut store, black_box((5,))).unwrap())
    });
    g.bench_function("wac-composed (call_async)", |b| {
        b.iter_custom(|n| {
            rt.block_on(async {
                let t = Instant::now();
                for _ in 0..n {
                    run_fused.call_async(&mut store, black_box((5,))).await.unwrap();
                }
                t.elapsed()
            })
        })
    });
    g.bench_function("runtime-linked (call_async)", |b| {
        b.iter_custom(|n| {
            rt.block_on(async {
                let t = Instant::now();
                for _ in 0..n {
                    run_linked.call_async(&mut store2, black_box((5,))).await.unwrap();
                }
                t.elapsed()
            })
        })
    });
    g.finish();
}

fn load(c: &mut Criterion) {
    let rt = rt();
    let engine = engine();
    let mut g = c.benchmark_group("load hello_wasip2 (103 KB)");
    g.sample_size(10);
    g.bench_function("Component::new (Cranelift compile)", |b| {
        b.iter(|| Component::new(&engine, HELLO).unwrap())
    });
    let component = Component::new(&engine, HELLO).unwrap();
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    let run_name = component
        .exports()
        .into_iter()
        .map(|(n, _)| n)
        .find(|n| n.starts_with("wasi:cli/run@") && n.ends_with("#run"))
        .unwrap();
    g.sample_size(50);
    g.bench_function("instantiate + run (WASI, captured output)", |b| {
        b.iter_custom(|n| {
            rt.block_on(async {
                let mut total = Duration::ZERO;
                for _ in 0..n {
                    let mut store = Store::new(&engine, WasiCtx::capturing());
                    let t = Instant::now();
                    let inst = linker.instantiate_async(&mut store, &component).await.unwrap();
                    let run = inst
                        .get_typed_func::<(), (Result<(), ()>,)>(&mut store, &run_name)
                        .unwrap();
                    run.call_async(&mut store, ()).await.unwrap().0.unwrap();
                    total += t.elapsed();
                }
                total
            })
        })
    });
    g.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2));
    targets = scalar, strings, guest_to_guest, load
}
criterion_main!(benches);
