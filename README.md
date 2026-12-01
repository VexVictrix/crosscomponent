# crosscomponent

Rust-to-Rust WebAssembly component dynamic linking for the browser, with no
JavaScript on the call path. Data moves between components with multi-memory
`memory.copy`, and component-model async is first class. The API is shaped so
a wasmtime-backed native backend can follow.

Status: phase 0 (skeleton). See [docs/DESIGN.md](docs/DESIGN.md) for the
architecture and roadmap.

```bash
cargo test                                   # native: ABI, linking rules, adapter codegen (executed via wasmtime)
cargo build --target wasm32-unknown-unknown  # browser backend
```
