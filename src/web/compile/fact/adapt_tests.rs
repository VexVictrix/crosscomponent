//! Executes generated adapters on wasmtime (core API only): a "caller" with
//! its own memory and realloc, the adapter, and a hand-written callee.

use super::*;
use crate::shared::abi::{StringEncoding, ValType as V, record_offsets};
use wasmtime::{Engine, Extern, Func, Instance, Memory, Module, Store, Val};

const CALLER_LIBC: &str = r#"
(module
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 1024))
  (func (export "realloc") (param i32 i32 i32 i32) (result i32)
    (local $p i32)
    global.get $bump local.get 2 i32.add i32.const 1 i32.sub
    i32.const 0 local.get 2 i32.sub i32.and local.set $p
    local.get $p local.get 3 i32.add global.set $bump
    ;; real realloc semantics: keep min(old_size, new_size) bytes
    local.get 0
    if
      local.get $p local.get 0
      local.get 1 local.get 3 local.get 1 local.get 3 i32.lt_u select
      memory.copy
    end
    local.get $p))
"#;

struct H {
    rt: std::collections::HashMap<AdapterImport, Func>,
    engine: Engine,
    store: Store<()>,
    caller: Instance,
    callee: Instance,
    /// Host-side cursor for placing test inputs in caller memory.
    cursor: u32,
}

impl H {
    fn new() -> Self {
        let mut cfg = wasmtime::Config::new();
        cfg.wasm_multi_memory(true);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, ());
        let inst = |store: &mut Store<()>, wat: &str| {
            let m = Module::new(&engine, wat::parse_str(wat).unwrap()).unwrap();
            Instance::new(store, &m, &[]).unwrap()
        };
        let caller = inst(&mut store, CALLER_LIBC);
        let callee = inst(
            &mut store,
            include_str!("../../../../tests/fixtures/adapt_callee.wat"),
        );
        Self {
            rt: Default::default(),
            engine,
            store,
            caller,
            callee,
            cursor: 32 * 1024,
        }
    }

    fn mem(&mut self, inst: Instance) -> Memory {
        inst.get_memory(&mut self.store, "memory").unwrap()
    }

    /// Write bytes into caller memory (aligned to 8) and return their address.
    fn put(&mut self, bytes: &[u8]) -> i32 {
        let at = self.cursor.next_multiple_of(8);
        let m = self.mem(self.caller);
        m.write(&mut self.store, at as usize, bytes).unwrap();
        self.cursor = at + bytes.len() as u32;
        at as i32
    }

    fn put_str(&mut self, s: &str) -> (i32, i32) {
        (self.put(s.as_bytes()), s.len() as i32)
    }

    fn read(&mut self, addr: i32, len: usize) -> Vec<u8> {
        let m = self.mem(self.caller);
        let mut v = vec![0; len];
        m.read(&self.store, addr as usize, &mut v).unwrap();
        v
    }

    fn u32_at(&mut self, addr: i32) -> i32 {
        i32::from_le_bytes(self.read(addr, 4).try_into().unwrap())
    }

    fn string_at(&mut self, addr: i32) -> String {
        let (p, n) = (self.u32_at(addr), self.u32_at(addr + 4));
        String::from_utf8(self.read(p, n as usize)).unwrap()
    }

    fn adapter(&mut self, spec: AdapterSpec, func: &str, post_return: Option<&str>) -> Func {
        let module = generate(&spec).unwrap();
        wasmparser::Validator::new_with_features(crate::web::compile::required_features())
            .validate_all(&module.wasm)
            .expect("adapter validates");
        let imports: Vec<Extern> = module
            .imports
            .iter()
            .map(|k| match k {
                AdapterImport::CallerMemory => self.mem(self.caller).into(),
                AdapterImport::CalleeMemory => self.mem(self.callee).into(),
                AdapterImport::CalleeFunc => {
                    self.callee.get_func(&mut self.store, func).unwrap().into()
                }
                AdapterImport::CalleeRealloc => self
                    .callee
                    .get_func(&mut self.store, "realloc")
                    .unwrap()
                    .into(),
                AdapterImport::CallerRealloc => self
                    .caller
                    .get_func(&mut self.store, "realloc")
                    .unwrap()
                    .into(),
                AdapterImport::CalleePostReturn => self
                    .callee
                    .get_func(&mut self.store, post_return.unwrap())
                    .unwrap()
                    .into(),
                other => self.rt.get(other).cloned().expect("rt import").into(),
            })
            .collect();
        let m = Module::new(&self.engine, &module.wasm).unwrap();
        Instance::new(&mut self.store, &m, &imports)
            .unwrap()
            .get_func(&mut self.store, ADAPTER_EXPORT)
            .unwrap()
    }

    fn call(&mut self, f: Func, args: &[Val]) -> Vec<Val> {
        let n = f.ty(&self.store).results().len();
        let mut out = vec![Val::I32(0); n];
        f.call(&mut self.store, args, &mut out).unwrap();
        out
    }
}

