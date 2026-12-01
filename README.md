# crosscomponent

Rust-to-Rust WebAssembly component dynamic linking with one API for two
backends:

- **Browser** (`wasm32`): no JavaScript on the call path. Data moves between
  components with multi-memory `memory.copy` through generated adapters.
- **Native** (every other target): the same API on wasmtime.

Status: phases 0–8 done, plus wasmtime-style host functions, a dynamic `Val`
API, components that re-export their imports, stdin, and
`wasi:http/outgoing-handler` (`fetch` in the browser; feature `wasi-http`) (see
[docs/DESIGN.md](docs/DESIGN.md) for the architecture, roadmap, measurements
and the remaining differences between backends).

```rust
crosscomponent::bindgen!({ path: "wit/greeter.wit", world: "greeter" });

let engine = Engine::new(&Config::default())?;
let component = Component::new(&engine, &bytes)?;
let mut store = Store::new(&engine, MyState::default());
let mut linker = Linker::new(&engine);
crosscomponent::wasi::add_to_linker(&mut linker)?;   // MyState: wasi::WasiView
Greeter::add_to_linker(&mut linker)?;                 // MyState: my_greeter_host::Host
let instance = linker.instantiate_async(&mut store, &component).await?;
let greeter = Greeter::new(&mut store, &instance)?;
println!("{}", greeter.api.call_greet_async(&mut store, person).await?);
```

```bash
cargo test                                   # native backend + conformance tests, ABI and adapter codegen
cargo build --target wasm32-unknown-unknown  # browser backend
CHROMEDRIVER=$(which chromedriver) cargo test --release --target wasm32-unknown-unknown --tests
python tests/guests/build.py                  # rebuild guest fixtures (needs wasm32-wasip2; --big for the timing guest)
CHROMEDRIVER=$(which chromedriver) cargo test --release --target wasm32-unknown-unknown --features compile-timing --test web_compile_timing
python tests/guests/build.py --wac            # rebuild the wac compositions (needs `wac`, `wasm-tools`)
cargo test --features wasi-http --test native_http   # wasi:http natively (add the feature to browser runs too)
cargo bench --bench native                    # native benchmarks (criterion)
```
