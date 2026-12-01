# crosscomponent — design & plan

Rust-to-Rust WebAssembly **component** linking that runs in the browser with
**no JavaScript on the call path**, behind an API that can later be backed by
wasmtime on native hosts.

This document mostly covers the web backend. The native backend (wasmtime)
is a thin wrapper; phase 7 describes it and the differences that remain.

---

## 1. Goals and non-goals

**Goals**

1. Load components at runtime (`fetch` → bytes) and link them dynamically:
   one component's imports are satisfied by another component's exports, or by
   Rust host functions, matched by WIT interface name + semver.
2. Cross-component calls are **wasm → wasm**. No JS trampolines, no JS
   marshalling, no `Uint8Array` copies.
3. Data crosses components with **one `memory.copy` between linear memories**,
   using the multi-memory proposal, inside generated adapter code.
4. First-class **component-model async** (futures, streams, async lifts)
   exposed as Rust `async fn` on the host side.
5. A portable public API (`Engine`, `Store`, `Component`, `Linker`,
   `Instance`, `TypedFunc`) shaped so a wasmtime backend can implement it
   later without API changes.

**Non-goals (for now)**

- Real WASI. WASI interfaces are stubbed (section 9).
- Shared-memory threads.
- The `latin1+utf16` string encoding. It's recorded in the plan, but the
  adapter generator rejects it with a clear error until someone needs it.

**Guests can be written in any language.** The library is written in Rust,
but a guest can be any component: Rust, C/C++, Go, JS (componentize-js),
Python (componentize-py), C#, and so on. So the adapter compiler can't make
Rust-specific assumptions: it honours each component's own `realloc`,
`post-return`, memory, string-encoding and async options exactly as the
canonical ABI specifies. The conformance suite includes guests from several
languages.

**String encodings.** UTF-8 is the default, and it's what the Rust host
always uses. UTF-16 components are supported too: when the two sides of a
call use different encodings, the adapter transcodes inside wasm (§5.1).
When both sides use the same encoding, a string is one `memory.copy`.

### What "no JavaScript" means here

A browser can only create wasm instances through the `WebAssembly.*` JS API. We
call that API **from Rust** (`js-sys`), only while loading and linking. The
host crate still ships the small JS shim `wasm-bindgen` generates. We never
handwrite JS, never generate per-component JS (unlike jco), and **no JS runs
during a call**, whether guest → guest, host → guest or guest → host.

---

## 2. Background: how a component runs in a browser

Browsers don't support components natively. A component is a tree of **core
modules**, plus instructions for wiring them up: which core instance's export
feeds which import, where `canon lift` / `canon lower` apply, which memory and
`realloc` each function uses.

jco (`js-component-bindgen`) turns that tree into core `.wasm` files plus JS
that instantiates them and does the canonical-ABI lifting and lowering *in
JS*. That JS is what we remove.

Our approach is wasmtime's approach, rebuilt for the browser:

| wasmtime (native)                          | crosscomponent (web)                                   |
|--------------------------------------------|--------------------------------------------------------|
| `wasmtime-environ` translates the component | same crate, compiled to wasm32                         |
| FACT: fused adapters, compiled by Cranelift | our FACT: adapters emitted as core wasm with `wasm-encoder`, compiled by the browser |
| host calls through Cranelift trampolines    | host calls through the host's own funcref table (§5)   |
| fiber-based async                           | callback-lift async plus an executor in the host (§7)  |

---

## 3. Crate layout

```
src/
  lib.rs              picks the backend by target and re-exports the public API
  shared/             backend-independent; no js-sys, no wasmtime
    abi.rs            canonical ABI: value types, size/align, flattening
    error.rs          the Error type
    wit.rs            interface names, semver matching for dynamic linking
    mod.rs
  web/
    compile/          pure Rust codegen; builds on any target so native
                      `cargo test` covers it
      decompose.rs    component bytes -> LinkPlan (wasmtime-environ)
      fact/           adapter compiler (wasm-encoder)
        mod.rs        choosing between a direct link and a fused adapter
        copy.rs       multi-memory copy helpers
    runtime/          wasm32 only. Uses js_sys::WebAssembly directly (decided:
                      no wasm_runtime_layer / wasmer-js abstraction, which would
                      hide table, multi-memory and JSPI access)
      table.rs        funcref table trick for host<->guest calls
      mod.rs          Engine / Store / Component / Linker / Instance / TypedFunc
    wasi/             stub WASI providers
  native/             (future) wasmtime-backed implementation of the same API
```

`web::compile` deliberately avoids the browser. Decomposition and adapter
generation can be unit-tested and fuzzed natively.

---

## 4. Loading: component → LinkPlan

`Component::new(engine, bytes)`:

1. Validate with `wasmparser` (component model, multi-memory enabled).
2. Translate and inline with `wasmtime-environ`'s component translator. This
   is the same machinery `js-component-bindgen` is built on. It yields:
   - the list of core modules (static modules, compiled once each with
     `WebAssembly.compile` and cached by content hash),
   - an ordered list of **global initializers**: instantiate module *N* with
     these imports, lower import *X* with options {memory, realloc, encoding,
     async}, extract memory/realloc/post-return, and so on,
   - the component's type tables, which we convert to `shared::abi::ValType`.
3. Produce a plain-data **`LinkPlan`**: modules, initializers, imports and
   exports with types. Nothing in it is browser-specific.

**About `js-component-bindgen`:** its output is JS, so the library doesn't
depend on it. We depend on the layer underneath (`wasmtime-environ` +
`wasmparser`). jco stays useful as a **dev-time reference implementation**:
the test suite runs the same component under jco and under crosscomponent and
compares results (differential testing).

`wit-parser` is the type model for host bindings (the `bindgen!`-style macro
in phase 6) and for link-time type checks. `wit-component::decode` gets a
`Resolve` out of a component binary.

---

## 5. The call path

### 5.1 Three link strategies, fastest first

For every import→export edge the linker picks the cheapest strategy that is
correct (`web::compile::fact::LinkStrategy`):