fn i(v: i32) -> Val {
    Val::I32(v)
}

fn sum(s: &str) -> i32 {
    s.bytes().map(|b| b as i32).sum()
}

fn opt(t: V) -> V {
    V::Option(Box::new(t))
}

#[test]
fn concat_flat_abi() {
    let mut h = H::new();
    let spec = AdapterSpec {
        params: &[V::String, V::String],
        results: &[V::String],
        caller: CallerAbi::Flat,
        callee: CalleeAbi::Lifted,
        callee_post_return: true,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "concat", Some("reset"));
    let (a, al) = h.put_str("cross");
    let (b, bl) = h.put_str("component");
    let ret = h.put(&[0; 8]);
    h.call(f, &[i(a), i(al), i(b), i(bl), i(ret)]);
    assert_eq!(h.string_at(ret), "crosscomponent");
}

#[test]
fn concat_memory_abi() {
    let mut h = H::new();
    let spec = AdapterSpec {
        params: &[V::String, V::String],
        results: &[V::String],
        caller: CallerAbi::Memory,
        callee: CalleeAbi::Lifted,
        callee_post_return: true,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "concat", Some("reset"));
    let (a, al) = h.put_str("héllo ");
    let (b, bl) = h.put_str("wörld");
    let args: Vec<u8> = [a, al, b, bl]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let args = h.put(&args);
    let res = h.put(&[0; 8]);
    h.call(f, &[i(args), i(res)]);
    assert_eq!(h.string_at(res), "héllo wörld");
}

#[test]
fn list_of_strings_fixup() {
    let mut h = H::new();
    let spec = AdapterSpec {
        params: &[V::List(Box::new(V::String))],
        results: &[V::U32],
        caller: CallerAbi::Flat,
        callee: CalleeAbi::Lifted,
        callee_post_return: false,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "list_sum", None);
    let words = ["alpha", "", "gamma", "δ"];
    let mut arr = Vec::new();
    for w in words {
        let (p, n) = h.put_str(w);
        arr.extend(p.to_le_bytes());
        arr.extend(n.to_le_bytes());
    }
    let list = h.put(&arr);
    let out = h.call(f, &[i(list), i(words.len() as i32)]);
    assert_eq!(
        out[0].unwrap_i32(),
        words.iter().map(|w| sum(w)).sum::<i32>()
    );
}

#[test]
fn variants_with_joined_slots() {
    let mut h = H::new();
    let result = V::Result {
        ok: Some(Box::new(V::U64)),
        err: Some(Box::new(V::String)),
    };
    let params = [opt(V::String), result];
    let spec = AdapterSpec {
        params: &params,
        results: &[V::U32],
        caller: CallerAbi::Flat,
        callee: CalleeAbi::Lifted,
        callee_post_return: false,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "pick", None);

    let (s, sl) = h.put_str("hi");
    let (e, el) = h.put_str("xyz");
    // some("hi"), err("xyz"): the err pointer sits in an i64 slot.
    let out = h.call(f, &[i(1), i(s), i(sl), i(1), Val::I64(e as i64), i(el)]);
    assert_eq!(out[0].unwrap_i32(), sum("hi") + sum("xyz"));
    // none, ok(5)
    let out = h.call(f, &[i(0), i(0), i(0), i(0), Val::I64(5), i(0)]);
    assert_eq!(out[0].unwrap_i32(), 5);
}

