//! WASI preview 2 for the native backend: wasmtime-wasi, behind the same
//! `WasiCtx` / `WasiView` / `add_to_linker` API as the browser backend.
//!
//! Unlike the browser, wasmtime-wasi implements all of preview 2
//! (filesystem, sockets, ...), though a default `WasiCtx` grants no
//! directories or network access.

use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
use wasmtime_wasi::{ResourceTable, WasiCtxBuilder, WasiCtxView};

use super::{Data, Linker, from_wasmtime};
use crate::shared::error::Result;

/// Per-store WASI state. Put one in your store data and implement
/// [`WasiView`].
#[derive(Default)]
pub struct WasiCtx {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Not used natively (wasmtime-wasi reports no initial directory).
    pub cwd: Option<String>,
    capture: Option<MemoryOutputPipe>,
    stdin: Vec<u8>,
    /// Built from the fields above on first use.
    built: Option<wasmtime_wasi::WasiCtx>,
    table: ResourceTable,
    #[cfg(feature = "wasi-http")]
    http: wasmtime_wasi_http::WasiHttpCtx,
}

impl WasiCtx {
    pub fn new() -> Self {
        Self::default()
    }

    /// Capture stdout and stderr instead of inheriting the process's.
    pub fn capturing() -> Self {
        Self {
            capture: Some(MemoryOutputPipe::new(16 << 20)),
            ..Self::default()
        }
    }

    /// Captured output so far, as text.
    pub fn captured(&self) -> String {
        self.capture
            .as_ref()
            .map(|p| String::from_utf8_lossy(&p.contents()).into_owned())
            .unwrap_or_default()
    }

    /// Bytes the guest reads from stdin (then end of input). Set this before
    /// the guest first uses WASI.
    pub fn set_stdin(&mut self, bytes: impl Into<Vec<u8>>) {
        self.stdin = bytes.into();
        self.built = None;
    }

    fn view(&mut self) -> WasiCtxView<'_> {
        if self.built.is_none() {
            let mut b = WasiCtxBuilder::new();
            b.args(&self.args);
            b.stdin(MemoryInputPipe::new(self.stdin.clone()));
            for (k, v) in &self.env {
                b.env(k, v);
            }
            match &self.capture {
                Some(p) => {
                    b.stdout(p.clone()).stderr(p.clone());
                }
                None => {
                    b.inherit_stdout().inherit_stderr();
                }
            }
            self.built = Some(b.build());
        }
        WasiCtxView {
            ctx: self.built.as_mut().unwrap(),
            table: &mut self.table,
        }
    }
}

/// Gives the WASI host access to the store's [`WasiCtx`].
pub trait WasiView {
    fn wasi(&mut self) -> &mut WasiCtx;
}

impl WasiView for WasiCtx {
    fn wasi(&mut self) -> &mut WasiCtx {
        self
    }
}

impl<T: WasiView + Send + 'static> wasmtime_wasi::WasiView for Data<T> {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        self.user.wasi().view()
    }
}

/// Define WASI preview 2 on `linker` (wasmtime-wasi's async
/// implementation, so guests are entered with `call_async`).
pub fn add_to_linker<T: WasiView + Send + 'static>(linker: &mut Linker<T>) -> Result<()> {
    wasmtime_wasi::p2::add_to_linker_async(&mut linker.inner).map_err(from_wasmtime)
}

/// `wasi:http/outgoing-handler` (feature `wasi-http`), on wasmtime-wasi-http.
#[cfg(feature = "wasi-http")]
pub mod http {
    use wasmtime_wasi_http::WasiHttpCtxView;

    use super::{Data, Linker, WasiView, from_wasmtime};
    use crate::shared::error::Result;

    impl<T: WasiView + Send + 'static> wasmtime_wasi_http::WasiHttpView for Data<T> {
        fn http(&mut self) -> WasiHttpCtxView<'_> {
            let w = self.user.wasi();
            WasiHttpCtxView {
                hooks: wasmtime_wasi_http::default_hooks(),
                table: &mut w.table,
                ctx: &mut w.http,
            }
        }
    }

    /// Define `wasi:http/types` and `wasi:http/outgoing-handler` on
    /// `linker`. Call [`super::add_to_linker`] too: HTTP bodies are
    /// `wasi:io` streams.
    pub fn add_to_linker<T: WasiView + Send + 'static>(linker: &mut Linker<T>) -> Result<()> {
        wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker.inner)
            .map_err(from_wasmtime)
    }
}
