//! Blocks on timers with plain std APIs. In the browser this must suspend
//! (JSPI) rather than freeze the page.
use std::time::{Duration, Instant};

fn main() {
    let start = Instant::now();
    for i in 1..=3 {
        std::thread::sleep(Duration::from_millis(25));
        println!("tick {i} at {} ms", start.elapsed().as_millis());
    }
    println!("slept_ms={}", start.elapsed().as_millis());
}
