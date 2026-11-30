#!/bin/bash
# Build starx-pool (static, musl) and run its unit tests. Offline.
#   wsl -d Ubuntu -- nice -n 19 bash <checkout>/crates/starx-pool/tests/build.sh [--no-test]
# The binary lands in <cache>/pool-target/x86_64-unknown-linux-musl/release/starx-pool, where the image scripts look for it:
#   Starx Lite's tree  -> ~/.cache/starx-lite-0.2     (lite/build-rootfs.sh installs it as /usr/bin/starx-pool)
#   Storm's Starx tree -> ~/.cache/starx              (iso/build-iso.sh installs it as /usr/bin/starx-pool)
# CARGO_TARGET_DIR in the environment wins.
set -e
source ~/.cargo/env 2>/dev/null || true
cd "$(dirname "$0")/.."
case "$(pwd)" in
    *StarxLite*) export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/starx-lite-0.2/pool-target}" ;;
    *)           export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/starx/pool-target}" ;;
esac
# 9p (/mnt/c) timestamps do not always move forward enough for cargo to see an
# edit; drop this crate's fingerprints so every build really rebuilds it.
rm -rf "$CARGO_TARGET_DIR"/x86_64-unknown-linux-musl/*/.fingerprint/starx-pool-* 2>/dev/null || true
if [ "$1" != "--no-test" ]; then
  cargo test --offline --target x86_64-unknown-linux-musl 2>&1 | grep -E '^(test |test result|error|warning|failures|---- )|panicked|-->|^\s+[|=]' | tail -150
fi
cargo build --release --offline --target x86_64-unknown-linux-musl 2>&1 | grep -v '^\s*$' | tail -30
BIN="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/starx-pool"
ls -la "$BIN"
file "$BIN" 2>/dev/null || true
