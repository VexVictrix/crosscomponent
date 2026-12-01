#!/usr/bin/env bash
# Rebuild the guest components used by the browser tests.
# Requires: rustup target add wasm32-wasip2
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
for g in hello sleeper greeter big; do
  (cd "$here/$g" && cargo build --release --target wasm32-wasip2)
  cp "$here/$g/target/wasm32-wasip2/release/$g.wasm" "$here/../fixtures/${g}_wasip2.wasm"
  echo "wrote tests/fixtures/${g}_wasip2.wasm"
done
