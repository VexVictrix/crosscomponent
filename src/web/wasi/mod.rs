//! WASI preview 2 for the browser: the small part that's useful, plus stubs.
//!
//! `add_to_linker` (wasm32 only) defines:
//! - `wasi:cli/{environment, exit, stdin, stdout, stderr, terminal-*}`
//! - `wasi:io/{error, poll, streams}` (output streams write to the browser
//!   console, line-buffered, or into a capture buffer)
//! - `wasi:clocks/{monotonic-clock, wall-clock}`
//! - `wasi:random/{random, insecure, insecure-seed}`
//! - `wasi:filesystem/preopens` (no directories)
//!
//! Every other `wasi:*` function becomes a stub that logs its name and traps
//! if it's called (see [`crate::Linker::allow_wasi_stubs`]). The definitions
//! use version [`WASI_P2_VERSION`], so they satisfy imports of any `0.2.x`
//! up to it.

#[cfg(target_arch = "wasm32")]
mod host;
#[cfg(all(target_arch = "wasm32", feature = "wasi-http"))]
pub mod http;
// Compiled natively only for its layout tests.
#[cfg(all(feature = "wasi-http", any(target_arch = "wasm32", test)))]
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod http_types;

#[cfg(target_arch = "wasm32")]
pub use host::{
    Descriptor, DirectoryEntryStream, InputStream, IoError, OutputStream, Pollable, StreamError,
    TerminalInput, TerminalOutput, WasiCtx, WasiView, add_to_linker,
};

/// The version WASI interfaces are defined at. Semver matching lets a
/// `0.2.N` provider satisfy imports of `0.2.0` through `0.2.N`, so a high
/// patch number covers every 0.2 toolchain.
pub const WASI_P2_VERSION: &str = "0.2.99";

/// `wasi:<pkg>/<iface>@WASI_P2_VERSION`
pub fn iface(pkg_iface: &str) -> String {
    format!("wasi:{pkg_iface}@{WASI_P2_VERSION}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::wit::InterfaceName;

    #[test]
    fn version_covers_common_imports() {
        let have = InterfaceName::parse(&iface("cli/stdout")).unwrap();
        for v in ["0.2.0", "0.2.3", "0.2.6"] {
            let want = InterfaceName::parse(&format!("wasi:cli/stdout@{v}")).unwrap();
            assert!(have.satisfies(&want), "{v}");
        }
    }
}