#[test]
fn variants_from_memory_abi() {
    let mut h = H::new();
    let result = V::Result {
        ok: Some(Box::new(V::U64)),
        err: Some(Box::new(V::String)),
    };
    let params = [opt(V::String), result.clone()];
    let spec = AdapterSpec {
        params: &params,
        results: &[V::U32],
        caller: CallerAbi::Memory,
        callee: CalleeAbi::Lifted,
        callee_post_return: false,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "pick", None);

    let offs = record_offsets(&params);
    let tuple = V::Record(params.to_vec());
    let mut buf = vec![0u8; tuple.size() as usize];
    let (s, sl) = h.put_str("ok!");
    let (e, el) = h.put_str("bad");
    // option<string> = some: disc u8 at 0, payload (ptr, len) at 4
    buf[offs[0] as usize] = 1;
    buf[offs[0] as usize + 4..][..4].copy_from_slice(&s.to_le_bytes());
    buf[offs[0] as usize + 8..][..4].copy_from_slice(&sl.to_le_bytes());
    // result<u64, string> = err: disc at 0, payload at 8
    let r = offs[1] as usize;
    buf[r] = 1;
    buf[r + 8..][..4].copy_from_slice(&e.to_le_bytes());
    buf[r + 12..][..4].copy_from_slice(&el.to_le_bytes());
    let args = h.put(&buf);
    let res = h.put(&[0; 4]);
    h.call(f, &[i(args), i(res)]);
    assert_eq!(h.u32_at(res), sum("ok!") + sum("bad"));

    // ok(0x1_0000_0007): exercises the i64 load of the joined slot.
    let mut buf = vec![0u8; tuple.size() as usize];
    buf[r + 8..][..8].copy_from_slice(&0x1_0000_0007u64.to_le_bytes());
    let args = h.put(&buf);
    h.call(f, &[i(args), i(res)]);
    assert_eq!(h.u32_at(res), 7);
}

#[test]
fn spilled_params() {
    let mut h = H::new();
    let mut params = vec![V::U32; 17];
    params.push(V::String);
    let spec = AdapterSpec {
        params: &params,
        results: &[V::U32],
        caller: CallerAbi::Flat,
        callee: CalleeAbi::Lifted,
        callee_post_return: false,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "many", None);
    let (s, sl) = h.put_str("spill");
    let mut buf: Vec<u8> = (1..=17).flat_map(|x: i32| x.to_le_bytes()).collect();
    buf.extend(s.to_le_bytes());
    buf.extend(sl.to_le_bytes());
    let tuple = h.put(&buf);
    let out = h.call(f, &[i(tuple)]);
    assert_eq!(out[0].unwrap_i32(), (1..=17).sum::<i32>() + sum("spill"));
}

fn check_made_list(h: &mut H, ret: i32, n: usize) {
    let (arr, len) = (h.u32_at(ret), h.u32_at(ret + 4));
    assert_eq!(len as usize, n);
    for k in 0..n {
        let expected: String = std::iter::repeat_n((b'a' + k as u8) as char, k + 1).collect();
        assert_eq!(h.string_at(arr + 8 * k as i32), expected);
    }
}

#[test]
fn list_of_strings_result_flat_abi() {
    let mut h = H::new();
    let spec = AdapterSpec {
        params: &[V::U32],
        results: &[V::List(Box::new(V::String))],
        caller: CallerAbi::Flat,
        callee: CalleeAbi::Lifted,
        callee_post_return: true,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "make_list", Some("reset"));
    let ret = h.put(&[0; 8]);
    h.call(f, &[i(5), i(ret)]);
    check_made_list(&mut h, ret, 5);
}

#[test]
fn list_of_strings_result_memory_abi() {
    let mut h = H::new();
    let spec = AdapterSpec {
        params: &[V::U32],
        results: &[V::List(Box::new(V::String))],
        caller: CallerAbi::Memory,
        callee: CalleeAbi::Lifted,
        callee_post_return: true,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "make_list", Some("reset"));
    let args = h.put(&3i32.to_le_bytes());
    let res = h.put(&[0; 8]);
    h.call(f, &[i(args), i(res)]);
    check_made_list(&mut h, res, 3);
}

#[test]
fn scalars_memory_abi() {
    let mut h = H::new();
    let spec = AdapterSpec {
        params: &[V::U32, V::U32],
        results: &[V::U32],
        caller: CallerAbi::Memory,
        callee: CalleeAbi::Lifted,
        callee_post_return: false,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "add", None);
    let args = h.put(&[40, 0, 0, 0, 2, 0, 0, 0]);
    let res = h.put(&[0; 4]);
    h.call(f, &[i(args), i(res)]);
    assert_eq!(h.u32_at(res), 42);
}

