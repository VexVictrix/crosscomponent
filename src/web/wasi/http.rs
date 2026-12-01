//! `wasi:http/outgoing-handler` for the browser, built on `fetch`.
//!
//! Differences from a native implementation, all imposed by the browser:
//! - Requests are subject to CORS. A blocked or failed request (the two
//!   look the same to a page) is reported as `HTTP-request-denied`.
//! - Some request headers can't be set by pages (`host`, `connection`, ...):
//!   setting them gives `header-error.forbidden`.
//! - Cross-origin responses only expose CORS-safelisted headers.
//! - Request bodies can't be streamed: the request is sent once its body is
//!   finished (or at `handle` if no body was taken). Waiting for the
//!   response before finishing the body gives an `internal-error`.
//! - Response trailers aren't available: `future-trailers` resolves to
//!   `none`.
//! - `between-bytes-timeout` is ignored; the connect and first-byte
//!   timeouts abort the `fetch`.
//!
//! Server-side resources (`incoming-request`, `response-outparam`,
//! `outgoing-response`) are defined, but their functions are WASI stubs.

use std::cell::RefCell;
use std::rc::Rc;

use wasm_bindgen::{JsCast, JsValue};

use super::host::{
    FIRST_STREAM, Input, IoError, Output, OutputStream, Pending, Poll, ReadStep, Slab,
    StreamError, WasiView,
};
use super::{InputStream, iface};
use super::http_types::{
    ERROR_CODE_PAYLOAD, ErrorCode, HeaderError, Method, Scheme, check_name, check_value,
};
use crate::shared::error::Result;
use crate::web::runtime::host_abi::{Lift, Lower, LowerCx};
use crate::web::runtime::{Borrow, Linker, Resource};

// Resource types.
pub struct Fields;
pub struct IncomingRequest;
pub struct OutgoingRequest;
pub struct RequestOptions;
pub struct ResponseOutparam;
pub struct IncomingResponse;
pub struct IncomingBody;
pub struct FutureTrailers;
pub struct OutgoingResponse;
pub struct OutgoingBody;
pub struct FutureIncomingResponse;

impl Method {
    fn as_str(&self) -> &str {
        match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
            Method::Connect => "CONNECT",
            Method::Options => "OPTIONS",
            Method::Trace => "TRACE",
            Method::Patch => "PATCH",
            Method::Other(s) => s,
        }
    }
}

unsafe impl Lift for Method {
    unsafe fn load(src: *const u8) -> Self {
        unsafe {
            match *src {
                0 => Method::Get,
                1 => Method::Head,
                2 => Method::Post,
                3 => Method::Put,
                4 => Method::Delete,
                5 => Method::Connect,
                6 => Method::Options,
                7 => Method::Trace,
                8 => Method::Patch,
                _ => Method::Other(String::load(src.add(4))),
            }
        }
    }
}

unsafe impl Lower for Method {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
        let disc = match self {
            Method::Get => 0,
            Method::Head => 1,
            Method::Post => 2,
            Method::Put => 3,
            Method::Delete => 4,
            Method::Connect => 5,
            Method::Options => 6,
            Method::Trace => 7,
            Method::Patch => 8,
            Method::Other(_) => 9,
        };
        unsafe {
            dst.write(disc);
            if let Method::Other(s) = self {
                s.store(dst.add(4), cx);
            }
        }
    }
}

unsafe impl Lift for Scheme {
    unsafe fn load(src: *const u8) -> Self {
        unsafe {
            match *src {
                0 => Scheme::Http,
                1 => Scheme::Https,
                _ => Scheme::Other(String::load(src.add(4))),
            }
        }
    }
}

unsafe impl Lower for Scheme {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
        unsafe {
            match self {
                Scheme::Http => dst.write(0),
                Scheme::Https => dst.write(1),
                Scheme::Other(s) => {
                    dst.write(2);
                    s.store(dst.add(4), cx);
                }
            }
        }
    }
}