1. **Direct**: the signature flattens to scalars only (ints, floats, bool,
   char, enums, flags; at most 16 flat params and 1 flat result; no strings,
   lists or resources) and the export has no `post-return`. The importer's core
   import is handed **the exporter's core export funcref itself**. No adapter
   exists, and the call costs the same as any cross-instance wasm call (in V8,
   one indirect call).
2. **Fused adapter**: anything with memory involved. We generate one core
   function per edge, batched into one adapter module per link so there is one
   compile per link, not per function. For `f: func(s: string) -> string`:
   ```
   ;; memory 0 = caller, memory 1 = callee
   dst = call $callee_realloc(0, 0, 1, len)
   memory.copy 1 0 (dst, src, len)          ;; the single copy
   ret = call $callee_f(dst, len)           ;; returns retptr in callee memory
   (p, n) = i32.load 1 ret ; i32.load 1 ret+4
   out = call $caller_realloc(0, 0, 1, n)
   memory.copy 0 1 (out, p, n)
   call $callee_post_return(ret)
   write (out, n) to the caller's retptr in memory 0
   ```
   Records and variants are copied field by field from the canonical-ABI
   layout. Contiguous byte-like lists (`list<u8>`, `list<f32>`, and any
   list whose elements are pure scalars with no padding) are copied with one
   `memory.copy` for the whole list. Re-entrancy (`may_enter`) is checked
   by the runtime: an instance is marked while the host has entered it and
   while it's calling a host function, and entering a marked instance is an
   error (see "Host functions" under phase 6). Guest → guest calls aren't
   tracked: a component can't import from itself, so they can't loop back
   without going through the host.

   **Transcoding.** UTF-8 ↔ UTF-16 conversion is emitted inline in the
   adapter as plain wasm loops, with no host call and no JS:
   - UTF-8 → UTF-16 allocates `2 × len` bytes. UTF-16 → UTF-8 allocates
     `3 × len` bytes.
   - The result is then shrunk to its exact size with `realloc`, which is
     what lets the host adopt the buffer as a `String`.
   - Unpaired surrogates become U+FFFD.
   - Measured: about 3–4× the cost of a same-encoding copy on mixed
     non-ASCII text. An ASCII fast path is a possible later optimisation.
3. **Host thunk**: a call into Rust host state, either a host function or a
   canon builtin such as `resource.drop`, `task.return` or `stream.read`.
   Still wasm → wasm (§5.2).

### 5.2 Host ↔ guest without JS: the funcref-table trick

The host is itself a wasm module, built from Rust with wasm-bindgen, so it has
a linear memory (`wasm_bindgen::memory()`) and an indirect function table
(`wasm_bindgen::function_table()`).

- **Host memory as an adapter memory.** A host↔guest adapter imports the
  host's `WebAssembly.Memory` as one of its memories. Arguments go straight
  from Rust's heap into the guest's heap with `memory.copy`, and back the same
  way. Growing memory doesn't break this, because the adapter uses memory
  instructions, not a cached `ArrayBuffer`.
- **Host → guest.** The adapter funcref goes into the host's growable function
  table (`Table.grow` + `Table.set`). In Rust a function pointer *is* a table
  index on wasm32, so the host calls it as an ordinary
  `extern "C" fn(i32, i32) -> i32`, which compiles to `call_indirect`. No JS.
- **Guest → host.** Host functions are `extern "C"` thunks with fixed core
  signatures. `Table.get(thunk as usize)` returns the thunk's funcref, which is
  passed directly as the guest's (or adapter's) import. The host allocator is
  exported the same way (`cc_host_realloc`), so adapters can allocate in host
  memory for strings and lists going from guest to host.

The host must be linked with a growable table (`-C link-arg=--growable-table`,
set in `.cargo/config.toml`). The trick also relies on `call_indirect` type
checks matching the adapter's signature exactly; the adapter compiler
guarantees this.

### 5.3 Cost model (targets to benchmark against)

| call shape                         | expected cost                                        |
|------------------------------------|------------------------------------------------------|
| scalar → scalar, direct link       | one wasm→wasm cross-instance call                    |
| `string` / `list<u8>` of N bytes   | 2 calls (realloc + callee) + `memory.copy` of N      |
| host → guest scalar                | one `call_indirect`                                  |
| stream<u8> chunk between guests    | one host thunk + one `memory.copy` (§7.3)            |

Benchmarks (phase 2+) compare against jco on the same components: ns per
scalar call, and GB/s for 1 KiB, 64 KiB and 1 MiB string and list round trips.

---

## 6. Dynamic linking

```rust
let engine = Engine::new(&Config::default())?;
let mut store = Store::new(&engine, MyState::default());
let mut linker = Linker::new(&engine);

crosscomponent::web::wasi::add_to_linker(&mut linker)?;
linker.instance("my:app/log@1.0.0")?.func_wrap(
    "write",
    |mut cx: StoreContextMut<'_, MyState>, (msg,): (String,)| {
        cx.data_mut().log.push(msg);
        Ok(())
    },
)?;

let math = Component::from_url(&engine, "/math.wasm").await?;
let math_inst = linker.instantiate_async(&mut store, &math).await?;
linker.define_instance_exports(&store, &math_inst)?;  // math's exports can now satisfy imports

let app = Component::from_url(&engine, "/app.wasm").await?;   // imports my:math/ops@1.2.0
let app_inst = linker.instantiate_async(&mut store, &app).await?;

let run = app_inst.get_typed_func::<(String,), (u32,)>(&mut store, "run")?;
let n = run.call_async(&mut store, ("hello".into(),)).await?;
```

- **Resolution.** Imports are matched by `namespace:package/interface`, plus
  semver compatibility: an import of `@1.2.0` accepts a provider of `@1.x`
  where x ≥ 2, following the component-model rule. Ambiguity is an error
  unless the provider is chosen explicitly.
- **Type checking.** Each import's function and resource types are checked
  structurally against the provider's export types before any code is
  generated.
- **Instantiation.** We walk the plan's initializers in order. When an
  initializer needs a lowered import, the providing memory now exists, so we
  emit (or reuse) the adapter at that point. The shim/fixup indirect-table
  pattern that wit-component already emits for lowered imports takes care of
  circular memory dependencies.
