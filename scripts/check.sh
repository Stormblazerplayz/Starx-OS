#!/usr/bin/env bash
# Everything that can be checked without booting anything. Seconds, not minutes.
#
# The VM modes in vm-test.py are the real net, and they cost a boot each. This
# is what runs before them: the faults it catches are the ones that otherwise
# surface minutes later wearing someone else's clothes -- a syntax error inside
# an embedded probe reads as a broken compositor, a CRLF in a build script
# reads as a missing file, a stale assertion reads as a regression.
#
#   bash scripts/check.sh
#
# Exits non-zero if anything failed, and says what.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT" || exit 1

FAILED=0
step() { printf '\n\033[1;36m>> %s\033[0m\n' "$*"; }
bad() { printf '\033[1;31m   %s\033[0m\n' "$*"; FAILED=1; }
ok() { printf '   %s\n' "$*"; }

# ------------------------------------------------------------------- rust
step "Building and testing the workspace"
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/starx/target}"
if ! cargo test --workspace 2>&1 | tail -25; then
    bad "cargo test failed"
else
    ok "tests pass"
fi

# ------------------------------------------------------------------ shell
# Every shell script parses. `bash -n` will not find a logic error but it does
# find the thing that actually happens: an edit that lost a `fi`, or a file
# saved with CRLF line endings, which makes every line end in a character bash
# treats as part of the command and produces errors that name the wrong thing.
step "Parsing the shell scripts"
for f in iso/*.sh scripts/*.sh; do
    [ -f "$f" ] || continue
    if grep -q $'\r' "$f"; then
        bad "$f has CRLF line endings"
        continue
    fi
    if ! bash -n "$f" 2>/dev/null; then
        bad "$f does not parse"
        bash -n "$f" 2>&1 | head -3 | sed 's/^/      /'
    fi
done
[ "$FAILED" = 0 ] && ok "$(ls iso/*.sh scripts/*.sh 2>/dev/null | grep -c .) scripts parse"

# ----------------------------------------------------------------- python
step "Parsing the python"
for f in scripts/*.py iso/*.py; do
    [ -f "$f" ] || continue
    if ! python3 -c "import ast,sys; ast.parse(open(sys.argv[1],encoding='utf-8').read())" "$f" 2>/dev/null; then
        bad "$f does not parse"
        python3 -c "import ast,sys; ast.parse(open(sys.argv[1],encoding='utf-8').read())" "$f" 2>&1 | tail -3 | sed 's/^/      /'
    fi
done

# ------------------------------------------------------------------ probes
# The layer no other check reaches: python written inside a shell command
# inside a python byte string, sent over a serial console.
step "Compiling the probes inside vm-test.py"
if ! python3 scripts/check-probes.py; then
    bad "a probe does not compile"
fi

# ---------------------------------------------------------- agent machines
# Everything about a computer per agent that does not need one booted: what the
# image does differently, and the host tool against a real starx-agent.
step "Agent machines"
if out=$(sh iso/test-starx-machine.sh); then ok "boot support: $out"; else bad "iso/test-starx-machine.sh failed"; echo "$out" | sed 's/^/      /'; fi
if out=$(python3 scripts/test-starx-agents.py 2>&1); then
    ok "host tool: $(echo "$out" | grep '^Ran'), $(echo "$out" | tail -1)"
else
    bad "scripts/test-starx-agents.py failed"
    echo "$out" | tail -25 | sed 's/^/      /'
fi

# ------------------------------------------------------------------- done
echo
if [ "$FAILED" = 0 ]; then
    printf '\033[1;32mall clear\033[0m — now run the VM modes: python3 scripts/vm-test.py live\n'
else
    printf '\033[1;31msomething is wrong, see above\033[0m\n'
fi
exit "$FAILED"
