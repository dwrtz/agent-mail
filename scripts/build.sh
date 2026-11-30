#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
wasm-pack build crates/mail-web --release --target web --no-typescript --no-pack --locked
worker-build --release crates/mail-worker -- --locked
