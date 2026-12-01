//! Phase 6: `bindgen!` against a real wit-bindgen guest (tests/guests/greeter).
#![cfg(target_arch = "wasm32")]

use crosscomponent::web::wasi::{self, WasiCtx, WasiView};
use crosscomponent::{Component, Config, Engine, Linker, Store};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

crosscomponent::bindgen!({ path: "tests/wit/greeter.wit", world: "greeter" });

use my_greeter_types::{Mood, Perms, Person, Shape};

struct State {
    wasi: WasiCtx,
    log: Vec<String>,
}

impl WasiView for State {
    fn wasi(&mut self) -> &mut WasiCtx {
        &mut self.wasi
    }
}

impl my_greeter_host::Host for State {
    fn log(&mut self, msg: String) {
        self.log.push(msg);
    }

    fn lookup(&mut self, name: String) -> Result<Person, String> {
        match name.as_str() {
            "ada" => Ok(Person {
                name,
                age: 36,
                tags: vec!["math".into()],
            }),
            _ => Err(format!("no such person: {name}")),
        }
    }

    fn allowed(&mut self, name: String) -> Perms {
        match name.as_str() {
            "root" => Perms::all(),
            _ => Perms::READ,
        }
    }
}

async fn setup() -> (Store<State>, Greeter) {
    let engine = Engine::new(&Config::default()).unwrap();
    let component =
        Component::new(&engine, include_bytes!("fixtures/greeter_wasip2.wasm")).unwrap();
    let mut store = Store::new(
        &engine,
        State {
            wasi: WasiCtx::capturing(),
            log: vec![],
        },
    );
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    Greeter::add_to_linker(&mut linker).unwrap();
    let instance = linker
        .instantiate_async(&mut store, &component)
        .await
        .unwrap();
    let greeter = Greeter::new(&mut store, &instance).unwrap();
    (store, greeter)
}

fn person(name: &str, age: u32) -> Person {
    Person {
        name: name.into(),
        age,
        tags: vec!["a".into(), "bé".into()],
    }
}

#[wasm_bindgen_test]
async fn records_strings_and_host_calls() {
    let (mut store, g) = setup().await;
    let s = g.api.call_greet(&mut store, person("Grace", 85)).unwrap();
    assert_eq!(s, "Hello, Grace (85) [a, bé]");
    assert_eq!(store.data().log, ["greeting Grace"]);
}

#[wasm_bindgen_test]
async fn enums_and_variants() {
    let (mut store, g) = setup().await;
    assert_eq!(g.api.call_classify(&mut store, 7).unwrap(), Mood::Happy);
    assert_eq!(g.api.call_classify(&mut store, 40).unwrap(), Mood::Meh);
    assert_eq!(g.api.call_classify(&mut store, 90).unwrap(), Mood::Sad);
    assert_eq!(
        g.api
            .call_area(&mut store, Shape::Rect((3.0, 4.0)))
            .unwrap(),
        12.0
    );
    assert_eq!(g.api.call_area(&mut store, Shape::Dot).unwrap(), 0.0);
    let c = g.api.call_area(&mut store, Shape::Circle(1.0)).unwrap();
    assert!((c - std::f64::consts::PI).abs() < 1e-12);
}

#[wasm_bindgen_test]
async fn lists_options_and_results() {
    let (mut store, g) = setup().await;
    let people = vec![person("a", 30), person("b", 70), person("c", 50)];
    assert_eq!(
        g.api.call_oldest(&mut store, people).unwrap(),
        Some(person("b", 70))
    );
    assert_eq!(g.api.call_oldest(&mut store, vec![]).unwrap(), None);

    // guest → host result<person, string> → back to the host
    let found = g.api.call_find(&mut store, "ada".into()).unwrap();
    assert_eq!(
        found,
        Ok(Person {
            name: "ada".into(),
            age: 36,
            tags: vec!["math".into(), "found".into()]
        })
    );
    let missing = g
        .api
        .call_find_async(&mut store, "bob".into())
        .await
        .unwrap();
    assert_eq!(missing, Err("no such person: bob".into()));
}

#[wasm_bindgen_test]
async fn bench_bindgen_call() {
    let (mut store, g) = setup().await;
    let perf = web_sys::window().unwrap().performance().unwrap();
    let n = 50_000;
    let t0 = perf.now();
    for i in 0..n {
        g.api.call_classify(&mut store, i % 100).unwrap();
    }
    let classify = (perf.now() - t0) * 1e6 / n as f64;
    let n = 20_000;
    let t0 = perf.now();
    for _ in 0..n {
        g.api.call_greet(&mut store, person("Grace", 85)).unwrap();
    }
    let greet = (perf.now() - t0) * 1e6 / n as f64;
    console_log!(
        "bindgen: classify(u32) -> enum {classify:.1} ns | greet(record) -> string, with host log call {greet:.1} ns"
    );
}

#[wasm_bindgen_test]
async fn flags_both_ways() {
    let (mut store, g) = setup().await;
    let p = g
        .api
        .call_grant(&mut store, "ada".into(), Perms::WRITE)
        .unwrap();
    assert_eq!(p, Perms::READ | Perms::WRITE);
    let p = g
        .api
        .call_grant(&mut store, "root".into(), Perms::empty())
        .unwrap();
    assert_eq!(p, Perms::READ | Perms::WRITE, "{p:?}");
    assert_eq!(format!("{p:?}"), "Perms(READ | WRITE)");
}