// ---- UTF-16 ----

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

fn echo_spec(caller: CallerAbi, from: StringEncoding, to: StringEncoding) -> AdapterSpec<'static> {
    AdapterSpec {
        params: &[V::String],
        results: &[V::String],
        caller,
        callee: CalleeAbi::Lifted,
        callee_post_return: true,
        caller_encoding: from,
        callee_encoding: to,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    }
}

const SAMPLES: &[&str] = &[
    "",
    "a",
    "héllo",
    "wörld 🌍 ok",
    "日本語テキスト",
    "\u{7FF}\u{800}\u{FFFF}\u{10000}\u{10FFFF}",
];

#[test]
fn utf8_caller_to_utf16_callee_roundtrip() {
    for caller in [CallerAbi::Flat, CallerAbi::Memory] {
        let mut h = H::new();
        let f = h.adapter(
            echo_spec(caller, StringEncoding::Utf8, StringEncoding::Utf16),
            "echo16",
            Some("reset"),
        );
        for s in SAMPLES {
            let (p, n) = h.put_str(s);
            let ret = h.put(&[0; 8]);
            match caller {
                CallerAbi::Flat => h.call(f, &[i(p), i(n), i(ret)]),
                CallerAbi::Memory => {
                    let args: Vec<u8> = [p, n].iter().flat_map(|x| x.to_le_bytes()).collect();
                    let args = h.put(&args);
                    h.call(f, &[i(args), i(ret)])
                }
            };
            // UTF-8 -> UTF-16 (params) and back UTF-16 -> UTF-8 (results).
            assert_eq!(h.string_at(ret), *s, "{caller:?}");
        }
    }
}

#[test]
fn utf16_caller_to_utf8_callee_roundtrip() {
    let mut h = H::new();
    let f = h.adapter(
        echo_spec(CallerAbi::Flat, StringEncoding::Utf16, StringEncoding::Utf8),
        "echo8",
        Some("reset"),
    );
    for s in SAMPLES {
        let data = utf16(s);
        let p = h.put(&data);
        let ret = h.put(&[0; 8]);
        h.call(f, &[i(p), i((data.len() / 2) as i32), i(ret)]);
        let (rp, rn) = (h.u32_at(ret), h.u32_at(ret + 4));
        assert_eq!(rn as usize * 2, data.len(), "length is in code units");
        assert_eq!(h.read(rp, data.len()), data);
    }
}

#[test]
fn utf16_to_utf16_is_a_plain_copy() {
    let mut h = H::new();
    let f = h.adapter(
        echo_spec(
            CallerAbi::Flat,
            StringEncoding::Utf16,
            StringEncoding::Utf16,
        ),
        "echo16",
        Some("reset"),
    );
    let data = utf16("same 🌍 encoding");
    let p = h.put(&data);
    let ret = h.put(&[0; 8]);
    h.call(f, &[i(p), i((data.len() / 2) as i32), i(ret)]);
    let (rp, rn) = (h.u32_at(ret), h.u32_at(ret + 4));
    assert_eq!(h.read(rp, rn as usize * 2), data);
}

#[test]
fn unpaired_surrogates_become_replacement_char() {
    let mut h = H::new();
    let f = h.adapter(
        echo_spec(CallerAbi::Flat, StringEncoding::Utf16, StringEncoding::Utf8),
        "echo8",
        Some("reset"),
    );
    // 'a', lone high surrogate, 'b', lone low surrogate
    let units: [u16; 4] = [0x61, 0xD800, 0x62, 0xDC00];
    let data: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
    let p = h.put(&data);
    let ret = h.put(&[0; 8]);
    h.call(f, &[i(p), i(4), i(ret)]);
    // Results come back UTF-8 -> UTF-16; decode to compare.
    let (rp, rn) = (h.u32_at(ret), h.u32_at(ret + 4));
    let back: Vec<u16> = h
        .read(rp, rn as usize * 2)
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    assert_eq!(String::from_utf16(&back).unwrap(), "a\u{FFFD}b\u{FFFD}");
}

