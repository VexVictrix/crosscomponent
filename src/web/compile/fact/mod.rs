//! FACT: a fused adapter compiler for the browser.
//!
//! For each import→export edge we either link directly (no adapter at all) or
//! generate a core wasm adapter. The adapter imports both linear memories
//! (multi-memory) and moves arguments and results with `memory.copy`, so no
//! JS runs during a call. See `docs/DESIGN.md` §5.

pub mod adapt;
pub mod adapter;
pub mod copy;
pub mod shim;

use crate::shared::abi::{Direction, FlatSignature, ValType, flatten_func};

/// How a single import is satisfied by an export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkStrategy {
    /// The importer's core import gets the exporter's core funcref directly.
    /// Scalars only, no post-return. This is the fastest path: no adapter.
    Direct,
    /// A generated adapter function sits between the two instances.
    Fused(FusedReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FusedReason {
    /// Strings, lists, or resources need copying or handle transfer.
    Memory,
    /// The flat signature spilled into memory (more than 16 params or more than 1 result).
    Indirect,
    /// The callee has a post-return function.
    PostReturn,
    /// Async calling conventions differ, or the callee is async.
    Async,
}

/// Facts about the callee export that affect strategy.
#[derive(Clone, Copy, Debug, Default)]
pub struct CalleeOptions {
    pub has_post_return: bool,
    pub is_async: bool,
}

pub fn choose_strategy(
    params: &[ValType],
    results: &[ValType],
    callee: CalleeOptions,
) -> LinkStrategy {
    if callee.is_async {
        return LinkStrategy::Fused(FusedReason::Async);
    }
    if params.iter().chain(results).any(ValType::needs_memory) {
        return LinkStrategy::Fused(FusedReason::Memory);
    }
    let FlatSignature {
        params_indirect,
        results_indirect,
        ..
    } = flatten_func(params, results, Direction::Lift);
    if params_indirect || results_indirect {
        return LinkStrategy::Fused(FusedReason::Indirect);
    }
    if callee.has_post_return {
        return LinkStrategy::Fused(FusedReason::PostReturn);
    }
    LinkStrategy::Direct
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalars_link_directly() {
        let s = choose_strategy(
            &[ValType::U32, ValType::F64],
            &[ValType::S64],
            Default::default(),
        );
        assert_eq!(s, LinkStrategy::Direct);
    }

    #[test]
    fn strings_need_adapter() {
        let s = choose_strategy(&[ValType::String], &[], Default::default());
        assert_eq!(s, LinkStrategy::Fused(FusedReason::Memory));
    }

    #[test]
    fn multi_scalar_results_spill() {
        let s = choose_strategy(
            &[],
            &[ValType::Tuple(vec![ValType::U32; 2])],
            Default::default(),
        );
        assert_eq!(s, LinkStrategy::Fused(FusedReason::Indirect));
    }
}

/// String transcoders for wasmtime's fused adapters (`transcoders.wat`):
/// imports memories `t.from` and `t.to`; exports `copy8`, `copy16`,
/// `utf8-to-utf16` and `utf16-to-utf8`.
pub const TRANSCODERS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/transcoders.wasm"));

#[cfg(all(test, not(target_arch = "wasm32")))]
mod transcoder_tests {
    use wasmtime::{Engine, Instance, Memory, MemoryType, Module, Store, TypedFunc};

    struct T {
        store: Store<()>,
        inst: Instance,
        from: Memory,
        to: Memory,
    }

    fn setup() -> T {
        let mut cfg = wasmtime::Config::new();
        cfg.wasm_multi_memory(true);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, ());
        let from = Memory::new(&mut store, MemoryType::new(1, None).unwrap()).unwrap();
        let to = Memory::new(&mut store, MemoryType::new(1, None).unwrap()).unwrap();
        let m = Module::new(&engine, super::TRANSCODERS).unwrap();
        let inst = Instance::new(&mut store, &m, &[from.into(), to.into()]).unwrap();
        T {
            store,
            inst,
            from,
            to,
        }
    }

    impl T {
        fn f<P: wasmtime::WasmParams, R: wasmtime::WasmResults>(
            &mut self,
            n: &str,
        ) -> TypedFunc<P, R> {
            self.inst.get_typed_func(&mut self.store, n).unwrap()
        }
    }

    #[test]
    fn utf8_to_utf16() {
        let mut t = setup();
        let s = "héllo 😀 ok";
        t.from.write(&mut t.store, 16, s.as_bytes()).unwrap();
        let f = t.f::<(i32, i32, i32), i32>("utf8-to-utf16");
        let n = f.call(&mut t.store, (16, s.len() as i32, 64)).unwrap();
        let want: Vec<u16> = s.encode_utf16().collect();
        assert_eq!(n as usize, want.len());
        let mut got = vec![0u8; want.len() * 2];
        t.to.read(&t.store, 64, &mut got).unwrap();
        let got: Vec<u16> = got
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(got, want);
        // Invalid UTF-8 (a lone continuation byte, a truncated sequence) traps.
        for bad in [&[0x41, 0x80][..], &[0xE2, 0x82]] {
            t.from.write(&mut t.store, 16, bad).unwrap();
            assert!(f.call(&mut t.store, (16, bad.len() as i32, 64)).is_err());
        }
    }

    #[test]
    fn utf16_to_utf8() {
        let mut t = setup();
        let s = "aé€😀z";
        let units: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let n = s.encode_utf16().count() as i32;
        t.from.write(&mut t.store, 16, &units).unwrap();
        let f = t.f::<(i32, i32, i32, i32, i32), (i32, i32)>("utf16-to-utf8");
        // Enough room: everything.
        let (read, written) = f.call(&mut t.store, (16, n, 64, 100, 0)).unwrap();
        assert_eq!((read, written as usize), (n, s.len()));
        let mut got = vec![0u8; s.len()];
        t.to.read(&t.store, 64, &mut got).unwrap();
        assert_eq!(std::str::from_utf8(&got).unwrap(), s);
        // First pass stops at the first non-ASCII character.
        assert_eq!(f.call(&mut t.store, (16, n, 64, 100, 1)).unwrap(), (1, 1));
        // Too little room: stops before a character that doesn't fit.
        assert_eq!(f.call(&mut t.store, (16, n, 64, 4, 0)).unwrap(), (2, 3));
        // A lone surrogate traps.
        t.from
            .write(&mut t.store, 16, &0xDC00u16.to_le_bytes())
            .unwrap();
        assert!(f.call(&mut t.store, (16, 1, 64, 100, 0)).is_err());
    }

    #[test]
    fn copies() {
        let mut t = setup();
        t.from.write(&mut t.store, 8, b"abcdefgh").unwrap();
        t.f::<(i32, i32, i32), ()>("copy8")
            .call(&mut t.store, (8, 3, 100))
            .unwrap();
        t.f::<(i32, i32, i32), ()>("copy16")
            .call(&mut t.store, (8, 3, 200))
            .unwrap();
        let mut a = [0u8; 3];
        let mut b = [0u8; 6];
        t.to.read(&t.store, 100, &mut a).unwrap();
        t.to.read(&t.store, 200, &mut b).unwrap();
        assert_eq!((&a, &b), (b"abc", b"abcdef"));
    }
}
