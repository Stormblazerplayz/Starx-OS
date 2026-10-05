#!/bin/bash
# Build starx-agent (static, musl) and run its unit tests. Offline.
#   wsl -d Ubuntu -- bash /mnt/c/Users/Stormblazer/Documents/Projects/Starx/crates/starx-agent/tests/build.sh [--no-test]
set -e
source ~/.cargo/env 2>/dev/null || true
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR=~/.cache/starx/agent-target
# Which build this is, in hello (the version alone does not change per build).
export STARX_AGENT_BUILD="$(git -C "$(pwd)" rev-parse --short HEAD 2>/dev/null || echo nogit)-$(date -u +%Y%m%d.%H%M)"
# 9p (/mnt/c) timestamps do not always move forward enough for cargo to see an
# edit; drop this crate's fingerprints so every build really rebuilds it.
rm -rf "$CARGO_TARGET_DIR"/x86_64-unknown-linux-musl/*/.fingerprint/starx-agent-* 2>/dev/null || true
cargo build --release --offline --target x86_64-unknown-linux-musl 2>&1 | grep -v '^\s*$' | tail -60
BIN="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/starx-agent"
ls -la "$BIN"
file "$BIN" 2>/dev/null || true
if [ "$1" != "--no-test" ]; then
  cargo test --offline --target x86_64-unknown-linux-musl 2>&1 | grep -E '^(test |test result|error|warning: unused|failures|---- )|panicked' | tail -80
fi