#[test]
fn list_of_strings_transcoded_per_element() {
    let mut h = H::new();
    let spec = AdapterSpec {
        params: &[V::List(Box::new(V::String))],
        results: &[V::U32],
        caller: CallerAbi::Flat,
        callee: CalleeAbi::Lifted,
        callee_post_return: false,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf16,
        resource_types: &[],
        caller_table: 0,
        callee_table: 0,
    };
    let f = h.adapter(spec, "units", None);
    let words = ["héllo", "🌍", "", "abc"];
    let mut arr = Vec::new();
    for w in words {
        let (p, n) = h.put_str(w);
        arr.extend(p.to_le_bytes());
        arr.extend(n.to_le_bytes());
    }
    let list = h.put(&arr);
    let out = h.call(f, &[i(list), i(words.len() as i32)]);
    let units: usize = words.iter().map(|w| w.encode_utf16().count()).sum();
    assert_eq!(out[0].unwrap_i32() as usize, units);
}

#[test]
fn latin1_utf16_is_rejected_clearly() {
    let err = generate(&echo_spec(
        CallerAbi::Flat,
        StringEncoding::Utf8,
        StringEncoding::Latin1Utf16,
    ))
    .unwrap_err()
    .to_string();
    assert!(err.contains("latin1+utf16"), "{err}");
}

// ---- guest -> host ----

/// A guest-side caller calls a "host" function: the host is simulated with
/// its own memory + allocator (another libc instance) and a dispatcher.
struct HostSim {
    store: Store<Vec<String>>,
    guest: Instance,
    host: Instance,
    engine: Engine,
    cursor: u32,
}

impl HostSim {
    fn new() -> Self {
        let mut cfg = wasmtime::Config::new();
        cfg.wasm_multi_memory(true);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, Vec::new());
        let m = Module::new(&engine, wat::parse_str(CALLER_LIBC).unwrap()).unwrap();
        let guest = Instance::new(&mut store, &m, &[]).unwrap();
        let host = Instance::new(&mut store, &m, &[]).unwrap();
        Self {
            store,
            guest,
            host,
            engine,
            cursor: 32 * 1024,
        }
    }

    fn mem(&mut self, i: Instance) -> Memory {
        i.get_memory(&mut self.store, "memory").unwrap()
    }

    fn put(&mut self, bytes: &[u8]) -> i32 {
        let at = self.cursor.next_multiple_of(8);
        let m = self.mem(self.guest);
        m.write(&mut self.store, at as usize, bytes).unwrap();
        self.cursor = at + bytes.len() as u32;
        at as i32
    }

    fn read(&mut self, inst: Instance, addr: i32, len: usize) -> Vec<u8> {
        let m = self.mem(inst);
        let mut v = vec![0; len];
        m.read(&self.store, addr as usize, &mut v).unwrap();
        v
    }

    fn u32_at(&mut self, inst: Instance, addr: i32) -> u32 {
        u32::from_le_bytes(self.read(inst, addr, 4).try_into().unwrap())
    }

    /// `body(store_data, host_memory, args_ptr, results_ptr)`; logging
    /// `"fail"` makes the dispatcher report failure.
    fn adapter(
        &mut self,
        params: &[V],
        results: &[V],
        body: impl Fn(&mut Vec<String>, &mut [u8], usize, usize) + Send + Sync + 'static,
    ) -> Func {
        let spec = AdapterSpec {
            params,
            results,
            caller: CallerAbi::Flat,
            callee: CalleeAbi::Host { func_id: 7 },
            callee_post_return: false,
            caller_encoding: StringEncoding::Utf8,
            callee_encoding: StringEncoding::Utf8,
            resource_types: &[],
            caller_table: 0,
            callee_table: 0,
        };
        let module = generate(&spec).unwrap();
        wasmparser::Validator::new_with_features(crate::web::compile::required_features())
            .validate_all(&module.wasm)
            .unwrap();
        let host_mem = self.mem(self.host);
        let dispatch = Func::wrap(
            &mut self.store,
            move |mut c: wasmtime::Caller<'_, Vec<String>>, id: i32, args: i32, res: i32| {
                assert_eq!(id, 7);
                let (data, log) = host_mem.data_and_store_mut(&mut c);
                body(log, data, args as usize, res as usize);
                // A body that logs "fail" simulates a failed host function.
                i32::from(log.last().is_some_and(|l| l == "fail"))
            },
        );
        let post = Func::wrap(
            &mut self.store,
            |mut c: wasmtime::Caller<'_, Vec<String>>, id: i32| {
                c.data_mut().push(format!("post-return {id}"));
            },
        );
        let imports: Vec<Extern> = module
            .imports
            .iter()
            .map(|k| match k {
                AdapterImport::CallerMemory => self.mem(self.guest).into(),
                AdapterImport::CalleeMemory => self.mem(self.host).into(),
                AdapterImport::CalleeFunc => dispatch.into(),
                AdapterImport::CalleePostReturn => post.into(),
                AdapterImport::CalleeRealloc => self
                    .host
                    .get_func(&mut self.store, "realloc")
                    .unwrap()
                    .into(),
                AdapterImport::CallerRealloc => self
                    .guest
                    .get_func(&mut self.store, "realloc")
                    .unwrap()
                    .into(),
                _ => unreachable!(),
            })
            .collect();
        let m = Module::new(&self.engine, &module.wasm).unwrap();
        Instance::new(&mut self.store, &m, &imports)
            .unwrap()
            .get_func(&mut self.store, ADAPTER_EXPORT)
            .unwrap()
    }
}