unsafe impl Lower for ErrorCode {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
        unsafe {
            dst.write(self.discriminant());
            if let ErrorCode::InternalError(msg) = self {
                msg.store(dst.add(ERROR_CODE_PAYLOAD), cx);
            }
        }
    }
}

unsafe impl Lower for HeaderError {
    unsafe fn store(&self, dst: *mut u8, _: &mut LowerCx) {
        unsafe { dst.write(*self as u8) }
    }
}

type Entries = Vec<(String, Vec<u8>)>;

#[derive(Clone, Default)]
struct FieldsState {
    entries: Entries,
    immutable: bool,
}

impl FieldsState {
    fn mutable(&mut self) -> std::result::Result<&mut Entries, HeaderError> {
        if self.immutable {
            Err(HeaderError::Immutable)
        } else {
            Ok(&mut self.entries)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum BodyState {
    NotTaken,
    Open,
    Finished,
    Dropped,
}

/// One outgoing request, shared by its `outgoing-request`,
/// `outgoing-body`, body stream and `future-incoming-response`.
pub(crate) struct Exchange {
    method: Method,
    scheme: Option<Scheme>,
    authority: Option<String>,
    path: Option<String>,
    headers: Entries,
    body: Vec<u8>,
    body_state: BodyState,
    handled: bool,
    timeout_ms: Option<f64>,
    sent: Option<std::result::Result<Pending, ErrorCode>>,
    response_taken: bool,
}

impl Exchange {
    pub(crate) fn write_body(&mut self, bytes: &[u8]) -> std::result::Result<(), StreamError> {
        if self.body_state != BodyState::Open {
            return Err(StreamError::Closed);
        }
        self.body.extend_from_slice(bytes);
        Ok(())
    }

    fn ready_to_send(&self) -> bool {
        self.handled
            && self.sent.is_none()
            && matches!(self.body_state, BodyState::NotTaken | BodyState::Finished)
    }

    fn url(&self) -> std::result::Result<String, ErrorCode> {
        let scheme = match &self.scheme {
            None | Some(Scheme::Https) => "https",
            Some(Scheme::Http) => "http",
            Some(Scheme::Other(s)) => s,
        };
        let authority = self
            .authority
            .as_deref()
            .filter(|a| !a.is_empty())
            .ok_or(ErrorCode::HttpRequestUriInvalid)?;
        let path = self.path.as_deref().unwrap_or("/");
        Ok(format!("{scheme}://{authority}{path}"))
    }

    /// Start the `fetch`.
    fn send(&mut self) {
        self.sent = Some(self.start_fetch());
    }

    fn start_fetch(&self) -> std::result::Result<Pending, ErrorCode> {
        let url = self.url()?;
        let init = js_sys::Object::new();
        let set = |k: &str, v: &JsValue| js_sys::Reflect::set(&init, &k.into(), v);
        let _ = set("method", &self.method.as_str().into());
        let headers = js_sys::Array::new();
        for (k, v) in &self.headers {
            let pair = js_sys::Array::of2(&k.into(), &String::from_utf8_lossy(v).as_ref().into());
            headers.push(&pair);
        }
        let _ = set("headers", &headers);
        if !self.body.is_empty() {
            let _ = set("body", &js_sys::Uint8Array::from(&self.body[..]));
        }
        if let Some(ms) = self.timeout_ms {
            let global = js_sys::global();
            let ctor: js_sys::Function = js_sys::Reflect::get(&global, &"AbortController".into())
                .map_err(|_| ErrorCode::internal("AbortController unavailable"))?
                .into();
            let controller = js_sys::Reflect::construct(&ctor, &js_sys::Array::new())
                .map_err(|_| ErrorCode::internal("AbortController unavailable"))?;
            let signal = js_sys::Reflect::get(&controller, &"signal".into()).unwrap_or_default();
            let _ = set("signal", &signal);
            let abort: js_sys::Function = js_sys::Reflect::get(&controller, &"abort".into())
                .unwrap_or_default()
                .into();
            super::host::set_timeout(&abort.bind0(&controller), ms);
        }
        let fetch: js_sys::Function = js_sys::Reflect::get(&js_sys::global(), &"fetch".into())
            .map_err(|_| ErrorCode::internal("fetch unavailable"))?
            .dyn_into()
            .map_err(|_| ErrorCode::internal("fetch unavailable"))?;
        let p = fetch
            .call2(&js_sys::global(), &url.into(), &init)
            .map_err(|e| error_from_js(&e))?;
        Ok(Pending::new(&p.unchecked_into()))
    }
}

fn error_message(e: &JsValue) -> String {
    let get = |k: &str| {
        js_sys::Reflect::get(e, &k.into())
            .ok()
            .and_then(|v| v.as_string())
    };
    match (get("name"), get("message")) {
        (Some(n), Some(m)) => format!("{n}: {m}"),
        _ => e.as_string().unwrap_or_else(|| format!("{e:?}")),
    }
}

fn error_from_js(e: &JsValue) -> ErrorCode {
    let name = js_sys::Reflect::get(e, &"name".into())
        .ok()
        .and_then(|v| v.as_string());
    match name.as_deref() {
        Some("AbortError") | Some("TimeoutError") => ErrorCode::ConnectionTimeout,
        // Network failures and CORS rejections are indistinguishable.
        Some("TypeError") => ErrorCode::HttpRequestDenied,
        _ => ErrorCode::InternalError(Some(error_message(e))),
    }
}

struct InResponse {
    status: u16,
    headers: Entries,
    /// The JS `Response`, until `consume`.
    response: Option<JsValue>,
}

/// An incoming body's `ReadableStream` reader.
pub(crate) struct BodyReader {
    reader: Option<JsValue>,
    buf: Vec<u8>,
    pos: usize,
    in_flight: Option<Pending>,
    done: bool,
}

impl BodyReader {
    fn new(response: &JsValue) -> Self {
        let body = js_sys::Reflect::get(response, &"body".into()).unwrap_or(JsValue::NULL);
        let reader = (!body.is_null() && !body.is_undefined())
            .then(|| call(&body, "getReader"))
            .and_then(|r| r.ok());
        Self {
            done: reader.is_none(),
            reader,
            buf: Vec::new(),
            pos: 0,
            in_flight: None,
        }
    }

    /// Move a finished `read()` into the buffer.
    fn absorb(&mut self) -> std::result::Result<(), String> {
        let Some(p) = &self.in_flight else {
            return Ok(());
        };
        let Some(outcome) = p.take() else {
            return Ok(());
        };
        self.in_flight = None;
        let chunk = outcome.map_err(|e| error_message(&e))?;
        let get = |k: &str| js_sys::Reflect::get(&chunk, &k.into()).unwrap_or_default();
        if get("done").as_bool().unwrap_or(true) {
            self.done = true;
        } else {
            self.buf = js_sys::Uint8Array::new(&get("value")).to_vec();
            self.pos = 0;
        }
        Ok(())
    }

    /// Start a `read()` if nothing is buffered or in flight.
    fn start(&mut self) -> std::result::Result<(), String> {
        if self.in_flight.is_none() && self.pos >= self.buf.len() && !self.done {
            let reader = self.reader.as_ref().expect("reader while not done");
            let p = call(reader, "read").map_err(|e| error_message(&e))?;
            self.in_flight = Some(Pending::new(&p.unchecked_into()));
        }
        Ok(())
    }

    pub(crate) fn read(&mut self, n: usize) -> std::result::Result<ReadStep, String> {
        self.absorb()?;
        if self.pos < self.buf.len() {
            let end = self.buf.len().min(self.pos + n);
            let out = self.buf[self.pos..end].to_vec();
            self.pos = end;
            return Ok(ReadStep::Done(Ok(out)));
        }
        if self.done {
            return Ok(ReadStep::Done(Err(StreamError::Closed)));
        }
        self.start()?;
        Ok(ReadStep::Wait(self.in_flight.clone().unwrap()))
    }

    pub(crate) fn poll(&mut self) -> Poll {
        if self.absorb().is_err() || self.pos < self.buf.len() || self.done {
            return Poll::Ready;
        }
        match self.start() {
            Ok(()) => Poll::Waiting(self.in_flight.clone().unwrap()),
            Err(_) => Poll::Ready,
        }
    }
}

fn call(obj: &JsValue, method: &str) -> std::result::Result<JsValue, JsValue> {
    let f: js_sys::Function = js_sys::Reflect::get(obj, &method.into())?.dyn_into()?;
    f.call0(obj)
}

fn response_headers(response: &JsValue) -> Entries {
    let mut out = Vec::new();
    let Ok(headers) = js_sys::Reflect::get(response, &"headers".into()) else {
        return out;
    };
    let Ok(entries) = call(&headers, "entries") else {
        return out;
    };
    if let Ok(Some(iter)) = js_sys::try_iter(&entries) {
        for pair in iter.flatten() {
            let pair = js_sys::Array::from(&pair);
            if let (Some(k), Some(v)) = (pair.get(0).as_string(), pair.get(1).as_string()) {
                out.push((k, v.into_bytes()));
            }
        }
    }
    out
}

/// Per-store `wasi:http` state.
#[derive(Default)]
pub(crate) struct HttpState {
    fields: Slab<FieldsState>,
    requests: Slab<Rc<RefCell<Exchange>>>,
    options: Slab<[Option<u64>; 3]>,
    bodies: Slab<Rc<RefCell<Exchange>>>,
    futures: Slab<Rc<RefCell<Exchange>>>,
    responses: Slab<InResponse>,
    in_bodies: Slab<Option<JsValue>>,
    trailers: Slab<()>,
}

impl HttpState {
    fn new_fields(&mut self, entries: Entries, immutable: bool) -> Resource<Fields> {
        Resource::new_own(self.fields.insert(FieldsState { entries, immutable }))
    }
}

type FutureResponse =
    Option<std::result::Result<std::result::Result<Resource<IncomingResponse>, ErrorCode>, ()>>;
type FutureTrailersResult =
    Option<std::result::Result<std::result::Result<Option<Resource<Fields>>, ErrorCode>, ()>>;
type Unit = std::result::Result<(), ()>;

/// Define `wasi:http/types` and `wasi:http/outgoing-handler` on `linker`.
/// Call [`super::add_to_linker`] too: HTTP bodies are `wasi:io` streams.
pub fn add_to_linker<T: WasiView>(linker: &mut Linker<T>) -> Result<()> {
    linker.allow_wasi_stubs();
    let mut types = linker.instance(&iface("http/types"))?;

    // fields
    types
        .resource::<Fields>("fields", |t: &mut T, rep| {
            t.wasi().http.fields.remove(rep);
        })?
        .func_wrap_data("[constructor]fields", |t: &mut T, (): ()| {
            (t.wasi().http.new_fields(Vec::new(), false),)
        })?
        .func_wrap_data(
            "[static]fields.from-list",
            |t: &mut T, (entries,): (Entries,)| {
                let checked: std::result::Result<Entries, HeaderError> = entries
                    .into_iter()
                    .map(|(k, v)| {
                        check_value(&v)?;
                        Ok((check_name(&k)?, v))
                    })
                    .collect();
                (checked.map(|e| t.wasi().http.new_fields(e, false)),)
            },
        )?
        .func_wrap_data(
            "[method]fields.get",
            |t: &mut T, (f, name): (Borrow<Fields>, String)| {
                let name = name.to_ascii_lowercase();
                let vals: Vec<Vec<u8>> = t
                    .wasi()
                    .http
                    .fields
                    .get(f.rep())
                    .map(|f| {
                        f.entries
                            .iter()
                            .filter(|(k, _)| *k == name)
                            .map(|(_, v)| v.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                (vals,)
            },
        )?
        .func_wrap_data(
            "[method]fields.has",
            |t: &mut T, (f, name): (Borrow<Fields>, String)| {
                let name = name.to_ascii_lowercase();
                let has = t
                    .wasi()
                    .http
                    .fields
                    .get(f.rep())
                    .is_some_and(|f| f.entries.iter().any(|(k, _)| *k == name));
                (has,)
            },
        )?
        .func_wrap_data(
            "[method]fields.set",
            |t: &mut T, (f, name, vals): (Borrow<Fields>, String, Vec<Vec<u8>>)| {
                let r = (|| -> std::result::Result<(), HeaderError> {
                    let name = check_name(&name)?;
                    vals.iter().try_for_each(|v| check_value(v))?;
                    let fs = t.wasi().http.fields.get_mut(f.rep()).unwrap();
                    let entries = fs.mutable()?;
                    entries.retain(|(k, _)| *k != name);
                    entries.extend(vals.into_iter().map(|v| (name.clone(), v)));
                    Ok(())
                })();
                (r,)
            },
        )?
        .func_wrap_data(
            "[method]fields.delete",
            |t: &mut T, (f, name): (Borrow<Fields>, String)| {
                let r = (|| -> std::result::Result<(), HeaderError> {
                    let name = check_name(&name)?;
                    let fs = t.wasi().http.fields.get_mut(f.rep()).unwrap();
                    fs.mutable()?.retain(|(k, _)| *k != name);
                    Ok(())
                })();
                (r,)
            },
        )?
        .func_wrap_data(
            "[method]fields.append",
            |t: &mut T, (f, name, val): (Borrow<Fields>, String, Vec<u8>)| {
                let r = (|| -> std::result::Result<(), HeaderError> {
                    let name = check_name(&name)?;
                    check_value(&val)?;
                    let fs = t.wasi().http.fields.get_mut(f.rep()).unwrap();
                    fs.mutable()?.push((name, val));
                    Ok(())
                })();
                (r,)
            },
        )?
        .func_wrap_data("[method]fields.entries", |t: &mut T, (f,): (Borrow<Fields>,)| {
            let e = t.wasi().http.fields.get(f.rep()).map(|f| f.entries.clone());
            (e.unwrap_or_default(),)
        })?
        .func_wrap_data("[method]fields.clone", |t: &mut T, (f,): (Borrow<Fields>,)| {
            let h = &mut t.wasi().http;
            let e = h.fields.get(f.rep()).map(|f| f.entries.clone());
            (h.new_fields(e.unwrap_or_default(), false),)
        })?;

    // outgoing-request
    fn req<T: WasiView>(t: &mut T, r: &Borrow<OutgoingRequest>) -> Rc<RefCell<Exchange>> {
        t.wasi().http.requests.get(r.rep()).unwrap().clone()
    }
    types
        .resource::<OutgoingRequest>("outgoing-request", |t: &mut T, rep| {
            t.wasi().http.requests.remove(rep);
        })?
        .func_wrap_data(
            "[constructor]outgoing-request",
            |t: &mut T, (headers,): (Resource<Fields>,)| {
                let h = &mut t.wasi().http;
                let headers = h.fields.remove(headers.rep()).unwrap_or_default().entries;
                let ex = Exchange {
                    method: Method::Get,
                    scheme: None,
                    authority: None,
                    path: None,
                    headers,
                    body: Vec::new(),
                    body_state: BodyState::NotTaken,
                    handled: false,
                    timeout_ms: None,
                    sent: None,
                    response_taken: false,
                };
                (Resource::<OutgoingRequest>::new_own(
                    h.requests.insert(Rc::new(RefCell::new(ex))),
                ),)
            },
        )?
        .func_wrap_data(
            "[method]outgoing-request.body",
            |t: &mut T, (r,): (Borrow<OutgoingRequest>,)| {
                let ex = req(t, &r);
                if ex.borrow().body_state != BodyState::NotTaken {
                    return (Err(()),);
                }
                ex.borrow_mut().body_state = BodyState::Open;
                let rep = t.wasi().http.bodies.insert(ex);
                (Ok(Resource::<OutgoingBody>::new_own(rep)),)
            },
        )?
        .func_wrap_data(
            "[method]outgoing-request.method",
            |t: &mut T, (r,): (Borrow<OutgoingRequest>,)| (req(t, &r).borrow().method.clone(),),
        )?
        .func_wrap_data(
            "[method]outgoing-request.set-method",
            |t: &mut T, (r, m): (Borrow<OutgoingRequest>, Method)| {
                let ok = match &m {
                    Method::Other(s) => !s.is_empty() && check_name(s).is_ok(),
                    _ => true,
                };
                if ok {
                    req(t, &r).borrow_mut().method = m;
                }
                (if ok { Unit::Ok(()) } else { Err(()) },)
            },
        )?
        .func_wrap_data(
            "[method]outgoing-request.path-with-query",
            |t: &mut T, (r,): (Borrow<OutgoingRequest>,)| (req(t, &r).borrow().path.clone(),),
        )?
        .func_wrap_data(
            "[method]outgoing-request.set-path-with-query",
            |t: &mut T, (r, p): (Borrow<OutgoingRequest>, Option<String>)| {
                req(t, &r).borrow_mut().path = p;
                (Unit::Ok(()),)
            },
        )?
        .func_wrap_data(
            "[method]outgoing-request.scheme",
            |t: &mut T, (r,): (Borrow<OutgoingRequest>,)| (req(t, &r).borrow().scheme.clone(),),
        )?
        .func_wrap_data(
            "[method]outgoing-request.set-scheme",
            |t: &mut T, (r, s): (Borrow<OutgoingRequest>, Option<Scheme>)| {
                req(t, &r).borrow_mut().scheme = s;
                (Unit::Ok(()),)
            },
        )?
        .func_wrap_data(
            "[method]outgoing-request.authority",
            |t: &mut T, (r,): (Borrow<OutgoingRequest>,)| {
                (req(t, &r).borrow().authority.clone(),)
            },
        )?
        .func_wrap_data(
            "[method]outgoing-request.set-authority",
            |t: &mut T, (r, a): (Borrow<OutgoingRequest>, Option<String>)| {
                req(t, &r).borrow_mut().authority = a;
                (Unit::Ok(()),)
            },
        )?
        .func_wrap_data(
            "[method]outgoing-request.headers",
            |t: &mut T, (r,): (Borrow<OutgoingRequest>,)| {
                let entries = req(t, &r).borrow().headers.clone();
                (t.wasi().http.new_fields(entries, true),)
            },
        )?;

    // request-options: [connect, first-byte, between-bytes] timeouts (ns).
    types.resource::<RequestOptions>("request-options", |t: &mut T, rep| {
        t.wasi().http.options.remove(rep);
    })?;
    types.func_wrap_data("[constructor]request-options", |t: &mut T, (): ()| {
        (Resource::<RequestOptions>::new_own(t.wasi().http.options.insert([None; 3])),)
    })?;
    for (i, name) in ["connect-timeout", "first-byte-timeout", "between-bytes-timeout"]
        .into_iter()
        .enumerate()
    {
        types
            .func_wrap_data(
                &format!("[method]request-options.{name}"),
                move |t: &mut T, (o,): (Borrow<RequestOptions>,)| {
                    (t.wasi().http.options.get(o.rep()).and_then(|o| o[i]),)
                },
            )?
            .func_wrap_data(
                &format!("[method]request-options.set-{name}"),
                move |t: &mut T, (o, d): (Borrow<RequestOptions>, Option<u64>)| {
                    if let Some(o) = t.wasi().http.options.get_mut(o.rep()) {
                        o[i] = d;
                    }
                    (Unit::Ok(()),)
                },
            )?;
    }

    // outgoing-body
    types
        .resource::<OutgoingBody>("outgoing-body", |t: &mut T, rep| {
            // Dropped without `finish`: the request is abandoned.
            if let Some(ex) = t.wasi().http.bodies.remove(rep) {
                ex.borrow_mut().body_state = BodyState::Dropped;
            }
        })?
        .func_wrap_data(
            "[method]outgoing-body.write",
            |t: &mut T, (b,): (Borrow<OutgoingBody>,)| {
                let w = t.wasi();
                let ex = w.http.bodies.get(b.rep()).unwrap().clone();
                let rep = w.outputs.insert(Output::Http(ex)) + FIRST_STREAM;
                (Ok::<_, ()>(Resource::<OutputStream>::new_own(rep)),)
            },
        )?
        .func_wrap_data(
            "[static]outgoing-body.finish",
            |t: &mut T, (b, trailers): (Resource<OutgoingBody>, Option<Resource<Fields>>)| {
                let h = &mut t.wasi().http;
                if let Some(tr) = trailers {
                    h.fields.remove(tr.rep());
                }
                let Some(ex) = h.bodies.remove(b.rep()) else {
                    return (Err(ErrorCode::internal("unknown outgoing-body")),);
                };
                let mut ex = ex.borrow_mut();
                ex.body_state = BodyState::Finished;
                if ex.ready_to_send() {
                    ex.send();
                }
                (Ok::<(), ErrorCode>(()),)
            },
        )?;

    // future-incoming-response
    types
        .resource::<FutureIncomingResponse>("future-incoming-response", |t: &mut T, rep| {
            t.wasi().http.futures.remove(rep);
        })?
        .func_wrap_data(
            "[method]future-incoming-response.subscribe",
            |t: &mut T, (f,): (Borrow<FutureIncomingResponse>,)| {
                let w = t.wasi();
                let ex = w.http.futures.get(f.rep()).unwrap().clone();
                let poll = match &ex.borrow().sent {
                    Some(Ok(p)) => Poll::Waiting(p.clone()),
                    // Not sent (body unfinished) or failed: `get` answers now.
                    _ => Poll::Ready,
                };
                (w.new_poll(poll),)
            },
        )?
        .func_wrap_data(
            "[method]future-incoming-response.get",
            |t: &mut T, (f,): (Borrow<FutureIncomingResponse>,)| -> (FutureResponse,) {
                let h = &mut t.wasi().http;
                let ex = h.futures.get(f.rep()).unwrap().clone();
                let mut ex = ex.borrow_mut();
                if ex.response_taken {
                    return (Some(Err(())),);
                }
                let outcome = match &ex.sent {
                    None => Err(match ex.body_state {
                        BodyState::Dropped => {
                            ErrorCode::internal("outgoing-body was dropped without finish")
                        }
                        _ => ErrorCode::internal(
                            "finish the outgoing-body before waiting for the response \
                             (browsers can't stream request bodies)",
                        ),
                    }),
                    Some(Err(e)) => Err(e.clone()),
                    Some(Ok(p)) => match p.take() {
                        None => return (None,),
                        Some(Err(e)) => Err(error_from_js(&e)),
                        Some(Ok(resp)) => {
                            let status = js_sys::Reflect::get(&resp, &"status".into())
                                .ok()
                                .and_then(|s| s.as_f64())
                                .unwrap_or(0.0) as u16;
                            let headers = response_headers(&resp);
                            Ok(Resource::new_own(h.responses.insert(InResponse {
                                status,
                                headers,
                                response: Some(resp),
                            })))
                        }
                    },
                };
                ex.response_taken = true;
                (Some(Ok(outcome)),)
            },
        )?;

    // incoming-response
    types
        .resource::<IncomingResponse>("incoming-response", |t: &mut T, rep| {
            t.wasi().http.responses.remove(rep);
        })?
        .func_wrap_data(
            "[method]incoming-response.status",
            |t: &mut T, (r,): (Borrow<IncomingResponse>,)| {
                (t.wasi().http.responses.get(r.rep()).map_or(0, |r| r.status),)
            },
        )?
        .func_wrap_data(
            "[method]incoming-response.headers",
            |t: &mut T, (r,): (Borrow<IncomingResponse>,)| {
                let h = &mut t.wasi().http;
                let e = h.responses.get(r.rep()).map(|r| r.headers.clone());
                (h.new_fields(e.unwrap_or_default(), true),)
            },
        )?
        .func_wrap_data(
            "[method]incoming-response.consume",
            |t: &mut T, (r,): (Borrow<IncomingResponse>,)| {
                let h = &mut t.wasi().http;
                match h.responses.get_mut(r.rep()).and_then(|r| r.response.take()) {
                    Some(resp) => (Ok(Resource::<IncomingBody>::new_own(
                        h.in_bodies.insert(Some(resp)),
                    )),),
                    None => (Err(()),),
                }
            },
        )?;

    // incoming-body
    types
        .resource::<IncomingBody>("incoming-body", |t: &mut T, rep| {
            t.wasi().http.in_bodies.remove(rep);
        })?
        .func_wrap_data(
            "[method]incoming-body.stream",
            |t: &mut T, (b,): (Borrow<IncomingBody>,)| {
                let w = t.wasi();
                match w.http.in_bodies.get_mut(b.rep()).and_then(Option::take) {
                    Some(resp) => {
                        let rep = w.inputs.insert(Input::Http(BodyReader::new(&resp)));
                        (Ok(Resource::<InputStream>::new_own(rep + FIRST_STREAM)),)
                    }
                    None => (Err(()),),
                }
            },
        )?
        .func_wrap_data(
            "[static]incoming-body.finish",
            |t: &mut T, (b,): (Resource<IncomingBody>,)| {
                let h = &mut t.wasi().http;
                h.in_bodies.remove(b.rep());
                (Resource::<FutureTrailers>::new_own(h.trailers.insert(())),)
            },
        )?;

    // future-trailers: browsers don't expose trailers.
    types
        .resource::<FutureTrailers>("future-trailers", |t: &mut T, rep| {
            t.wasi().http.trailers.remove(rep);
        })?
        .func_wrap_data(
            "[method]future-trailers.subscribe",
            |t: &mut T, (_f,): (Borrow<FutureTrailers>,)| (t.wasi().new_poll(Poll::Ready),),
        )?
        .func_wrap_data(
            "[method]future-trailers.get",
            |_: &mut T, (_f,): (Borrow<FutureTrailers>,)| -> (FutureTrailersResult,) {
                (Some(Ok(Ok(None))),)
            },
        )?;

    // Server-side resources: types only.
    types
        .resource::<IncomingRequest>("incoming-request", |_, _| {})?
        .resource::<ResponseOutparam>("response-outparam", |_, _| {})?
        .resource::<OutgoingResponse>("outgoing-response", |_, _| {})?
        .func_wrap_data(
            "http-error-code",
            |_: &mut T, (_e,): (Borrow<IoError>,)| (None::<ErrorCode>,),
        )?;

    linker.instance(&iface("http/outgoing-handler"))?.func_wrap_data(
        "handle",
        |t: &mut T, (r, opts): (Resource<OutgoingRequest>, Option<Resource<RequestOptions>>)| {
            let h = &mut t.wasi().http;
            let Some(ex) = h.requests.remove(r.rep()) else {
                return (Err(ErrorCode::internal("unknown outgoing-request")),);
            };
            if let Some(o) = opts.and_then(|o| h.options.remove(o.rep())) {
                // The connect and first-byte timeouts both bound the time
                // until `fetch` resolves.
                ex.borrow_mut().timeout_ms = o[..2].iter().flatten().min().map(|&ns| ns as f64 / 1e6);
            }
            {
                let mut e = ex.borrow_mut();
                e.handled = true;
                if e.ready_to_send() {
                    e.send();
                }
            }
            if let Some(Err(e)) = &ex.borrow().sent {
                return (Err(e.clone()),);
            }
            (Ok(Resource::<FutureIncomingResponse>::new_own(h.futures.insert(ex.clone()))),)
        },
    )?;
    Ok(())
}

