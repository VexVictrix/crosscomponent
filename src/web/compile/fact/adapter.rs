//! First concrete fused adapter: a `func(s: string) -> u32` call where the
//! caller and callee have separate linear memories.
//!
//! ```text
//! ;; memory 0 = caller, memory 1 = callee
//! dst = callee.realloc(0, 0, 1, len)
//! memory.copy 1 0 (dst, ptr, len)
//! return callee.func(dst, len)
//! ```
//!
//! Phase 2 generalises this into a type-driven generator. For now it is the
//! spike's proof of the copy path.

use wasm_encoder::{
    CodeSection, EntityType, ExportKind, ExportSection, Function, FunctionSection, ImportSection,
    Instruction, MemoryType, Module, TypeSection, ValType,
};

pub const CALLER: &str = "caller";
pub const CALLEE: &str = "callee";
pub const MEMORY: &str = "memory";
pub const REALLOC: &str = "realloc";
pub const FUNC: &str = "func";
pub const EXPORT: &str = "adapter";

fn mem() -> EntityType {
    EntityType::Memory(MemoryType {
        minimum: 0,
        maximum: None,
        memory64: false,
        shared: false,
        page_size_log2: None,
    })
}

/// Imports: `caller.memory`, `callee.memory`,
/// `callee.realloc: (i32,i32,i32,i32)->i32`, `callee.func: (i32,i32)->i32`.
/// Exports `adapter: (ptr: i32, len: i32) -> i32`.
pub fn string_param_adapter() -> Vec<u8> {
    use ValType::I32;
    let mut module = Module::new();

    let mut types = TypeSection::new();
    types.ty().function([I32, I32, I32, I32], [I32]); // 0: realloc
    types.ty().function([I32, I32], [I32]); // 1: func / adapter
    module.section(&types);

    let mut imports = ImportSection::new();
    imports.import(CALLER, MEMORY, mem()); // memory 0
    imports.import(CALLEE, MEMORY, mem()); // memory 1
    imports.import(CALLEE, REALLOC, EntityType::Function(0)); // func 0
    imports.import(CALLEE, FUNC, EntityType::Function(1)); // func 1
    module.section(&imports);

    let mut funcs = FunctionSection::new();
    funcs.function(1); // func 2: adapter
    module.section(&funcs);

    let mut exports = ExportSection::new();
    exports.export(EXPORT, ExportKind::Func, 2);
    module.section(&exports);

    // params: 0 = ptr, 1 = len; local 2 = dst
    let mut f = Function::new([(1, I32)]);
    for ins in [
        Instruction::I32Const(0),
        Instruction::I32Const(0),
        Instruction::I32Const(1),
        Instruction::LocalGet(1),
        Instruction::Call(0),
        Instruction::LocalTee(2),
        Instruction::LocalGet(0),
        Instruction::LocalGet(1),
        Instruction::MemoryCopy {
            dst_mem: 1,
            src_mem: 0,
        },
        Instruction::LocalGet(2),
        Instruction::LocalGet(1),
        Instruction::Call(1),
        Instruction::End,
    ] {
        f.instruction(&ins);
    }
    let mut code = CodeSection::new();
    code.function(&f);
    module.section(&code);

    module.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates() {
        wasmparser::Validator::new_with_features(crate::web::compile::required_features())
            .validate_all(&string_param_adapter())
            .unwrap();
    }

    /// Caller memory → adapter → callee, run natively on wasmtime.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn copies_and_calls() {
        use wasmtime::*;

        let mut cfg = Config::new();
        cfg.wasm_multi_memory(true);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, -1i32);

        let wasm =
            wat::parse_str(include_str!("../../../../tests/fixtures/sum_bytes.wat")).unwrap();
        let callee_mod = Module::new(&engine, wasm).unwrap();
        let observe = Func::wrap(&mut store, |mut c: Caller<'_, i32>, len: i32| {
            *c.data_mut() = len
        });
        let callee = Instance::new(&mut store, &callee_mod, &[observe.into()]).unwrap();

        let caller_mem = Memory::new(&mut store, MemoryType::new(1, None).unwrap()).unwrap();
        let s = b"hello, component";
        caller_mem.write(&mut store, 64, s).unwrap();

        let adapter_mod = Module::new(&engine, string_param_adapter()).unwrap();
        let callee_mem = callee.get_memory(&mut store, "memory").unwrap();
        let realloc = callee.get_func(&mut store, "realloc").unwrap();
        let func = callee.get_func(&mut store, "sum_bytes").unwrap();
        let adapter = Instance::new(
            &mut store,
            &adapter_mod,
            &[
                caller_mem.into(),
                callee_mem.into(),
                realloc.into(),
                func.into(),
            ],
        )
        .unwrap();
        let f = adapter
            .get_typed_func::<(i32, i32), i32>(&mut store, EXPORT)
            .unwrap();
        let sum = f.call(&mut store, (64, s.len() as i32)).unwrap();

        assert_eq!(sum, s.iter().map(|&b| b as i32).sum::<i32>());
        assert_eq!(*store.data(), s.len() as i32);
    }
}
