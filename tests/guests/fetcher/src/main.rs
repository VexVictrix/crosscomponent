//! A small wasm32-wasip2 command for the wasi:http tests.
//!
//!     fetcher get URL           GET URL, print status, content-type and body
//!     fetcher post URL BODY     POST BODY to URL (body written after `handle`)
//!
//! Prints `status=`, `content-type=`, `body=` lines, or `error=<code>` and
//! exits with 2 when the request fails.
use wasip2::http::outgoing_handler;
use wasip2::http::types::{Fields, IncomingBody, Method, OutgoingBody, OutgoingRequest, Scheme};
use wasip2::io::streams::StreamError;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [_, "get", url] => fetch(Method::Get, url, None),
        [_, "post", url, body] => fetch(Method::Post, url, Some(body.as_bytes())),
        _ => {
            eprintln!("usage: fetcher get URL | post URL BODY");
            std::process::exit(1);
        }
    }
}

fn fail(msg: impl std::fmt::Debug) -> ! {
    println!("error={msg:?}");
    std::process::exit(2);
}

fn fetch(method: Method, url: &str, body: Option<&[u8]>) {
    let (scheme, rest) = match url.split_once("://") {
        Some(("http", r)) => (Scheme::Http, r),
        Some(("https", r)) => (Scheme::Https, r),
        _ => fail("bad url"),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };

    let headers = Fields::new();
    if let Some(b) = body {
        headers.append("content-type", b"text/plain").unwrap();
        // Browsers forbid setting it (and compute it themselves).
        let _ = headers.append("content-length", b.len().to_string().as_bytes());
    }
    headers.append("x-fetcher", b"1").unwrap();
    let req = OutgoingRequest::new(headers);
    req.set_method(&method).unwrap();
    req.set_scheme(Some(&scheme)).unwrap();
    req.set_authority(Some(authority)).unwrap();
    req.set_path_with_query(Some(path)).unwrap();

    // For POST, take the body before `handle` and write it afterwards, the
    // usual streaming order.
    let out_body = body.map(|_| req.body().unwrap());
    let future = match outgoing_handler::handle(req, None) {
        Ok(f) => f,
        Err(e) => fail(e),
    };
    if let (Some(ob), Some(bytes)) = (out_body, body) {
        let stream = ob.write().unwrap();
        for chunk in bytes.chunks(4096) {
            stream.blocking_write_and_flush(chunk).unwrap();
        }
        drop(stream);
        OutgoingBody::finish(ob, None).unwrap();
    }

    future.subscribe().block();
    let resp = match future.get().expect("ready after block") {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => fail(e),
        Err(()) => fail("response taken twice"),
    };
    println!("status={}", resp.status());
    let ct = resp.headers().get("content-type");
    if let Some(v) = ct.first() {
        println!("content-type={}", String::from_utf8_lossy(v));
    }

    let incoming = resp.consume().unwrap();
    let stream = incoming.stream().unwrap();
    let mut bytes = Vec::new();
    loop {
        match stream.blocking_read(65536) {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(StreamError::Closed) => break,
            Err(StreamError::LastOperationFailed(e)) => fail(e.to_debug_string()),
        }
    }
    drop(stream);
    let _ = IncomingBody::finish(incoming);
    println!("body-len={}", bytes.len());
    println!("body={}", String::from_utf8_lossy(&bytes));
}