- **Caching.** Compiled core modules are cached per `Component` (two
  `Component`s made from the same bytes compile twice; an `Engine`-wide cache
  keyed by hash is planned). Adapter modules are cached per `Engine` by their
  bytes, which encode *(caller ABI, callee ABI, signature)*, so linking the
  same pair twice doesn't recompile. Nothing persists across page loads; see
  "Where load time goes" under phase 6.
- **Later:** unloading or replacing a provider (hot swap) by swapping the
  funcrefs in the importer's shim table.

---

## 7. Async

> **Current scope: WASI preview 2.** P2 components have no component-model
> async ABI. Their async model is `wasi:io/poll` pollables, and a guest blocks
> by calling `poll` / `block`. We implement that with JSPI: a blocking host
> import is an `async fn` on the Rust side, and the guest's stack suspends
> until it resolves. The host API is still `async`
> (`call_async`, `instantiate_async`). Everything after this note (the p3
> async ABI, futures, streams) is **deferred** to a later p3 milestone.
> `wasi:io/streams` in p2 are resources, handled through §8, not §7.3.

We will later target the component-model async ABI (WASI 0.3 / "p3"). **JSPI is a hard
dependency.** Callback (stackless) lifts are the fast path. Stackful async
lifts, and sync code that calls something that blocks, suspend through JSPI
(`WebAssembly.Suspending` / `WebAssembly.promising`, called from Rust via
js-sys). That covers every guest language, whatever lift style its toolchain
emits.

### 7.1 Runtime state (host side, in Rust)

Per `Store`, the host keeps:
- tasks and subtasks, with their state and backpressure,
- waitable sets,
- future and stream ends, each with an optional pending read or write
  (pointer, length, memory id).

The canon builtins (`task.return`, `waitable-set.{new,wait,poll,drop}`,
`waitable.join`, `subtask.drop`, `stream.*`, `future.*`, `context.{get,set}`,
`backpressure.set`, `yield`) are host thunks (§5.2): wasm → wasm calls into
this state.

### 7.2 Executor

A single-threaded executor owned by the `Store`. Guest tasks advance by calling
their callback export with an event; host futures are ordinary Rust futures.
The executor is driven by `wasm_bindgen_futures::spawn_local` (the browser
microtask queue, with no handwritten JS). `TypedFunc::call_async` returns a
Rust future that resolves when the callee runs `task.return`.

### 7.3 Streams with zero intermediate buffers

When a `stream.write` in component A meets a pending `stream.read` in
component B, the host calls a generated **copy helper** for the memory pair
(A, B): `memory.copy B A (dst, src, n * elem_size)`. Bytes go straight from A's
heap to B's heap. Copy helpers are generated once per memory pair and cached.
Host-side streams use the host memory as one end.

### 7.4 Sync ↔ async edges

- Async caller → sync callee: the callee runs to completion inside the
  subtask.
- Sync caller → async callee, or a sync import backed by an async host
  function: the sync caller's stack is suspended with JSPI until the result
  is ready. Host functions (WASI stubs included) can always be written as
  `async fn`.
- JSPI suspends the whole stack, so the host-side entry into the guest must
  be wrapped with `WebAssembly.promising`. `call_async` does this
  automatically.

---

## 8. Resources

- `own` / `borrow` handles live in per-instance handle tables in the Store.
  `resource.new`, `resource.rep` and `resource.drop` are host thunks.
- Passing a handle across components is a table move (own) or a scoped lend
  (borrow), done by the adapter calling a host thunk.
- Later: move the handle tables into a reserved region of adapter-owned wasm
  memory, so `resource.rep` becomes an inline load instead of a call.

---

## 9. WASI (preview 2)

`crosscomponent::web::wasi::add_to_linker(&mut linker)` gives a store whose
data implements `WasiView` (holding a `WasiCtx`) the following:

| interface | behaviour |
|-----------|-----------|
| `wasi:cli/environment` | args, env and cwd from `WasiCtx` |
| `wasi:cli/exit` | flushes output, then traps |
| `wasi:cli/std{in,out,err}`, `wasi:io/streams` | stdout/stderr go to `console.log` / `console.error`, line-buffered, or into `WasiCtx::capture`. Stdin reads the bytes given to `WasiCtx::set_stdin`, then reports `closed`. |
| `wasi:cli/terminal-*` | no terminal (`none`) |
| `wasi:io/error`, `wasi:io/poll` | host resources; pollables are ready now, at a deadline (timers), or when a JS promise settles (fetches, body reads); `block`/`poll` suspend the guest through JSPI |
| `wasi:http/{types,outgoing-handler}` | with the `wasi-http` feature: `fetch` (see below) |
| `wasi:clocks/*` | `performance.now()` / `Date.now()` |
| `wasi:random/*` | `crypto.getRandomValues` |
| `wasi:filesystem/preopens` | no directories |

- **Stubs:** every other `wasi:*` function becomes a stub that logs its name
  to the console and traps if it's called (`Linker::allow_wasi_stubs`).
  Unresolved WASI resource types get inert host types, so components that
  import more of WASI than they use still link.
- **Versions:** interfaces are defined at `@0.2.99`, so semver matching
  satisfies any 0.2.x import.
- **`wasi:http`** (feature `wasi-http`, `crosscomponent::wasi::http::add_to_linker`):
  - Requests go through `fetch`; the response future's pollable waits on
    its promise, and the body is an input stream over the response's
    `ReadableStream` reader, read chunk by chunk.
  - Browsers can't stream request bodies, so a request is sent when its
    body is finished (or at `handle` if no body was taken). Waiting for
    the response first gives `internal-error`; dropping the body without
    `finish` abandons the request.
  - CORS applies. A blocked or failed request (indistinguishable to a page)
    is `HTTP-request-denied`, a timeout `connection-timeout`. Headers pages
    may not set (`host`, `content-length`, `connection`, `sec-*`, ...) give
    `header-error.forbidden`; cross-origin responses only expose
    CORS-safelisted headers; trailers are always `none`.
  - The connect and first-byte timeouts abort the `fetch`;
    `between-bytes-timeout` is ignored. Server-side resources are types
    only, their functions stubs.
  - Natively the same call adds wasmtime-wasi-http, sharing the
    `WasiCtx`'s resource table.
