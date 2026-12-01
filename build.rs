//! Compiles the WAT sources the library embeds.
fn main() {
    let src = "src/web/compile/fact/transcoders.wat";
    println!("cargo:rerun-if-changed={src}");
    let wasm = wat::parse_file(src).unwrap_or_else(|e| panic!("{src}: {e}"));
    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("transcoders.wasm");
    std::fs::write(out, wasm).unwrap();
}
