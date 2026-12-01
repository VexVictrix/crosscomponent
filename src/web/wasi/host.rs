//! The browser WASI p2 host.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use wasm_bindgen::{JsCast, JsValue};

use crate::shared::abi::ValType;
use crate::shared::error::{Error, Result};
use crate::shared::typed::ComponentType;
use crate::web::runtime::host_abi::{Lower, LowerCx};
use crate::web::runtime::{ANY_RESOURCE_TYPE, Borrow, Linker, Resource, StoreContextMut};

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
    stdin: VecDeque<u8>,
    line: [Vec<u8>; 2],
    errors: Slab<String>,
    pollables: Slab<Poll>,
    /// Input streams other than stdin; rep = index + [`FIRST_STREAM`].
    pub(crate) inputs: Slab<Input>,
    /// Output streams other than stdout/stderr; rep = index + [`FIRST_STREAM`].
    pub(crate) outputs: Slab<Output>,
    #[cfg(feature = "wasi-http")]
    pub(crate) http: super::http::HttpState,
}

/// A table of host resource state, indexed by rep.
pub(crate) struct Slab<T>(Vec<Option<T>>);

impl<T> Default for Slab<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Slab<T> {
    pub(crate) fn insert(&mut self, v: T) -> u32 {
        match self.0.iter().position(Option::is_none) {
            Some(i) => {
                self.0[i] = Some(v);
                i as u32
            }
            None => {
                self.0.push(Some(v));
                self.0.len() as u32 - 1
            }
        }
    }
    pub(crate) fn get(&self, i: u32) -> Option<&T> {
        self.0.get(i as usize).and_then(Option::as_ref)
    }
    pub(crate) fn get_mut(&mut self, i: u32) -> Option<&mut T> {
        self.0.get_mut(i as usize).and_then(Option::as_mut)
    }
    pub(crate) fn remove(&mut self, i: u32) -> Option<T> {
        self.0.get_mut(i as usize).and_then(Option::take)
    }
}

/// A JS promise being waited on. `result` is filled before `promise`
/// settles, so after awaiting `promise` the outcome is always readable, and
/// [`Pending::is_ready`] can be checked without awaiting.
#[cfg_attr(not(feature = "wasi-http"), allow(dead_code))]
#[derive(Clone)]
pub(crate) struct Pending {
    promise: js_sys::Promise,
    result: Rc<RefCell<Option<std::result::Result<JsValue, JsValue>>>>,
}

#[cfg_attr(not(feature = "wasi-http"), allow(dead_code))]
impl Pending {
    pub(crate) fn new(p: &js_sys::Promise) -> Self {
        let result = Rc::new(RefCell::new(None));
        let r = result.clone();
        // `allSettled` never rejects, so this one callback always runs and
        // its closure is always freed.
        let on_settled: JsValue = wasm_bindgen::closure::Closure::<dyn FnMut(JsValue)>::once_into_js(move |all: JsValue| {
            let outcome = js_sys::Array::from(&all).get(0);
            let get = |k: &str| js_sys::Reflect::get(&outcome, &k.into()).unwrap_or_default();
            *r.borrow_mut() = Some(if get("status").as_string().as_deref() == Some("fulfilled") {
                Ok(get("value"))
            } else {
                Err(get("reason"))
            });
        });
        let settled = js_sys::Promise::all_settled(&js_sys::Array::of1(p));
        let then: js_sys::Function = js_sys::Reflect::get(&settled, &"then".into())
            .unwrap()
            .unchecked_into();
        let promise = then.call1(&settled, &on_settled).unwrap().unchecked_into();
        Self { promise, result }
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.result.borrow().is_some()
    }

    pub(crate) async fn wait(&self) {
        if !self.is_ready() {
            let _ = wasm_bindgen_futures::JsFuture::from(self.promise.clone()).await;
        }
    }

    /// The outcome, once; `None` while pending or after it was taken.
    pub(crate) fn take(&self) -> Option<std::result::Result<JsValue, JsValue>> {
        self.result.borrow_mut().take()
    }
}