- **Validated** with a real Rust std `wasm32-wasip2` binary
  (`tests/guests/hello`, rebuilt by `tests/guests/build.py`). It uses args,
  HashMap seeding through `wasi:random`, both clocks, stdout and stderr.
  Instantiate + link its 20 WASI imports + run takes ~1.9 ms with warm
  caches.

## 10. Portability to native (wasmtime)

- The public types mirror `wasmtime::component`: `Engine`, `Store<T>`,
  `Component`, `Linker<T>`, `Instance`, `TypedFunc<P, R>`, `func_wrap`,
  `instantiate_async`. The future `native` backend is mostly a thin wrapper.
- `shared::abi` defines the `ComponentType` / `Lift` / `Lower` traits that
  user types derive. Both backends use the same canonical-ABI layout, so a
  derive works unchanged on either.
- Everything browser-specific (table trick, `js-sys`, the microtask executor)
  stays in `web::runtime`.
- A shared conformance suite of guest components and expected results runs
  against every backend.

---

## 11. Browser requirements

| feature                     | needed for                       | status (late 2026)                                            |
|-----------------------------|----------------------------------|---------------------------------------------------------------|
| multi-memory                | adapters, stream copies (**required**) | Chrome 120+, Firefox 125+; landed in WebKit Feb 2026, stable Safari version unconfirmed |
| bulk memory, reference types | `memory.copy`, funcref tables   | all engines                                                   |
| JSPI                        | stackful async, sync→async bridging (**required**) | Chrome 137+, Firefox 153+, Safari in progress   |
| threads / SharedArrayBuffer | not used yet (see §14)            | needs cross-origin isolation (COOP/COEP)                      |

No fallback is planned for engines without multi-memory, because the only
fallback is copying in JS. `Engine::new` checks support with
`WebAssembly.validate` on a tiny two-memory module and returns a clear error.

---

## 12. Phased plan

Each phase ends with something runnable under `wasm-bindgen-test` in headless
Chrome and Firefox.

**Phase 0 — skeleton and spike** *(this commit, plus the spike)*
- Crate layout, canonical-ABI layout/flattening, multi-memory copy-helper
  generator, `LinkStrategy` selection, funcref-table helper.
- Spike: two hand-written core modules. The host calls a guest through the
  table trick, and a generated adapter copies a string between two memories.
  Measure it. This proves the no-JS call path before we build on it.
- **Spike result** (`tests/web_spike.rs`, headless Chromium, release build,
  one run each): host → adapter (realloc + `memory.copy` + call) → guest,
  through the host function table, with a guest → host call along the way.

  | payload | function-table call | same adapter called through JS |
  |---------|---------------------|--------------------------------|
  | 16 B    | ~19 ns              | ~81 ns                         |
  | 1 KiB   | ~28 ns (~37 GB/s)   | ~81 ns                         |
  | 1 MiB   | ~23 µs (~46 GB/s)   | ~23 µs                         |

  For small calls, the function-table path is about 4× faster than calling
  through JS. Large payloads are limited by copy bandwidth either way. Not
  yet tested in Firefox.
- Test fixtures: a `tests/guests/` workspace of Rust guests built with
  `wit-bindgen` for `wasm32-wasip2`.

**Phase 1 — decompose and run one component**
- `decompose.rs` over `wasmtime-environ`, producing a `LinkPlan`.
- Instantiate a component with no imports and call a scalar export from the
  host (direct strategy plus table trick).
- **Done.** `LinkPlan::from_component` runs in the browser (wasmtime-environ
  compiled to wasm32). A plan is checked natively by executing it on
  wasmtime's core API. `tests/web_component.rs` instantiates a component and
  calls root-level and interface exports through `TypedFunc` at ~6 ns/call.
  Exports are named `"func"` or `"iface#func"`. Guest traps aren't caught yet
  (they come with JSPI in phase 5).

**Phase 2 — FACT adapters, sync**
- Strings, lists (including the bulk-copy fast path), records, tuples,
  variants, options, results, flags, enums; indirect params and results;
  `post-return`.
- Guest↔guest, host→guest and guest→host.
- Typed API: `TypedFunc<P, R>` with `ComponentType` impls for std types.
- Benchmarks against jco.
- **Status: mostly done.**
  - `fact/adapt.rs` generates adapters from the type for strings, lists
    (whole lists of plain bytes in one copy, others copied raw then fixed up
    in place), records, tuples, variants/options/results (with flat-slot
    join coercions), flags and enums, plus spilled params and results and
    post-return.
  - Two caller ABIs: `Flat` (guest → guest) and `Memory`, which gives every
    host → guest call one fixed `(args_ptr, results_ptr)` signature.
  - 10 adapter tests run the generated code natively on wasmtime.
  - Host side (`runtime/host_abi.rs`): `Lower`/`Lift` for primitives,
    `String`/`&str`, `Vec<T>`/`&[T]`, `Option`, `Result` and tuples.
    Lowering a `&str` passes the Rust string's own bytes with no host copy;
    lifting adopts adapter-allocated buffers without copying.
  - Measured in Chromium: `get_direct_func` ~6 ns, typed scalar ~15 ns,
    `concat(8 B)` ~85 ns, `concat(1 KiB)` ~200 ns, 64 KiB at ~18 GB/s.
  - **Left:** guest→guest at runtime (needs the phase 3 linker; the generator
    already supports it), guest→host (host functions, phase 3), host
    `Lower`/`Lift` for user records/enums/flags (a derive macro, phase 6),
    a jco comparison, and adapter caching.

**Phase 3 — Linker and dynamic linking**
- Name and semver resolution, structural type checks, adapter caching,
  `Component::from_url`, WASI stubs, error reporting.