fn rd32(mem: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(mem[at..at + 4].try_into().unwrap())
}

fn host_str(mem: &[u8], at: usize) -> String {
    let (p, n) = (rd32(mem, at) as usize, rd32(mem, at + 4) as usize);
    String::from_utf8(mem[p..p + n].to_vec()).unwrap()
}

#[test]
fn guest_calls_host_with_strings() {
    let mut h = HostSim::new();
    // greet: func(name: string, times: option<u32>) -> string
    let f = h.adapter(
        &[V::String, opt(V::U32)],
        &[V::String],
        |log, mem, args, res| {
            let name = host_str(mem, args);
            let times = (mem[args + 8] == 1).then(|| rd32(mem, args + 12));
            let out = format!("hello {name} x{}", times.unwrap_or(1));
            log.push(out.clone());
            // Results live in host memory; place the string at a fixed spot.
            let at = 60_000;
            mem[at..at + out.len()].copy_from_slice(out.as_bytes());
            mem[res..res + 4].copy_from_slice(&(at as u32).to_le_bytes());
            mem[res + 4..res + 8].copy_from_slice(&(out.len() as u32).to_le_bytes());
        },
    );
    let name = h.put("wörld".as_bytes());
    let ret = h.put(&[0; 8]);
    let args = [i(name), i(6), i(1), i(3), i(ret)];
    f.call(&mut h.store, &args, &mut []).unwrap();

    let (p, n) = (h.u32_at(h.guest, ret), h.u32_at(h.guest, ret + 4));
    let s = String::from_utf8(h.read(h.guest, p as i32, n as usize)).unwrap();
    assert_eq!(s, "hello wörld x3");
    assert_eq!(
        h.store.data(),
        &["hello wörld x3".to_string(), "post-return 7".into()]
    );
}

#[test]
fn guest_calls_host_with_variants_and_lists() {
    let mut h = HostSim::new();
    let result = V::Result {
        ok: Some(Box::new(V::U64)),
        err: Some(Box::new(V::String)),
    };
    // tally: func(r: result<u64, string>, xs: list<string>) -> u32
    let f = h.adapter(
        &[result.clone(), V::List(Box::new(V::String))],
        &[V::U32],
        |_, mem, args, res| {
            let offs = record_offsets(&[
                V::Result {
                    ok: Some(Box::new(V::U64)),
                    err: Some(Box::new(V::String)),
                },
                V::List(Box::new(V::String)),
            ]);
            let r = args + offs[0] as usize;
            let mut total = match mem[r] {
                0 => u64::from_le_bytes(mem[r + 8..r + 16].try_into().unwrap()) as u32,
                _ => host_str(mem, r + 8).len() as u32 * 100,
            };
            let l = args + offs[1] as usize;
            let (lp, ln) = (rd32(mem, l) as usize, rd32(mem, l + 4) as usize);
            for k in 0..ln {
                total += host_str(mem, lp + 8 * k).len() as u32;
            }
            mem[res..res + 4].copy_from_slice(&total.to_le_bytes());
        },
    );

    let a = h.put(b"ab");
    let b = h.put(b"cde");
    let mut arr = Vec::new();
    for (p, n) in [(a, 2), (b, 3)] {
        arr.extend((p as u32).to_le_bytes());
        arr.extend((n as u32).to_le_bytes());
    }
    let list = h.put(&arr);
    let err = h.put(b"oops");
    let mut out = [Val::I32(0)];
    // err("oops"): the pointer travels in the joined i64 slot.
    f.call(
        &mut h.store,
        &[i(1), Val::I64(err as i64), i(4), i(list), i(2)],
        &mut out,
    )
    .unwrap();
    assert_eq!(out[0].unwrap_i32(), 400 + 5);
    // ok(37)
    f.call(
        &mut h.store,
        &[i(0), Val::I64(37), i(0), i(list), i(2)],
        &mut out,
    )
    .unwrap();
    assert_eq!(out[0].unwrap_i32(), 37 + 5);
}

