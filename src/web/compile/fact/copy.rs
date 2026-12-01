//! Multi-memory copy helpers: tiny modules that import two linear memories
//! and export `copy(dst, src, len)` = `memory.copy $dst $src`.
//!
//! Stream transfers between components (§7.3) and the bulk-list fast path use
//! them. The fused adapters emit the same instruction inline.

use wasm_encoder::{
    CodeSection, EntityType, ExportKind, ExportSection, Function, FunctionSection, ImportSection,
    Instruction, MemoryType, Module, TypeSection, ValType,
};

/// Import module/field names for the two memories.
pub const DST_MEMORY: (&str, &str) = ("dst", "memory");
pub const SRC_MEMORY: (&str, &str) = ("src", "memory");
pub const COPY_EXPORT: &str = "copy";

fn memory_import() -> EntityType {
    EntityType::Memory(MemoryType {
        minimum: 0,
        maximum: None,
        memory64: false,
        shared: false,
        page_size_log2: None,
    })
}

/// Build a module that exports `copy(dst: i32, src: i32, len: i32)`, copying
/// `len` bytes from memory `src` at `src` to memory `dst` at `dst`. Traps on
/// out-of-bounds, like `memory.copy`.
pub fn copy_helper_module() -> Vec<u8> {
    let mut module = Module::new();

    let mut types = TypeSection::new();
    types
        .ty()
        .function([ValType::I32, ValType::I32, ValType::I32], []);
    module.section(&types);

    let mut imports = ImportSection::new();
    imports.import(DST_MEMORY.0, DST_MEMORY.1, memory_import()); // memory 0
    imports.import(SRC_MEMORY.0, SRC_MEMORY.1, memory_import()); // memory 1
    module.section(&imports);

    let mut funcs = FunctionSection::new();
    funcs.function(0);
    module.section(&funcs);

    let mut exports = ExportSection::new();
    exports.export(COPY_EXPORT, ExportKind::Func, 0);
    module.section(&exports);

    let mut code = CodeSection::new();
    let mut f = Function::new([]);
    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::LocalGet(1));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::MemoryCopy {
        dst_mem: 0,
        src_mem: 1,
    });
    f.instruction(&Instruction::End);
    code.function(&f);
    module.section(&code);

    module.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_with_multi_memory() {
        let bytes = copy_helper_module();
        wasmparser::Validator::new_with_features(crate::web::compile::required_features())
            .validate_all(&bytes)
            .expect("copy helper must validate");
    }

    #[test]
    fn rejected_without_multi_memory() {
        let bytes = copy_helper_module();
        let features =
            crate::web::compile::required_features() - wasmparser::WasmFeatures::MULTI_MEMORY;
        assert!(
            wasmparser::Validator::new_with_features(features)
                .validate_all(&bytes)
                .is_err()
        );
    }

    /// Run the helper on a real engine (wasmtime, natively) to check that
    /// bytes really move between two separate memories.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn copies_between_memories() {
        use wasmtime::{Config, Engine, Instance, Memory, MemoryType, Module, Store};

        let mut cfg = Config::new();
        cfg.wasm_multi_memory(true);
        let engine = Engine::new(&cfg).unwrap();
        let module = Module::new(&engine, copy_helper_module()).unwrap();
        let mut store = Store::new(&engine, ());
        let dst = Memory::new(&mut store, MemoryType::new(1, None).unwrap()).unwrap();
        let src = Memory::new(&mut store, MemoryType::new(1, None).unwrap()).unwrap();
        src.write(&mut store, 100, b"hello, component").unwrap();

        let inst = Instance::new(&mut store, &module, &[dst.into(), src.into()]).unwrap();
        let copy = inst
            .get_typed_func::<(i32, i32, i32), ()>(&mut store, COPY_EXPORT)
            .unwrap();
        copy.call(&mut store, (8, 100, 16)).unwrap();

        let mut out = [0u8; 16];
        dst.read(&store, 8, &mut out).unwrap();
        assert_eq!(&out, b"hello, component");
    }
}