- **Status: done except WASI stubs.**
  - `Linker` resolves lowered imports against Rust host functions
    (`linker.instance("ns:pkg/iface@x.y.z")?.func_wrap(name, closure)`) and
    against other instances' exports (`define_instance_exports`). It matches
    the exact name first, then the newest semver-compatible provider.
  - Signatures are checked structurally, and unresolved imports are
    reported before anything is compiled.
  - **Guest → guest:** a direct funcref for scalar-only signatures, otherwise
    a `Flat`→`Lifted` adapter, transcoding when the encodings differ.
  - **Guest → host:** a `Flat`→`Host` adapter. It writes the args tuple into
    host memory and calls `cc_host_dispatch(func_id, args, results)`, then
    `cc_host_post_return` once the results have been copied. The dispatcher
    finds the store through a thread-local pointer set for every host →
    guest call, so calls can nest.
  - Core instances are created synchronously, so start functions can call
    host imports.
  - Compiled adapters are cached per `Engine` by their bytes.
  - `Component::from_url` fetches through web-sys.
  - Measured: guest → guest scalar call ~4 ns. Guest → guest string call
    (UTF-8 → UTF-16 → UTF-8) ~110 ns. Setting the thread-local store pointer
    raised host → guest direct calls from ~6 ns to ~10 ns; skipping it for
    instances with no host imports would win that back.
  - WASI was moved after phase 4, because it needs host resources. It's
    now done (§9).

**Phase 4 — resources**
- Handle tables, own/borrow transfer, destructors.
- **Status: guest-defined resources done.**
  - **Plan:** records resource tables (resolved to defined or imported
    resources), defined resources with their destructors, exported resource
    types, and `resource.new` / `rep` / `drop` built-ins.
  - **Runtime** (`host_func.rs`): one handle table per subcomponent instance,
    plus a host table. Handles are 1-based and carry rep, type, own/borrow,
    a lend count and their lender. Resource types are store-wide ids.
  - **Built-ins:** each one is a small wasm shim (`fact/shim.rs`) that binds
    its table and type as constants and forwards to one host function, so
    there's still no JS.
  - **Destructors:** a guest's destructor sits in the host function table
    and runs after the state borrow is released, so it can re-enter.
  - **Adapters:**
    - `own` handles move with `transfer(from, to, type, h)`, which checks the
      type and that the handle is owned and not lent out.
    - `borrow`s are lent with `borrow(...)`. A borrow passed into the
      implementing component arrives as the bare rep; otherwise a borrow
      handle is created.
    - Borrows are tracked per call between `enter` and `exit`. At `exit`,
      borrows still outstanding are released, more leniently than the spec,
      which traps.
    - Handles inside variants, lists and records are handled, and so are
      `own` handles in flat results.
  - **Linking:** imported resource types resolve by name and semver against
    exported ones. Signatures are compared after mapping resource indices
    to store-wide type ids.
  - **Host API:** `ResourceAny` (own; moves when passed) and `BorrowAny`.
    Their types match any resource at link time and are checked at runtime
    when the handle moves.
  - Measured: guest↔guest create + move + 2 borrows + drop with destructor
    ~196 ns. A host call passing a borrow ~49 ns.
  - **Host-defined resources (done):**
    - Register them with `linker.instance(..)?.resource::<R>(name, dtor)`.
      The Rust type `R` identifies the resource type.
    - Host functions use `Resource<R>` (own) and `Borrow<R>`.
    - The rep is chosen by the host, typically an index into a table in
      the store's data. Borrows arrive as the rep, since the host table is
      the resource's home.
    - A guest dropping its last own handle runs the Rust `dtor(data, rep)`.
  - **Engine limit found:** engines cap how many `WebAssembly.Memory`
    objects can be reserved at once. Instantiating many short-lived stores
    in a tight loop can hit it before GC runs. The adapters' placeholder
    caller memory is shared per thread for this reason.
  - **Left:**
    - Strict spec traps instead of the lenient borrow clean-up.
    - Catchable traps: a misuse of a handle currently panics (a wasm trap).

**Phase 5 — p2 async via JSPI**
- `wasi:io/poll` pollables, async host functions that suspend the guest
  through JSPI, `call_async`.
- **Status: done.**
  - **Async host functions:**
    `linker.instance(..)?.func_wrap_async(name, |cx, params| Box::new(async { .. }))`.
    The future may hold the store context across `.await`s (changed in the
    host-function work under phase 6; it first got only `&mut T` before
    returning a `'static` future).
    - The adapter mode `CalleeAbi::HostAsync` calls a JSPI `Suspending`
      import, one per thread, created from a wasm-bindgen closure.
    - That import starts the future and returns a promise resolving to a
      token. When the guest resumes, the adapter calls
      `cc_reenter(token)`, so the right store is current again even if other
      stores ran meanwhile. A test runs two stores suspended at once.
    - JS appears only on this path: the `Suspending` wrapper and the
      promise. Sync calls stay wasm → wasm.
  - **`TypedFunc::call_async`** goes through `WebAssembly.promising(adapter)`.
    The guest may suspend, and **traps come back as `Err(Error::Trap)`**, so
    the store stays usable. Cost: ~4.3 µs per call (a JS boundary plus a
    promise), against ~50 ns for `call`. Use `call` on hot paths that never
    suspend. A plain `call` that hits a suspension traps.
  - **WASI:** pollables carry deadlines. `pollable.block` and `poll` are
    async host functions that sleep with `setTimeout`. A real Rust
    `thread::sleep` (`tests/guests/sleeper`) sleeps 3 × 25 ms while the page
    keeps running (the test counts event-loop turns during the call).

**Later — p3 async** (deferred)
- Callback lifts, the canon async builtins, futures, and streams with direct
  memory-to-memory copies.

**Phase 6 — ergonomics**
- A `bindgen!` macro from WIT (via `wit-parser`) for typed host imports and
  exports.