// ---- resources ----

/// Fake resource runtime: each import logs its call and returns a marker.
fn resource_rt(h: &mut H, log: std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let l = log.clone();
    let transfer = Func::wrap(
        &mut h.store,
        move |from: i32, to: i32, ty: i32, v: i32| -> i32 {
            l.lock()
                .unwrap()
                .push(format!("transfer {from}->{to} ty{ty} h{v}"));
            v + 100
        },
    );
    let l = log.clone();
    let borrow = Func::wrap(
        &mut h.store,
        move |from: i32, to: i32, ty: i32, v: i32| -> i32 {
            l.lock()
                .unwrap()
                .push(format!("borrow {from}->{to} ty{ty} h{v}"));
            v + 200
        },
    );
    let l = log.clone();
    let enter = Func::wrap(&mut h.store, move || l.lock().unwrap().push("enter".into()));
    let l = log;
    let exit = Func::wrap(&mut h.store, move || l.lock().unwrap().push("exit".into()));
    h.rt.insert(AdapterImport::ResourceTransfer, transfer);
    h.rt.insert(AdapterImport::ResourceBorrow, borrow);
    h.rt.insert(AdapterImport::CallEnter, enter);
    h.rt.insert(AdapterImport::CallExit, exit);
}

#[test]
fn own_and_borrow_handles_are_rewritten() {
    let mut h = H::new();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    resource_rt(&mut h, log.clone());
    // res3: func(a: own<r>, b: borrow<r>) -> own<r>; callee returns a + b.
    let spec = AdapterSpec {
        params: &[V::Own(0), V::Borrow(0)],
        results: &[V::Own(0)],
        caller: CallerAbi::Flat,
        callee: CalleeAbi::Lifted,
        callee_post_return: false,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[9],
        caller_table: 1,
        callee_table: 2,
    };
    let f = h.adapter(spec, "res3", None);
    let out = h.call(f, &[i(1), i(2)]);
    // (1+100) + (2+200) = 303, then moved back: +100
    assert_eq!(out[0].unwrap_i32(), 403);
    assert_eq!(
        *log.lock().unwrap(),
        [
            "enter",
            "transfer 1->2 ty9 h1",
            "borrow 1->2 ty9 h2",
            "transfer 2->1 ty9 h303",
            "exit"
        ]
    );
}

#[test]
fn handles_inside_variants() {
    let mut h = H::new();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    resource_rt(&mut h, log.clone());
    // func(a: option<own<r>>) -> u32 ; flat (disc, h): callee "add" returns disc + h
    let spec = AdapterSpec {
        params: &[opt(V::Own(0))],
        results: &[V::U32],
        caller: CallerAbi::Flat,
        callee: CalleeAbi::Lifted,
        callee_post_return: false,
        caller_encoding: StringEncoding::Utf8,
        callee_encoding: StringEncoding::Utf8,
        resource_types: &[4],
        caller_table: 1,
        callee_table: 2,
    };
    let f = h.adapter(spec, "add", None);
    assert_eq!(h.call(f, &[i(1), i(5)])[0].unwrap_i32(), 1 + 105);
    assert_eq!(
        h.call(f, &[i(0), i(5)])[0].unwrap_i32(),
        5,
        "none: no transfer"
    );
    assert_eq!(*log.lock().unwrap(), ["transfer 1->2 ty4 h5"]);
}

#[test]
fn failed_host_call_traps_before_results() {
    let mut h = HostSim::new();
    let f = h.adapter(&[V::U32], &[V::String], |log, _, _, _| {
        log.push("fail".into());
    });
    let retptr = h.put(&[0; 8]);
    let err = f
        .call(&mut h.store, &[Val::I32(1), Val::I32(retptr)], &mut [])
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("unreachable"),
        "expected a trap: {err:?}"
    );
    // No post-return: the results were never produced.
    assert_eq!(h.store.data(), &["fail"]);
}
