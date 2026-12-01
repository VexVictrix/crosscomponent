//! The funcref table trick (`docs/DESIGN.md` §5.2).
//!
//! On wasm32 a Rust function pointer is an index into the module's indirect
//! function table. Putting a foreign funcref (e.g. a generated adapter) into
//! our own table lets Rust call it as a plain `extern "C" fn`, which compiles
//! to `call_indirect`: wasm → wasm, no JS. Reading our own thunks out of the
//! table goes the other way and gives funcrefs to pass as guest imports.
//!
//! Requires `-C link-arg=--growable-table` (see `.cargo/config.toml`).

use js_sys::WebAssembly;
use wasm_bindgen::{JsCast, JsValue};

/// The host module's own `__indirect_function_table`.
pub struct HostTable {
    table: WebAssembly::Table,
    free: Vec<u32>,
}

impl HostTable {
    pub fn new() -> Self {
        Self {
            table: wasm_bindgen::function_table().unchecked_into(),
            free: Vec::new(),
        }
    }

    /// Insert a wasm funcref and return its table index. The caller must
    /// transmute the index to an `extern "C" fn` whose signature *exactly*
    /// matches the function's core type, or `call_indirect` traps.
    pub fn insert(&mut self, func: &JsValue) -> Result<u32, JsValue> {
        let idx = match self.free.pop() {
            Some(i) => i,
            None => self.table.grow(1)?,
        };
        self.table.set(idx, func.unchecked_ref())?;
        Ok(idx)
    }

    /// Free a slot. Its index must not be called again.
    pub fn remove(&mut self, idx: u32) {
        // Leave the stale funcref in place: setting null would need a
        // `Table.set(idx, null)` overload. Reusing the slot overwrites it.
        self.free.push(idx);
    }

    /// Get the funcref behind a host function pointer, to pass as an import.
    pub fn funcref_of(&self, fn_ptr: usize) -> Result<JsValue, JsValue> {
        self.table.get(fn_ptr as u32).map(Into::into)
    }
}

impl Default for HostTable {
    fn default() -> Self {
        Self::new()
    }
}

/// The host's linear memory, imported by host↔guest adapters as one of their
/// memories.
pub fn host_memory() -> WebAssembly::Memory {
    wasm_bindgen::memory().unchecked_into()
}
