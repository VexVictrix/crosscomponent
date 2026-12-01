#!/usr/bin/env bash
# Rebuild the guest components used by the browser tests.
# Requires: rustup target add wasm32-wasip2
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
(cd "$here/hello" && cargo build --release --target wasm32-wasip2)
cp "$here/hello/target/wasm32-wasip2/release/hello.wasm" "$here/../fixtures/hello_wasip2.wasm"
echo "wrote tests/fixtures/hello_wasip2.wasm"
