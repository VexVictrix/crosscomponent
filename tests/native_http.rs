//! `wasi:http/outgoing-handler` on the native backend (wasmtime-wasi-http),
//! against a tiny echo server on localhost. The browser version is in
//! `tests/web_wasi.rs`.
#![cfg(not(target_arch = "wasm32"))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

use crosscomponent::wasi::{self, WasiCtx};
use crosscomponent::{Component, Config, Engine, Error, Linker, Store};

const FETCHER: &[u8] = include_bytes!("fixtures/fetcher_wasip2.wasm");

/// Serve forever on a free port; every response echoes the request line,
/// the `x-fetcher` header and the body.
fn echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let (mut len, mut marker) = (0usize, String::new());
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                let (k, v) = line.split_once(':').unwrap();
                match k.to_ascii_lowercase().as_str() {
                    "content-length" => len = v.trim().parse().unwrap(),
                    "x-fetcher" => marker = v.trim().to_string(),
                    _ => {}
                }
            }
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            let mut parts = request_line.split_whitespace();
            let reply = format!(
                "method={} path={} x-fetcher={marker} body={}",
                parts.next().unwrap(),
                parts.next().unwrap(),
                String::from_utf8_lossy(&body)
            );
            let mut conn = conn;
            write!(
                conn,
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    port
}

/// Run the fetcher guest with `args`; returns its exit result and output.
async fn fetch(args: &[&str]) -> (Result<(), Error>, String) {
    let engine = Engine::new(&Config::default()).unwrap();
    let c = Component::new(&engine, FETCHER).unwrap();
    let mut store = Store::new(&engine, WasiCtx::capturing());
    store.data_mut().args = std::iter::once("fetcher")
        .chain(args.iter().copied())
        .map(String::from)
        .collect();
    let mut linker = Linker::new(&engine);
    wasi::add_to_linker(&mut linker).unwrap();
    wasi::http::add_to_linker(&mut linker).unwrap();
    let inst = linker.instantiate_async(&mut store, &c).await.unwrap();
    let run_name = c
        .exports()
        .into_iter()
        .map(|(n, _)| n)
        .find(|n| n.starts_with("wasi:cli/run@") && n.ends_with("#run"))
        .unwrap();
    let run = inst
        .get_typed_func::<(), (Result<(), ()>,)>(&mut store, &run_name)
        .unwrap();
    let r = run.call_async(&mut store, ()).await.map(|_| ());
    eprintln!("guest output:\n{}", store.data().captured());
    (r, store.data().captured())
}

#[tokio::test]
async fn get_and_post() {
    let port = echo_server();
    let (r, out) = fetch(&["get", &format!("http://127.0.0.1:{port}/hello?x=1")]).await;
    r.unwrap();
    assert!(out.contains("status=200"), "{out}");
    assert!(out.contains("content-type=text/plain"), "{out}");
    assert!(out.contains("body=method=GET path=/hello?x=1 x-fetcher=1 body=\n"), "{out}");

    let big = "é".repeat(10_000);
    let (r, out) = fetch(&["post", &format!("http://127.0.0.1:{port}/echo"), &big]).await;
    r.unwrap();
    assert!(out.contains(&format!("body=method=POST path=/echo x-fetcher=1 body={big}")), "{out}");
}

#[tokio::test]
async fn closed_port_is_connection_refused() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let (r, out) = fetch(&["get", &format!("http://127.0.0.1:{port}/")]).await;
    assert!(matches!(r, Err(Error::Exit(2))), "{r:?}");
    assert!(out.contains("error=ErrorCode::ConnectionRefused"), "{out}");
}