- Persist compiled modules in IndexedDB.
- **Status: done, with changes to the second item.**
  - **`bindgen!`** (crate `crosscomponent-macro`, re-exported as
    `crosscomponent::bindgen!`) reads WIT with `wit-parser` and generates:
    - Rust types for records, enums and variants, with `ComponentType` /
      `Lower` / `Lift` impls whose layouts are computed at compile time;
    - a `Host` trait and `add_to_linker` per imported interface;
    - an `Exports` struct with `call_<f>` / `call_<f>_async` per exported
      interface;
    - a world struct with `new` and a combined `add_to_linker`.

    It's tested against a real wit-bindgen 0.63 guest
    (`tests/guests/greeter`), an independent canonical-ABI implementation.
    Not supported yet: resources, async functions. (`flags` was added with
    the host-function work below.)
  - **Precompiled plans were built, then removed.** A serialised `LinkPlan`
    let the browser build drop `wasmtime-environ` (~814 KB gzipped with it,
    ~121 KB without), but decomposing the 103 KB hello component in the
    browser takes only ~1.9 ms, so it saved size, not load time. A single
    loading path (component binaries in, decomposed in wasm) was judged
    worth more than the size, so the format, the CLI and the `decompose`
    feature are gone.
  - **IndexedDB caching was dropped.** As far as I know, browsers no longer
    allow storing `WebAssembly.Module` objects in IndexedDB. Engines cache
    compiled code themselves for modules compiled from a URL's response
    (`compileStreaming`). That cache keys on the URL, and our core modules
    are pulled out of a component. A possible follow-up keeps one loading
    path: store each extracted core module in Cache Storage under a URL
    made from its hash and compile it with `compileStreaming`. Whether
    engines apply their code cache to such responses is unverified.
  - **Where load time goes** (`tests/web_compile_timing.rs`, behind the
    `compile-timing` feature since its 1.8 MB fixture isn't committed; headless
    Chrome, desktop, ms, typical of 3 runs). `big` is a 1.8 MB release
    guest using regex, serde_json and syn (`tests/guests/big`):

    | component | decompose | compile (cold) | 1st instantiate | 1st run | warm instantiate | warm run |
    |-----------|-----------|----------------|-----------------|---------|------------------|----------|
    | hello, 100 KB | ~1.3 | ~1–2 | ~4 | ~2.4 | ~1.5 | ~0.12 |
    | big, 1.8 MB   | ~3.5 | ~5   | ~8 | ~18  | ~1.6 | ~2.4  |

    - The first component decomposed in a page pays a one-time ~30 ms
      (and ~5 ms more on its first instantiation): V8 compiling
      crosscomponent's own code lazily, not decomposition. In production
      the host `.wasm` is loaded from a URL, so the browser's code cache
      should cover this. Not verified here.
    - `WebAssembly.compile` is cheap because V8 compiles functions lazily
      on first call. Most compile cost shows up as the first run being
      slower: ~15 ms of the first `big` run is compiling the code it
      touches.
    - Per page load, `big` pays about 25 ms of one-time cost (decompose,
      compile, adapters, lazy compilation) against ~4 ms warm. A
      persistent code cache could save part of the ~20 ms that is
      compilation. That cost grows with code size, so it matters more
      for much larger guests (e.g. interpreters packaged as components)
      and slower devices. Native Cranelift compiles are much slower, so
      caching should be worth more there.

