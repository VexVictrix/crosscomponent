//! The browser WASI p2 host.

use crate::shared::abi::ValType;
use crate::shared::error::Result;
use crate::shared::typed::ComponentType;
use crate::web::runtime::host_abi::{Lower, LowerCx};
use crate::web::runtime::{ANY_RESOURCE_TYPE, Borrow, Linker, Resource};

use super::iface;

/// Per-store WASI state. Put one in your store data and implement
/// [`WasiView`].
#[derive(Default)]
pub struct WasiCtx {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<String>,
    /// When set, stdout and stderr bytes are appended here instead of being
    /// written to the console. Useful in tests.
    pub capture: Option<Vec<u8>>,
    line: [Vec<u8>; 2],
    errors: Vec<Option<String>>,
}

impl WasiCtx {
    pub fn new() -> Self {
        Self::default()
    }

    /// Capture stdout/stderr instead of logging them.
    pub fn capturing() -> Self {
        Self {
            capture: Some(Vec::new()),
            ..Self::default()
        }
    }

    /// Captured output so far, as text.
    pub fn captured(&self) -> String {
        String::from_utf8_lossy(self.capture.as_deref().unwrap_or_default()).into_owned()
    }

    fn write(&mut self, stream: u32, bytes: &[u8]) {
        if let Some(c) = &mut self.capture {
            c.extend_from_slice(bytes);
            return;
        }
        let i = (stream == STDERR) as usize;
        self.line[i].extend_from_slice(bytes);
        while let Some(nl) = self.line[i].iter().position(|&b| b == b'\n') {
            let rest = self.line[i].split_off(nl + 1);
            let line = std::mem::replace(&mut self.line[i], rest);
            log(stream, &line[..line.len() - 1]);
        }
    }

    fn flush(&mut self, stream: u32) {
        let i = (stream == STDERR) as usize;
        if !self.line[i].is_empty() {
            let line = std::mem::take(&mut self.line[i]);
            log(stream, &line);
        }
    }
}

fn log(stream: u32, bytes: &[u8]) {
    let s = String::from_utf8_lossy(bytes);
    if stream == STDERR {
        web_sys::console::error_1(&s.as_ref().into());
    } else {
        web_sys::console::log_1(&s.as_ref().into());
    }
}

/// Access to the [`WasiCtx`] inside a store's data.
pub trait WasiView: 'static {
    fn wasi(&mut self) -> &mut WasiCtx;
}

impl WasiView for WasiCtx {
    fn wasi(&mut self) -> &mut WasiCtx {
        self
    }
}

// Host resource types. The reps are small fixed numbers or indices.
pub struct InputStream;
pub struct OutputStream;
pub struct IoError;
pub struct Pollable;
pub struct TerminalInput;
pub struct TerminalOutput;
pub struct Descriptor;
pub struct DirectoryEntryStream;

const STDIN: u32 = 0;
const STDOUT: u32 = 1;
const STDERR: u32 = 2;

/// `wasi:io/streams.stream-error`
pub enum StreamError {
    LastOperationFailed(Resource<IoError>),
    Closed,
}

impl ComponentType for StreamError {
    fn ty() -> ValType {
        ValType::Variant(vec![Some(ValType::Own(ANY_RESOURCE_TYPE)), None])
    }
    const SIZE: u32 = 8;
    const ALIGN: u32 = 4;
}

unsafe impl Lower for StreamError {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
        unsafe {
            match self {
                StreamError::LastOperationFailed(e) => {
                    dst.write(0);
                    e.store(dst.add(4), cx);
                }
                StreamError::Closed => dst.write(1),
            }
        }
    }
}

fn now_ms() -> f64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map_or_else(js_sys::Date::now, |p| p.now())
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    let crypto = web_sys::window().and_then(|w| w.crypto().ok());
    match crypto {
        // getRandomValues takes at most 64 KiB per call.
        Some(c) => v.chunks_mut(65536).for_each(|chunk| {
            let _ = c.get_random_values_with_u8_array(chunk);
        }),
        None => v
            .iter_mut()
            .for_each(|b| *b = (js_sys::Math::random() * 256.0) as u8),
    }
    v
}

