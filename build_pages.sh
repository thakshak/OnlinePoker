#!/usr/bin/env bash
set -euo pipefail

cargo build --lib --target wasm32-unknown-unknown --release

rm -rf docs
mkdir -p docs
cp web/index.html web/styles.css web/app.js web/manifest.json web/sw.js web/icon-512.png docs/
cp target/wasm32-unknown-unknown/release/online_poker.wasm docs/online_poker.wasm
touch docs/.nojekyll

echo "GitHub Pages static site built in ./docs"
