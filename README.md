# crosscomponent

Rust-to-Rust WebAssembly component dynamic linking for the browser, with no
JavaScript on the call path. Data moves between components with multi-memory
`memory.copy`, and component-model async is first class. The API is shaped so
a wasmtime-backed native backend can follow.

Status: phases 0–6 done, plus wasmtime-style host functions, a dynamic `Val`
API, and components that re-export their imports (see [docs/DESIGN.md](docs/DESIGN.md) for the
architecture, roadmap and measurements).

```rust
crosscomponent::bindgen!({ path: "wit/greeter.wit", world: "greeter" });

let engine = Engine::new(&Config::default())?;
let component = Component::from_url(&engine, "/greeter.wasm").await?;
let mut store = Store::new(&engine, MyState::default());
let mut linker = Linker::new(&engine);
crosscomponent::web::wasi::add_to_linker(&mut linker)?;
Greeter::add_to_linker(&mut linker)?;          // MyState: my_greeter_host::Host
let instance = linker.instantiate_async(&mut store, &component).await?;
let greeter = Greeter::new(&mut store, &instance)?;
println!("{}", greeter.api.call_greet(&mut store, person)?);
```

```bash
cargo test                                   # native: ABI, linking rules, adapter codegen (executed via wasmtime)
cargo build --target wasm32-unknown-unknown  # browser backend
CHROMEDRIVER=$(which chromedriver) cargo test --release --target wasm32-unknown-unknown --tests
python tests/guests/build.py                  # rebuild guest fixtures (needs wasm32-wasip2; --big for the timing guest)
CHROMEDRIVER=$(which chromedriver) cargo test --release --target wasm32-unknown-unknown --features compile-timing --test web_compile_timing
python tests/guests/build.py --wac            # rebuild the wac compositions (needs `wac`, `wasm-tools`)
```
