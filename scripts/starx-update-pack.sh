#!/bin/bash
# starx-update-pack.sh -- make the next signed update bundle (WSL side of publishing).
#
#   starx-update-pack.sh --init [--bin PATH]       one time: make the signing key (if there is none), put the tool where this
#                                                  script finds it, write the public key beside it. Prints the PUBLIC key and
#                                                  its fingerprint; the secret is never printed.
#   starx-update-pack.sh STAGE_DIR NAME [NOTE]     pack every file under STAGE_DIR (paths relative to /, e.g.
#                                                  STAGE_DIR/usr/bin/starx-shell) as bundle NAME, signed, with the next
#                                                  version number. Prints "BUNDLE <path>" and "VERSION <n>".
#
# Where things live (override with the variables):
#   STARX_UPDATE_HOME   ~/.starx-update          the signing key (signing.key, mode 600), the version counter, the tool
#   STARX_UPDATE_OUT    <OrbitPC>/updates        finished bundles are kept here, one file per update, as a history
#
# The signing key stays in WSL's own disk (not under /mnt/c, where file modes mean nothing) and is read by nothing but
# `starx-update pack`. A machine only accepts bundles signed with the key whose public half is in its image
# (/etc/starx/update.pub), so losing this key means building a new image with a new public key -- keep a copy somewhere
# only you can read.
#
# The version is a number that only goes up: a machine refuses any bundle whose version is not higher than the last one it
# applied, so an old bundle that is replayed does nothing. The counter is advanced only after a bundle has been written.
set -euo pipefail

HOME_DIR="${STARX_UPDATE_HOME:-$HOME/.starx-update}"
KEY="$HOME_DIR/signing.key"
BIN="$HOME_DIR/bin/starx-update"
OUT="${STARX_UPDATE_OUT:-/mnt/c/Users/Stormblazer/Documents/Projects/OrbitPC/updates}"
COUNTER="$HOME_DIR/version"

if [ "${1:-}" = "--init" ]; then
  shift
  SRC="${2:-}"
  [ "${1:-}" = "--bin" ] && SRC="$2"
  [ -n "$SRC" ] || SRC="$HOME/.cache/starx-next/target/x86_64-unknown-linux-musl/release/starx-update"
  [ -x "$SRC" ] || { echo "no starx-update program at $SRC (build it: cargo build --release --target x86_64-unknown-linux-musl -p starx-update)"; exit 2; }
  mkdir -p "$HOME_DIR/bin"; chmod 700 "$HOME_DIR"
  install -m755 "$SRC" "$BIN"
  if [ ! -f "$KEY" ]; then "$BIN" keygen "$KEY"; else echo "signing key already exists ($KEY); not touched"; fi
  "$BIN" pubkey "$KEY" > "$HOME_DIR/update.pub"
  chmod 644 "$HOME_DIR/update.pub"
  echo "public key written to $HOME_DIR/update.pub (this is what goes into the image as /etc/starx/update.pub)"
  [ -f "$COUNTER" ] || echo 0 > "$COUNTER"
  exit 0
fi

STAGE="${1:?usage: starx-update-pack.sh STAGE_DIR NAME [NOTE]   (or --init)}"
NAME="${2:?a name for the bundle}"
NOTE="${3:-}"
[ -d "$STAGE" ] || { echo "no such folder: $STAGE"; exit 2; }
[ -f "$KEY" ] || { echo "no signing key at $KEY -- run: $0 --init"; exit 2; }
[ -x "$BIN" ] || { echo "no starx-update program at $BIN -- run: $0 --init"; exit 2; }
case "$NAME" in *[!A-Za-z0-9._-]*|"") echo "the name may only hold letters, digits, . _ -"; exit 2;; esac
mkdir -p "$OUT"

(
  flock -x 9
  last=$(cat "$COUNTER" 2>/dev/null || echo 0)
  next=$((last + 1))
  file="$OUT/${NAME}-v${next}.starxup"
  [ ! -e "$file" ] || { echo "$file already exists"; exit 2; }
  "$BIN" pack --key "$KEY" --name "$NAME" --version "$next" --created "$(date -u +%FT%TZ)" --note "$NOTE" --from "$STAGE" -o "$file"
  echo "$next" > "$COUNTER.tmp" && mv "$COUNTER.tmp" "$COUNTER"
  echo "VERSION $next"
  echo "BUNDLE $file"
) 9>"$HOME_DIR/.lock"
