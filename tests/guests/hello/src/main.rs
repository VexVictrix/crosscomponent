//! A plain Rust std program built for wasm32-wasip2. Exercises the WASI
//! surface std uses at startup and for common operations.
use std::collections::HashMap;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn main() {
    println!("hello from wasm32-wasip2");

    let args: Vec<String> = std::env::args().collect();
    println!("args={}", args.len());

    let sum: u32 = (1..=10).sum();
    println!("sum={sum}");

    // HashMap seeds its hasher from wasi:random.
    let mut m = HashMap::new();
    m.insert("answer", 42);
    println!("map={}", m["answer"]);

    let start = Instant::now();
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    println!("clock_ok={}", secs > 1_600_000_000 && start.elapsed().as_secs() < 60);

    let text: String = ["héllo", " ", "wörld", " 🌍"].concat();
    println!("{text}");

    eprintln!("this goes to stderr");
}