/// What a pollable waits for.
#[cfg_attr(not(feature = "wasi-http"), allow(dead_code))]
#[derive(Clone)]
pub(crate) enum Poll {
    Ready,
    /// Ready at this monotonic time (ms).
    Deadline(f64),
    Waiting(Pending),
}

/// Input stream state (stdin is separate).
pub(crate) enum Input {
    #[cfg(feature = "wasi-http")]
    Http(super::http::BodyReader),
}

/// Output stream state (stdout and stderr are separate).
pub(crate) enum Output {
    #[cfg(feature = "wasi-http")]
    Http(Rc<RefCell<super::http::Exchange>>),
}

/// The outcome of a read attempt.
#[cfg_attr(not(feature = "wasi-http"), allow(dead_code))]
pub(crate) enum ReadStep {
    Done(std::result::Result<Vec<u8>, StreamError>),
    /// Nothing buffered yet: wait for this, then try again.
    Wait(Pending),
}

/// Streams reps below this are stdio.
pub(crate) const FIRST_STREAM: u32 = 3;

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

    /// Bytes the guest reads from stdin (then end of input).
    pub fn set_stdin(&mut self, bytes: impl Into<Vec<u8>>) {
        self.stdin = bytes.into().into();
    }

    #[cfg_attr(not(feature = "wasi-http"), allow(dead_code))]
    pub(crate) fn new_error(&mut self, msg: String) -> Resource<IoError> {
        Resource::new_own(self.errors.insert(msg))
    }

    pub(crate) fn new_poll(&mut self, p: Poll) -> Resource<Pollable> {
        Resource::new_own(self.pollables.insert(p))
    }

    /// Read up to `n` bytes from input stream `rep` without waiting.
    pub(crate) fn read(&mut self, rep: u32, n: u64) -> ReadStep {
        let n = n.min(usize::MAX as u64) as usize;
        if rep == STDIN {
            if self.stdin.is_empty() {
                return ReadStep::Done(Err(StreamError::Closed));
            }
            let k = n.min(self.stdin.len());
            return ReadStep::Done(Ok(self.stdin.drain(..k).collect()));
        }
        match self.inputs.get_mut(rep.wrapping_sub(FIRST_STREAM)) {
            #[cfg(feature = "wasi-http")]
            Some(Input::Http(body)) => match body.read(n) {
                Ok(step) => step,
                Err(msg) => ReadStep::Done(Err(StreamError::LastOperationFailed(
                    self.new_error(msg),
                ))),
            },
            _ => ReadStep::Done(Err(StreamError::Closed)),
        }
    }

    fn input_poll(&mut self, rep: u32) -> Poll {
        match self.inputs.get_mut(rep.wrapping_sub(FIRST_STREAM)) {
            #[cfg(feature = "wasi-http")]
            Some(Input::Http(body)) => body.poll(),
            _ => Poll::Ready,
        }
    }

    fn write_to(&mut self, rep: u32, bytes: &[u8]) -> std::result::Result<(), StreamError> {
        if rep == STDOUT || rep == STDERR {
            self.write(rep, bytes);
            return Ok(());
        }
        match self.outputs.get(rep.wrapping_sub(FIRST_STREAM)) {
            #[cfg(feature = "wasi-http")]
            Some(Output::Http(ex)) => ex.borrow_mut().write_body(bytes),
            _ => Err(StreamError::Closed),
        }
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

    fn poll_state(&self, rep: u32) -> Poll {
        self.pollables.get(rep).cloned().unwrap_or(Poll::Ready)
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

/// Call `f` after `ms` milliseconds. `setTimeout` exists on both window and
/// worker globals.
pub(crate) fn set_timeout(f: &js_sys::Function, ms: f64) {
    let global = js_sys::global();
    if let Ok(st) = js_sys::Reflect::get(&global, &"setTimeout".into()) {
        let st: js_sys::Function = st.into();
        let _ = st.call2(&global, f, &JsValue::from(ms));
    }
}

/// A promise resolving after `ms` milliseconds.
fn timer(ms: f64) -> js_sys::Promise {
    js_sys::Promise::new(&mut |resolve, _| set_timeout(&resolve, ms.max(0.0)))
}

impl Poll {
    fn is_ready(&self) -> bool {
        match self {
            Poll::Ready => true,
            Poll::Deadline(t) => *t <= now_ms(),
            Poll::Waiting(p) => p.is_ready(),
        }
    }
}

/// Wait until at least one of `polls` is ready; return the ready indices.
async fn wait_any(polls: &[Poll]) -> Vec<u32> {
    let ready = |polls: &[Poll]| -> Vec<u32> {
        (0..polls.len() as u32)
            .filter(|&i| polls[i as usize].is_ready())
            .collect()
    };
    let now = ready(polls);
    if !now.is_empty() || polls.is_empty() {
        return now;
    }
    let race = js_sys::Array::new();
    let mut soonest = f64::INFINITY;
    for p in polls {
        match p {
            Poll::Deadline(t) => soonest = soonest.min(*t),
            Poll::Waiting(w) => {
                race.push(&w.promise);
            }
            Poll::Ready => {}
        }
    }
    if soonest.is_finite() {
        race.push(&timer(soonest - now_ms()));
    }
    let _ = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::race(&race)).await;
    let now = ready(polls);
    if now.is_empty() {
        // The timer won but fired a little early: report the deadlines due.
        return (0..polls.len() as u32)
            .filter(|&i| matches!(polls[i as usize], Poll::Deadline(t) if t <= soonest))
            .collect();
    }
    now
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
        .func_wrap_data("get-environment", |t: &mut T, (): ()| {
            (t.wasi().env.clone(),)
        })?
        .func_wrap_data(
            "get-arguments",
            |t: &mut T, (): ()| (t.wasi().args.clone(),),
        )?
        .func_wrap_data("initial-cwd", |t: &mut T, (): ()| (t.wasi().cwd.clone(),))?;

    // `exit` unwinds the guest with `Error::Exit`, which `call_async`
    // returns.
    linker
        .instance(&iface("cli/exit"))?
        .func_wrap(
            "exit",
            |mut cx: StoreContextMut<'_, T>,
             (status,): (std::result::Result<(), ()>,)|
             -> Result<()> {
                let t = cx.data_mut();
                t.wasi().flush(STDOUT);
                t.wasi().flush(STDERR);
                Err(Error::Exit(if status.is_ok() { 0 } else { 1 }))
            },
        )?
        // Unstable in 0.2 (`cli-exit-with-code`), but some toolchains import it.
        .func_wrap(
            "exit-with-code",
            |mut cx: StoreContextMut<'_, T>, (code,): (u8,)| -> Result<()> {
                let t = cx.data_mut();
                t.wasi().flush(STDOUT);
                t.wasi().flush(STDERR);
                Err(Error::Exit(code.into()))
            },
        )?;

    linker
        .instance(&iface("cli/stdin"))?
        .func_wrap_data("get-stdin", |_: &mut T, (): ()| {
            (Resource::<InputStream>::new_own(STDIN),)
        })?;
    linker
        .instance(&iface("cli/stdout"))?
        .func_wrap_data("get-stdout", |_: &mut T, (): ()| {
            (Resource::<OutputStream>::new_own(STDOUT),)
        })?;
    linker
        .instance(&iface("cli/stderr"))?
        .func_wrap_data("get-stderr", |_: &mut T, (): ()| {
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
        .func_wrap_data("get-terminal-stdin", |_: &mut T, (): ()| {
            (None::<Resource<TerminalInput>>,)
        })?;
    for (i, name) in [
        ("cli/terminal-stdout", "get-terminal-stdout"),
        ("cli/terminal-stderr", "get-terminal-stderr"),
    ] {
        linker
            .instance(&iface(i))?
            .func_wrap_data(
                name,
                |_: &mut T, (): ()| (None::<Resource<TerminalOutput>>,),
            )?;
    }

    linker
        .instance(&iface("io/error"))?
        .resource::<IoError>("error", |t: &mut T, rep| {
            t.wasi().errors.remove(rep);
        })?
        .func_wrap_data(
            "[method]error.to-debug-string",
            |t: &mut T, (e,): (Borrow<IoError>,)| {
                let msg = t.wasi().errors.get(e.rep()).cloned();
                (msg.unwrap_or_else(|| "unknown error".into()),)
            },
        )?;

    linker
        .instance(&iface("io/poll"))?
        // Pollables really wait: `block` and `poll` are async host
        // functions, so a guest blocking on a timer (e.g. Rust's
        // `thread::sleep`) suspends via JSPI and the browser keeps running.
        .resource::<Pollable>("pollable", |t: &mut T, rep| {
            t.wasi().pollables.remove(rep);
        })?
        .func_wrap_data(
            "[method]pollable.ready",
            |t: &mut T, (p,): (Borrow<Pollable>,)| (t.wasi().poll_state(p.rep()).is_ready(),),
        )?
        .func_wrap_async_data(
            "[method]pollable.block",
            |t: &mut T, (p,): (Borrow<Pollable>,)| {
                let state = [t.wasi().poll_state(p.rep())];
                async move {
                    wait_any(&state).await;
                }
            },
        )?
        .func_wrap_async_data("poll", |t: &mut T, (ps,): (Vec<Borrow<Pollable>>,)| {
            let states: Vec<Poll> = ps.iter().map(|p| t.wasi().poll_state(p.rep())).collect();
            async move { (wait_any(&states).await,) }
        })?;

    type Out = std::result::Result<(), StreamError>;
    type In = std::result::Result<Vec<u8>, StreamError>;
    type Skip = std::result::Result<u64, StreamError>;
    linker
        .instance(&iface("io/streams"))?
        .resource::<InputStream>("input-stream", |t: &mut T, rep| {
            if rep >= FIRST_STREAM {
                t.wasi().inputs.remove(rep - FIRST_STREAM);
            }
        })?
        .resource::<OutputStream>("output-stream", |t: &mut T, rep| {
            if rep >= FIRST_STREAM {
                t.wasi().outputs.remove(rep - FIRST_STREAM);
            } else {
                t.wasi().flush(rep)
            }
        })?
        .func_wrap_data(
            "[method]output-stream.check-write",
            |_: &mut T, (_s,): (Borrow<OutputStream>,)| (Ok::<u64, StreamError>(1 << 20),),
        )?
        .func_wrap_data(
            "[method]output-stream.write",
            |t: &mut T, (s, bytes): (Borrow<OutputStream>, Vec<u8>)| {
                (t.wasi().write_to(s.rep(), &bytes),)
            },
        )?
        .func_wrap_data(
            "[method]output-stream.blocking-write-and-flush",
            |t: &mut T, (s, bytes): (Borrow<OutputStream>, Vec<u8>)| {
                (t.wasi().write_to(s.rep(), &bytes),)
            },
        )?
        .func_wrap_data(
            "[method]output-stream.flush",
            |_: &mut T, (_s,): (Borrow<OutputStream>,)| (Out::Ok(()),),
        )?
        .func_wrap_data(
            "[method]output-stream.blocking-flush",
            |_: &mut T, (_s,): (Borrow<OutputStream>,)| (Out::Ok(()),),
        )?
        .func_wrap_data(
            "[method]output-stream.subscribe",
            |t: &mut T, (_s,): (Borrow<OutputStream>,)| (t.wasi().new_poll(Poll::Ready),),
        )?
        .func_wrap_data(
            "[method]input-stream.read",
            |t: &mut T, (s, n): (Borrow<InputStream>, u64)| match t.wasi().read(s.rep(), n) {
                ReadStep::Done(r) => (r,),
                ReadStep::Wait(_) => (In::Ok(Vec::new()),),
            },
        )?
        .func_wrap_async(
            "[method]input-stream.blocking-read",
            |mut cx: StoreContextMut<'_, T>, (s, n): (Borrow<InputStream>, u64)| {
                let rep = s.rep();
                Box::new(async move {
                    loop {
                        match cx.data_mut().wasi().read(rep, n) {
                            ReadStep::Done(r) => return Ok((r,)),
                            ReadStep::Wait(p) => p.wait().await,
                        }
                    }
                })
            },
        )?
        .func_wrap_data(
            "[method]input-stream.skip",
            |t: &mut T, (s, n): (Borrow<InputStream>, u64)| match t.wasi().read(s.rep(), n) {
                ReadStep::Done(r) => (r.map(|b| b.len() as u64),),
                ReadStep::Wait(_) => (Skip::Ok(0),),
            },
        )?
        .func_wrap_async(
            "[method]input-stream.blocking-skip",
            |mut cx: StoreContextMut<'_, T>, (s, n): (Borrow<InputStream>, u64)| {
                let rep = s.rep();
                Box::new(async move {
                    loop {
                        match cx.data_mut().wasi().read(rep, n) {
                            ReadStep::Done(r) => return Ok((r.map(|b| b.len() as u64),)),
                            ReadStep::Wait(p) => p.wait().await,
                        }
                    }
                })
            },
        )?
        .func_wrap_data(
            "[method]input-stream.subscribe",
            |t: &mut T, (s,): (Borrow<InputStream>,)| {
                let w = t.wasi();
                let p = w.input_poll(s.rep());
                (w.new_poll(p),)
            },
        )?;

    linker
        .instance(&iface("clocks/monotonic-clock"))?
        .func_wrap_data("now", |_: &mut T, (): ()| ((now_ms() * 1e6) as u64,))?
        .func_wrap_data("resolution", |_: &mut T, (): ()| (1_000u64,))?
        .func_wrap_data("subscribe-instant", |t: &mut T, (at,): (u64,)| {
            (t.wasi().new_poll(Poll::Deadline(at as f64 / 1e6)),)
        })?
        .func_wrap_data("subscribe-duration", |t: &mut T, (d,): (u64,)| {
            (t.wasi().new_poll(Poll::Deadline(now_ms() + d as f64 / 1e6)),)
        })?;
    linker
        .instance(&iface("clocks/wall-clock"))?
        .func_wrap_data("now", |_: &mut T, (): ()| {
            let ms = js_sys::Date::now();
            let secs = (ms / 1000.0).floor();
            (((secs as u64), ((ms - secs * 1000.0) * 1e6) as u32),)
        })?
        .func_wrap_data("resolution", |_: &mut T, (): ()| ((0u64, 1_000_000u32),))?;

    linker
        .instance(&iface("random/random"))?
        .func_wrap_data("get-random-bytes", |_: &mut T, (n,): (u64,)| {
            (random_bytes(n as usize),)
        })?
        .func_wrap_data("get-random-u64", |_: &mut T, (): ()| (random_u64(),))?;
    linker
        .instance(&iface("random/insecure"))?
        .func_wrap_data("get-insecure-random-bytes", |_: &mut T, (n,): (u64,)| {
            (random_bytes(n as usize),)
        })?
        .func_wrap_data("get-insecure-random-u64", |_: &mut T, (): ()| {
            (random_u64(),)
        })?;
    linker
        .instance(&iface("random/insecure-seed"))?
        .func_wrap_data("insecure-seed", |_: &mut T, (): ()| {
            ((random_u64(), random_u64()),)
        })?;

    linker
        .instance(&iface("filesystem/types"))?
        .resource::<Descriptor>("descriptor", |_, _| {})?
        .resource::<DirectoryEntryStream>("directory-entry-stream", |_, _| {})?;
    linker
        .instance(&iface("filesystem/preopens"))?
        .func_wrap_data("get-directories", |_: &mut T, (): ()| {
            (Vec::<(Resource<Descriptor>, String)>::new(),)
        })?;

    Ok(())
}
