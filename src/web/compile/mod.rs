//! Target-independent compilation: component → [`decompose::LinkPlan`], and
//! the FACT-style adapter compiler that writes the glue between instances as
//! core wasm.

pub mod decompose;
pub mod fact;
pub mod reexport;

/// The wasm features we validate generated modules against and require from
/// the browser.
pub fn required_features() -> wasmparser::WasmFeatures {
    use wasmparser::WasmFeatures as F;
    F::MULTI_MEMORY | F::BULK_MEMORY | F::REFERENCE_TYPES | F::MUTABLE_GLOBAL | F::SIGN_EXTENSION
}
