//! Tiny forwarding shims that bind constant arguments to a host function.
//!
//! The canon built-ins (`resource.new` etc.) are per resource type and per
//! component instance, but the host implements each one as a single
//! `extern "C"` function. A shim exports `f(params...)` that calls
//! `rt.f(consts..., params...)`, all in wasm. Shims are cached by their bytes.

use wasm_encoder::{
    CodeSection, EntityType, ExportKind, ExportSection, Function, FunctionSection, ImportSection,
    Instruction as I, Module, TypeSection,
};

use crate::shared::abi::CoreType;

pub const SHIM_IMPORT: (&str, &str) = ("rt", "f");
pub const SHIM_EXPORT: &str = "f";

fn wt(t: CoreType) -> wasm_encoder::ValType {
    match t {
        CoreType::I32 => wasm_encoder::ValType::I32,
        CoreType::I64 => wasm_encoder::ValType::I64,
        CoreType::F32 => wasm_encoder::ValType::F32,
        CoreType::F64 => wasm_encoder::ValType::F64,
    }
}

pub fn const_shim(consts: &[i32], params: &[CoreType], results: &[CoreType]) -> Vec<u8> {
    let mut module = Module::new();
    let mut types = TypeSection::new();
    let inner: Vec<_> = std::iter::repeat_n(wasm_encoder::ValType::I32, consts.len())
        .chain(params.iter().map(|&t| wt(t)))
        .collect();
    types.ty().function(inner, results.iter().map(|&t| wt(t)));
    types.ty().function(
        params.iter().map(|&t| wt(t)),
        results.iter().map(|&t| wt(t)),
    );
    module.section(&types);
    let mut imports = ImportSection::new();
    imports.import(SHIM_IMPORT.0, SHIM_IMPORT.1, EntityType::Function(0));
    module.section(&imports);
    let mut funcs = FunctionSection::new();
    funcs.function(1);
    module.section(&funcs);
    let mut exports = ExportSection::new();
    exports.export(SHIM_EXPORT, ExportKind::Func, 1);
    module.section(&exports);
    let mut f = Function::new([]);
    for &c in consts {
        f.instruction(&I::I32Const(c));
    }
    for i in 0..params.len() as u32 {
        f.instruction(&I::LocalGet(i));
    }
    f.instruction(&I::Call(0));
    f.instruction(&I::End);
    let mut code = CodeSection::new();
    code.function(&f);
    module.section(&code);
    module.finish()
}

/// A function with the given signature that calls `rt.f(id)` and then
/// traps. Used for imports that are stubbed out.
pub fn trap_shim(id: i32, params: &[CoreType], results: &[CoreType]) -> Vec<u8> {
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([wasm_encoder::ValType::I32], []);
    types.ty().function(
        params.iter().map(|&t| wt(t)),
        results.iter().map(|&t| wt(t)),
    );
    module.section(&types);
    let mut imports = ImportSection::new();
    imports.import(SHIM_IMPORT.0, SHIM_IMPORT.1, EntityType::Function(0));
    module.section(&imports);
    let mut funcs = FunctionSection::new();
    funcs.function(1);
    module.section(&funcs);
    let mut exports = ExportSection::new();
    exports.export(SHIM_EXPORT, ExportKind::Func, 1);
    module.section(&exports);
    let mut f = Function::new([]);
    f.instruction(&I::I32Const(id));
    f.instruction(&I::Call(0));
    f.instruction(&I::Unreachable);
    f.instruction(&I::End);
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
        let w = const_shim(&[3, 7], &[CoreType::I32], &[CoreType::I32]);
        wasmparser::Validator::new().validate_all(&w).unwrap();
        let w = trap_shim(1, &[CoreType::I64, CoreType::I32], &[CoreType::F64]);
        wasmparser::Validator::new().validate_all(&w).unwrap();
    }
}