fn random_u64() -> u64 {
    u64::from_le_bytes(random_bytes(8).try_into().unwrap())
}

/// Define the WASI p2 subset on `linker` and enable stubs for the rest.
pub fn add_to_linker<T: WasiView>(linker: &mut Linker<T>) -> Result<()> {
    linker.allow_wasi_stubs();

    linker
        .instance(&iface("cli/environment"))?
        .func_wrap("get-environment", |t: &mut T, (): ()| {
            (t.wasi().env.clone(),)
        })?
        .func_wrap(
            "get-arguments",
            |t: &mut T, (): ()| (t.wasi().args.clone(),),
        )?
        .func_wrap("initial-cwd", |t: &mut T, (): ()| (t.wasi().cwd.clone(),))?;

    linker.instance(&iface("cli/exit"))?.func_wrap(
        "exit",
        |t: &mut T, (status,): (std::result::Result<(), ()>,)| -> () {
            t.wasi().flush(STDOUT);
            t.wasi().flush(STDERR);
            panic!("guest called wasi:cli/exit with {status:?}");
        },
    )?;

    linker
        .instance(&iface("cli/stdin"))?
        .func_wrap("get-stdin", |_: &mut T, (): ()| {
            (Resource::<InputStream>::new_own(STDIN),)
        })?;
    linker
        .instance(&iface("cli/stdout"))?
        .func_wrap("get-stdout", |_: &mut T, (): ()| {
            (Resource::<OutputStream>::new_own(STDOUT),)
        })?;
    linker
        .instance(&iface("cli/stderr"))?
        .func_wrap("get-stderr", |_: &mut T, (): ()| {
            (Resource::<OutputStream>::new_own(STDERR),)
        })?;

    linker
        .instance(&iface("cli/terminal-input"))?
        .resource::<TerminalInput>("terminal-input", |_, _| {})?;
    linker
        .instance(&iface("cli/terminal-output"))?
        .resource::<TerminalOutput>("terminal-output", |_, _| {})?;
    linker
        .instance(&iface("cli/terminal-stdin"))?
        .func_wrap("get-terminal-stdin", |_: &mut T, (): ()| {
            (None::<Resource<TerminalInput>>,)
        })?;
    for (i, name) in [
        ("cli/terminal-stdout", "get-terminal-stdout"),
        ("cli/terminal-stderr", "get-terminal-stderr"),
    ] {
        linker
            .instance(&iface(i))?
            .func_wrap(
                name,
                |_: &mut T, (): ()| (None::<Resource<TerminalOutput>>,),
            )?;
    }

    linker
        .instance(&iface("io/error"))?
        .resource::<IoError>("error", |t: &mut T, rep| {
            if let Some(e) = t.wasi().errors.get_mut(rep as usize) {
                *e = None;
            }
        })?
        .func_wrap(
            "[method]error.to-debug-string",
            |t: &mut T, (e,): (Borrow<IoError>,)| {
                let msg = t.wasi().errors.get(e.rep() as usize).cloned().flatten();
                (msg.unwrap_or_else(|| "unknown error".into()),)
            },
        )?;

    linker
        .instance(&iface("io/poll"))?
        .resource::<Pollable>("pollable", |_, _| {})?
        .func_wrap(
            "[method]pollable.ready",
            |_: &mut T, (_p,): (Borrow<Pollable>,)| (true,),
        )?
        .func_wrap(
            "[method]pollable.block",
            |_: &mut T, (_p,): (Borrow<Pollable>,)| (),
        )?
        .func_wrap("poll", |_: &mut T, (ps,): (Vec<Borrow<Pollable>>,)| {
            // Everything is always ready.
            ((0..ps.len() as u32).collect::<Vec<u32>>(),)
        })?;

    type Out = std::result::Result<(), StreamError>;
    linker
        .instance(&iface("io/streams"))?
        .resource::<InputStream>("input-stream", |_, _| {})?
        .resource::<OutputStream>("output-stream", |t: &mut T, rep| t.wasi().flush(rep))?
        .func_wrap(
            "[method]output-stream.check-write",
            |_: &mut T, (_s,): (Borrow<OutputStream>,)| (Ok::<u64, StreamError>(1 << 20),),
        )?
        .func_wrap(
            "[method]output-stream.write",
            |t: &mut T, (s, bytes): (Borrow<OutputStream>, Vec<u8>)| {
                t.wasi().write(s.rep(), &bytes);
                (Out::Ok(()),)
            },
        )?
        .func_wrap(
            "[method]output-stream.blocking-write-and-flush",
            |t: &mut T, (s, bytes): (Borrow<OutputStream>, Vec<u8>)| {
                t.wasi().write(s.rep(), &bytes);
                (Out::Ok(()),)
            },
        )?
        .func_wrap(
            "[method]output-stream.flush",
            |_: &mut T, (_s,): (Borrow<OutputStream>,)| (Out::Ok(()),),
        )?
        .func_wrap(
            "[method]output-stream.blocking-flush",
            |_: &mut T, (_s,): (Borrow<OutputStream>,)| (Out::Ok(()),),
        )?
        .func_wrap(
            "[method]output-stream.subscribe",
            |_: &mut T, (_s,): (Borrow<OutputStream>,)| (Resource::<Pollable>::new_own(0),),
        )?
        .func_wrap(
            "[method]input-stream.read",
            |_: &mut T, (_s, _n): (Borrow<InputStream>, u64)| {
                (Err::<Vec<u8>, StreamError>(StreamError::Closed),)
            },
        )?
        .func_wrap(
            "[method]input-stream.blocking-read",
            |_: &mut T, (_s, _n): (Borrow<InputStream>, u64)| {
                (Err::<Vec<u8>, StreamError>(StreamError::Closed),)
            },
        )?
        .func_wrap(
            "[method]input-stream.subscribe",
            |_: &mut T, (_s,): (Borrow<InputStream>,)| (Resource::<Pollable>::new_own(0),),
        )?;

    linker
        .instance(&iface("clocks/monotonic-clock"))?
        .func_wrap("now", |_: &mut T, (): ()| ((now_ms() * 1e6) as u64,))?
        .func_wrap("resolution", |_: &mut T, (): ()| (1_000u64,))?
        .func_wrap("subscribe-instant", |_: &mut T, (_at,): (u64,)| {
            (Resource::<Pollable>::new_own(0),)
        })?
        .func_wrap("subscribe-duration", |_: &mut T, (_d,): (u64,)| {
            (Resource::<Pollable>::new_own(0),)
        })?;
    linker
        .instance(&iface("clocks/wall-clock"))?
        .func_wrap("now", |_: &mut T, (): ()| {
            let ms = js_sys::Date::now();
            let secs = (ms / 1000.0).floor();
            (((secs as u64), ((ms - secs * 1000.0) * 1e6) as u32),)
        })?
        .func_wrap("resolution", |_: &mut T, (): ()| ((0u64, 1_000_000u32),))?;

    linker
        .instance(&iface("random/random"))?
        .func_wrap("get-random-bytes", |_: &mut T, (n,): (u64,)| {
            (random_bytes(n as usize),)
        })?
        .func_wrap("get-random-u64", |_: &mut T, (): ()| (random_u64(),))?;
    linker
        .instance(&iface("random/insecure"))?
        .func_wrap("get-insecure-random-bytes", |_: &mut T, (n,): (u64,)| {
            (random_bytes(n as usize),)
        })?
        .func_wrap("get-insecure-random-u64", |_: &mut T, (): ()| {
            (random_u64(),)
        })?;
    linker
        .instance(&iface("random/insecure-seed"))?
        .func_wrap("insecure-seed", |_: &mut T, (): ()| {
            ((random_u64(), random_u64()),)
        })?;

    linker
        .instance(&iface("filesystem/types"))?
        .resource::<Descriptor>("descriptor", |_, _| {})?
        .resource::<DirectoryEntryStream>("directory-entry-stream", |_, _| {})?;
    linker
        .instance(&iface("filesystem/preopens"))?
        .func_wrap("get-directories", |_: &mut T, (): ()| {
            (Vec::<(Resource<Descriptor>, String)>::new(),)
        })?;

    Ok(())
}