**Phase 6, continued — host functions**
- **Status: done.** The host-function API now matches wasmtime's:
  - **Store contexts.** Host functions get a `StoreContextMut<'_, T>` and
    return `Result<R>`. Every API that takes a store
    (`get_typed_func`, `call`, `call_async`, `instantiate_async`,
    `resource_drop`, generated bindings) accepts `impl AsContextMut`, so a
    host function can call guest exports by passing its context. The
    `extern "C"` dispatch thunks now point at the `Store` itself rather
    than its host state, which is what makes the context available.
  - **Errors trap the guest.** A host function's `Err` is kept in the
    store and the dispatcher returns status 1; the adapter checks the
    status right after the call and executes `unreachable`. No Rust frames
    are on the stack when the trap unwinds, so nothing leaks.
    `call_async` returns the host's own error (`Error::Host`, or
    `Error::Exit(code)` from `wasi:cli/exit`, which used to panic). Async
    host functions report status through `cc_reenter`. A sync `call` still
    can't catch traps.
  - **Re-entry checks.** Each instance has an on-stack flag, set while the
    host has entered it and while it's calling a host function (host
    functions are registered per importing instance, so the dispatcher
    knows the caller). Calling into a flagged instance returns
    `Error::Trap`. Cost: ~4 ns per host → guest call (typed no-op call
    ~23 → ~27 ns, direct call ~10 → ~13 ns, measured at 200k iterations;
    shorter loops mostly time V8's baseline-compiled code).
  - **`flags`.** `crosscomponent::flags! { pub struct P { const A; .. } }`
    defines a bitflags-style type with `ComponentType` / `Lower` / `Lift`
    (up to 32 flags, 1/2/4-byte layouts). `bindgen!` generates these for
    WIT `flags`.
  - Tests: `tests/web_host_funcs.rs` (host errors, host → other guest
    calls from sync and async host functions, re-entry, async functions
    that use the store after awaiting, flags of 3 and 10 labels,
    `wasi:cli/exit`), a `grant` function with flags both ways in the
    bindgen greeter, and a native adapter test that a failed host call
    traps before post-return.
  - Not changed: resource destructors still get `&mut T` and can't fail.

**Phase 6, continued — dynamic values and pass-through components**
- **Status: done.**
  - **Dynamic `Val` API** (mirrors `wasmtime::component::{Val, Func,
    Linker::func_new}`), for hosts that only learn a component's types at
    runtime:
    - `Instance::get_func(store, name) -> Func`, with
      `call`/`call_async(store, &[Val], &mut [Val])` and `params()` /
      `results()` for its type.
    - `LinkerInstance::func_new` / `func_new_async`: host functions on
      `Val`s that take their type from each import they satisfy (they're
      made concrete per import at link time, so they skip the signature
      check). A result of the wrong type traps the guest with
      `Error::TypeMismatch`.
    - Reflection: `Component::exports()` / `imports()` and
      `Instance::exports(store)` list functions with their `FuncType`.
    - Named types: the plan keeps a `shared::types::Type` next to each
      function's `ValType` signature, with record field, case and flag
      names (from wasmtime-environ's type tables).
    - Calls use the same adapters as typed calls. A `Codec` (layout tree:
      offsets, discriminant sizes, payload offsets) is computed once per
      function; each call walks it to write params into, and read results
      out of, the canonical tuples in host memory. Values that don't match
      the parameter types are an error before the guest runs.
    - Cost: `classify(u32) -> enum` ~110 ns dynamic vs ~40 ns typed (most
      of the difference is the `String` in `Val::Enum`); `greet(record) ->
      string` with a host call ~1.3 µs either way, since copying dominates.
    - Tests (`tests/web_dynamic.rs`) drive the wit-bindgen greeter guest
      entirely through `Val`s, with its host interface implemented by
      `func_new`.
  - **Top-level re-exports of imports** (`(export "f" (func $imported))`,
    `(export "ns:pkg/i" (instance $imported))`, as `wac` emits).
    wasmtime-environ's translator rejects these, so
    `compile::reexport::strip` removes them from the binary first, with
    wasmparser/wasm-encoder, and records them in `LinkPlan::reexports`.
    Only exports in the trailing run of export sections are removed
    (where components put exports); later exports' func/instance indices
    are renumbered. At instantiation the linker resolves each re-export to
    the import's provider: `define_instance_exports` then defines the
    original provider (another instance's export or a host function) under
    the export's name, so importers link straight to it with no extra hop.
    `get_typed_func`/`get_func` on a re-export forward to the providing
    instance. Calling a host-provided re-export *from the host* isn't
    supported (`Error::Unimplemented`). A whole-instance re-export forwards
    everything the linker defines for that interface, which may be a
    superset of the imported instance type.
  - **Lowered imports lifted as exports** (`canon lift` of a `canon lower`
    core function): every lowered import is now linked during
    instantiation (also ones no core module takes), and kept per instance
    so an export can use it as its core function.
  - **Exports nested deeper than one instance:** named by path inside the
    top-level interface (`my:outer/api@1.0.0#inner/deep/g`), matching how
    nested imports were already named, so importers link by path.
  - Tests: `tests/web_reexports.rs`, plus native tests of the binary
    rewrite (`compile::reexport`).
  - **Real `wac` compositions** (`tests/web_wac.rs`; sources in
    `tests/wac`, rebuilt with `python tests/guests/build.py --wac`):
    `wac plug` of scalar, string (UTF-8 and UTF-16) and resource-passing
    components, and `wac compose` scripts that re-export an import and a
    nested component's re-exported instance. Testing them found a gap no
    hand-written test had hit: when one *nested* component calls another,
    wasmtime-environ generates its own fused adapters (its FACT) inside
    the plan, and those import runtime hooks. They're now provided:
    - `may_leave` flag globals, one mutable i32 per component instance;
    - resource transfer own/borrow/borrow-to-owner and enter/exit sync
      call, mapped onto our handle tables through a per-instance map from
      the plan's resource-table indices;
    - hostcall fuel (unlimited);
    - trap reporting;
    - string transcoders (copy, UTF-8 → UTF-16, UTF-16 → UTF-8), which
      wasmtime runs as native host calls; here they're wasm over the two
      memories (`compile/fact/transcoders.wat`, compiled by `build.rs`,
      instantiated per memory pair), so string copies stay in wasm.

    The decomposer turns off wasmtime's `concurrency_support` tunable, so
    these adapters don't use p3 task-context slots. Latin-1+UTF-16
    transcoders and 64-bit memories remain unsupported.

**Phase 7 — native backend**
- `native/` wrapping wasmtime, run against the shared conformance suite.
- **Status: done.** `src/native/` (every target except `wasm32`) implements
  the same API on wasmtime 51, and the crate root re-exports whichever
  backend the target uses, plus a portable `crosscomponent::wasi`
  (`WasiCtx`, `WasiView`, `add_to_linker`).
  - **Shape:** thin wrappers around wasmtime's component API. Store data
    is wrapped in a `Data<T>`, which holds the backend's own per-store
    state and implements wasmtime-wasi's `WasiView` (implementing it on the
    user's `T` would break the orphan rule), so users keep our `WasiView`.
    Errors map both ways: a host function's `Error` travels through
    wasmtime and comes back as itself; wasmtime-wasi's exit becomes
    `Error::Exit`.
  - **Typed values** use wasmtime's `ComponentType`/`Lower`/`Lift`.
    `bindgen!` emits wasmtime's derives natively (with WIT names, and
    `wasmtime_crate` pointing at our re-export, so user crates don't depend
    on wasmtime) and our impls in the browser. `flags!` now takes each
    flag's WIT name (`const READ = "read";`), since wasmtime checks names;
    natively it implements wasmtime's traits by delegating to a hidden type
    from wasmtime's own `flags!`, so the Rust type and its methods are the
    same on both backends.
  - **WASI** is wasmtime-wasi (all of preview 2), configured from the same
    `WasiCtx` fields; `capturing()` uses an in-memory pipe.
  - **Linking instances** (`define_instance_exports`): wasmtime has no
    API to link one instance's exports into another's imports, so each
    export is forwarded by an async `func_new` host function calling
    `Func::call_async` (the export is looked up once, on the first call).
    A guest → guest call plus a host call costs ~0.84 µs (wac-composed:
    ~131 ns sync, ~254 ns `call_async`). Most of it is the nested
    `call_async`, which runs on a second fiber: wasmtime's on-demand
    allocator mapped a fresh fiber stack for it on every call (~9.4 µs),
    so the engine now reuses stacks through `Config::with_host_stack`
    (`src/native/stacks.rs`, Unix only; a small pool per engine). A sync
    forwarder isn't possible: wasmtime 51 rejects a blocking `call` made
    from inside a fiber ("cannot do blocking `call` from an async
    context"), and importers are already on one.
  - **Behaviour aligned to wasmtime** in the browser backend: after a trap
    (including a failed host function or `wasi:cli/exit`) nothing in the
    store may be entered again. The browser used to allow it; wasmtime
    poisons the whole store, since a trap can leave shared state (handle
    tables) inconsistent. Conversely the native wrapper adds the
    re-entry check wasmtime skips for host → guest calls made from host
    functions.
  - **Differences that remain** (natively):
    - host closures must be `Send + Sync`, async host futures `Send`, and
      store data `Send` for async calls;
    - wasmtime runs async host functions only under `call_async`, and a
      sync `call` can't be made from inside one; imports linked from
      another instance are async, so call such instances with
      `call_async`;
    - resource types defined by one component and imported by another
      through the linker aren't supported (wasmtime binds an imported
      resource's destructor to the linker's definition, with no way to
      forward to the defining guest);
    - components that re-export their imports are rejected (by wasmtime);
    - `Borrow<R>` is `Resource<R>` and `BorrowAny` is `ResourceAny`
      (wasmtime uses one type for both); `ResourceAny::borrow()` is
      browser-only;
    - browser-only extras: `Component::from_url`/`plan()`,
      `Engine::adapter_cache_len`; native-only: `Component::from_file`.
  - **Tests:** `tests/portable.rs` builds unchanged for both targets and
    runs natively (`cargo test`, tokio) and in Chrome: WASI hello and exit,
    host errors, host → guest callbacks, re-entry, flags, async host
    functions, host-defined resources, instance linking, nested exports,
    the `bindgen!` greeter, and dynamic values with `func_new`.

**Phase 8 — stdin, `wasi:http`, native benchmarks**
- **Status: done.**
  - **stdin** on both backends: `WasiCtx::set_stdin(bytes)`. In the browser,
    streams and pollables are now tables (`Slab`s) instead of fixed stdio
    reps, which `wasi:http` builds on.
  - **`wasi:http/outgoing-handler`** behind the `wasi-http` feature: `fetch`
    in the browser (section 9), wasmtime-wasi-http natively. Same API:
    `wasi::add_to_linker` then `wasi::http::add_to_linker`.
  - **Tests:** a Rust `wasm32-wasip2` client (`tests/guests/fetcher`, using
    the `wasip2` crate) runs GET and POST (body written after `handle`)
    against a localhost echo server natively (`tests/native_http.rs`) and
    against the test runner's origin in Chrome (`tests/web_wasi.rs`), plus
    error mapping. `tests/guests/cat` checks stdin in the portable suite.
  - **Native benchmarks** (`cargo bench --bench native`, criterion,
    `benches/native.rs`; same components as the browser `bench_*` tests).
    Linux x86-64 desktop, release, against the Chromium numbers above:

    | measurement | native (wasmtime 51) | raw wasmtime | browser |
    |-------------|----------------------|--------------|---------|
    | host → guest scalar `add`, typed `call` | ~72 ns | ~72 ns | ~27 ns (direct ~13 ns) |
    | same, `call_async` | ~196 ns | | ~4.3 µs |
    | same, dynamic `Val` | ~221 ns | | (~110 ns for `classify`) |
    | `concat` 8 B | ~257 ns | ~252 ns | ~85 ns |
    | `concat` 1 KiB | ~319 ns | ~316 ns | ~200 ns |
    | `concat` 64 KiB | ~4.7 µs (~26 GB/s) | ~4.7 µs | (~18 GB/s) |
    | echo 1 KiB, UTF-8 / UTF-16 guest | ~0.81 / ~2.5 µs | | |
    | guest → guest + host call, wac-composed | ~131 ns (`call`) | | |
    | guest → guest + host call, linked at runtime | ~0.84 µs (`call_async`; ~9.4 µs before fiber stacks were reused) | | ~4 ns guest → guest |
    | compile hello (103 KB) | ~16 ms (Cranelift) | | ~1–2 ms (lazy) |
    | instantiate + run hello with WASI | ~54 µs | | ~1.5 ms warm |

    - The wrapper costs nothing measurable: typed calls match raw wasmtime.
    - Calls into wasm are cheaper in the browser: the generated adapters
      are plain wasm calls, while wasmtime's host → guest entry is ~70 ns.
    - Instantiation and WASI are much faster natively (no JS objects to
      build, no per-instance adapter compilation), compilation slower
      (Cranelift compiles eagerly; V8 compiles lazily).
    - **Runtime-linked instances cost more natively:** each forwarded call
      is an async host function running a nested `Func::call_async` on a
      second fiber (~0.84 µs with reused fiber stacks, down from ~9.4 µs
      when each call mapped a new stack). wac-composed components avoid
      it, since wasmtime fuses the adapter.

---

## 13. Risks and open questions

- **`wasmtime-environ` on wasm32**: it works (jco ships it inside wasm), but
  it adds code size and churns between versions. Mitigation: pin the
  version. Code size is accepted (phase 6 dropped precompiled plans).
- **The table trick depends on toolchain details**: a growable table, wasm-bindgen's
  handling of `__indirect_function_table`, and exact signature matches.
  Phase 0 de-risks this.
- **The async ABI is still moving.** Keep async in its own module and track
  the spec and `wit-bindgen` releases.
- **Safari multi-memory** in stable releases still needs confirming.
- **Guest toolchains**: async guests need p3 async support in each
  language's bindgen, so the fixture versions are pinned per language.

---

## 14. Threading model

- **`Store` is `!Send` and lives on one thread (window or worker).** It owns
  JS objects (`WebAssembly.Instance`, `Table`, funcrefs) that can't move
  between realms, and wasm funcrefs can't be called across workers at all.
  Even with SharedArrayBuffer, two workers can share memory bytes, never
  instances or functions.
- **`Engine` is cloneable per worker.** A compiled `WebAssembly.Module` can be
  posted to a worker, so the engine's module and adapter cache can be shared:
  compile once, then instantiate in each worker's own `Store`. No
  SharedArrayBuffer is needed for this.
- **Cross-worker calls go over channels**, not direct calls: a component in
  worker A reaches one in worker B through a message-passing proxy, with
  async semantics. The payload is copied once into a transferable buffer, or
  into a shared buffer when cross-origin isolated.
- **Shared-memory threads inside a component** wait on the component-model
  shared-everything-threads proposal. Guests built today use non-shared
  memory, and the host's memory would need an atomics build (`build-std`).
  This is revisited once the proposal and the toolchains support it.
