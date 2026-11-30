#!/usr/bin/env python3
"""Mutation check for crates/starx-pool: break one line at a time in a COPY of the crate and see whether a test notices.

A test suite that passes proves little until it has been seen to fail. Each mutant below is a plausible bug (a forgotten reserve,
a card counted that should not be, a copy of the tied embedding left out, a skip that re-reads a megabyte). A mutant that SURVIVES
means no test looks at that line, and the test gets written or the line gets explained.

The real crate is never edited: it is copied to ~/.cache/starx-lite-0.2/pool-mut and every mutant is applied there.
Usage: mutate.py [--only N,N,...]
"""
import os
import shutil
import subprocess
import sys
import time

SRC = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))     # the crate this file sits in (crates/starx-pool/tests/mutate.py)
WORK = os.path.expanduser("~/.cache/starx-lite-0.2/pool-mut")
TARGET = os.path.expanduser("~/.cache/starx-lite-0.2/pool-mut-target")

# (name, file, old, new)
M = [
    ("pool: usable RAM from MemFree instead of MemAvailable", "src/pool.rs", "self.ram.available.saturating_sub(self.ram_reserve())", "self.ram.free.saturating_sub(self.ram_reserve())"),
    ("pool: RAM reserve 80% instead of 8%", "src/pool.rs", "Reserve { ram_frac: 0.08,", "Reserve { ram_frac: 0.8,"),
    ("pool: nominal leaves the card out", "src/pool.rs", "self.ram.total + self.dev_total()", "self.ram.total"),
    ("pool: no reserve kept on a card", "src/pool.rs", "Some(f) => f.saturating_sub(self.reserve.dev(d.vram_total.unwrap_or(0))),", "Some(f) => f,"),
    ("pool: the cgroup limit is ignored", "src/pool.rs", "Some(c) => self.ram_usable().min(c.headroom()),", "Some(_) => self.ram_usable(),"),
    ("pool: every adapter counts as a card", "src/pool.rs", "self.devices.iter().filter(|d| d.adds_capacity())", "self.devices.iter()"),
    ("devices: a CPU-visible window as big as VRAM still means discrete", "src/devices.rs", "if vis < total {", "if vis <= total {"),
    ("devices: simple-framebuffer is not recognised as emulated", "src/devices.rs", '    "simple-framebuffer",\n', ""),
    ("devices: connectors are taken for adapters", "src/devices.rs", 'name.strip_prefix("card").map(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).unwrap_or(false)', 'name.starts_with("card")'),
    ("devices: GPU-time counters read as memory regions", "src/devices.rs", 'k.strip_prefix("drm-total-").filter(|r| !r.starts_with("cycles-"))', 'k.strip_prefix("drm-total-")'),
    ("devices: any memory window counts, not only prefetchable ones", "src/devices.rs", "if flags & MEM != 0 && flags & PREFETCH != 0 && end >= start {", "if flags & MEM != 0 && end >= start {"),
    ("devices: Intel local memory no longer makes a card discrete", "src/devices.rs", "if has_lmem {", "if false {"),
    ("devices: pool.conf cannot name a card by its cardN", "src/devices.rs", "self.map.iter().find(|(w, _)| w == card || Some(w.as_str()) == bdf)", "self.map.iter().find(|(w, _)| Some(w.as_str()) == bdf)"),
    ("fit: cache bytes per element 1 instead of 2", "src/fit.rs", "let budget = dev_free.saturating_sub(margin) as i128;\n    let kv = m.kv_bytes(ctx, 2);", "let budget = dev_free.saturating_sub(margin) as i128;\n    let kv = m.kv_bytes(ctx, 1);"),
    ("fit: the tied embedding is not copied to the card", "src/fit.rs", "if self.has_output { 0 } else { self.tok_embd }", "0"),
    ("fit: the fill skips a layer instead of stopping at it", "src/fit.rs", "if left - e < 0 {\n            break;\n        }", "if left - e < 0 {\n            continue;\n        }"),
    ("fit: scratch base 200 MiB instead of 217.4", "src/fit.rs", "(217.4 * MIB as f64) as u64", "(200.0 * MIB as f64) as u64"),
    ("fit: the partial step tries down and gate, not up and gate", "src/fit.rs", "for b in [nl.up, nl.gate] {", "for b in [nl.down, nl.gate] {"),
    ("fit: no 4% margin on the RAM mapping", "src/fit.rs", "pub const HOST_CORRECTION: f64 = 1.04;", "pub const HOST_CORRECTION: f64 = 1.0;"),
    ("fit: the infer cache counts keys only", "src/fit.rs", "let kv = 2 * layers * ctx * kv_dim * 4;", "let kv = layers * ctx * kv_dim * 4;"),
    ("fit: the infer context is not clamped to what the model was trained on", "src/fit.rs", "let ctx = ctx.clamp(1, trained);", "let ctx = ctx.max(1);"),
    ("fit: the cache forgets the value half of a head", "src/fit.rs", "* (self.key_len + self.val_len) as u64 * elem_bytes * ctx)", "* (self.key_len) as u64 * elem_bytes * ctx)"),
    ("fit: an attention layer is counted once per tensor", "src/fit.rs", '(tail.starts_with("attn_k.") || tail.starts_with("attn_k_")) && !m.attn_layers.contains(&l)', '(tail.starts_with("attn_k.") || tail.starts_with("attn_k_"))'),
    ("fit: the mapped span of overflowing layers is dropped", "src/fit.rs", "let span: u64 = layers[full..].iter().map(|&l| m.layers[l].dense).sum();", "let span: u64 = 0;"),
    ("gguf: a 4-byte element array is skipped as 8 bytes", "src/gguf.rs", "4..=6 => Some(4),", "4..=6 => Some(8),"),
    ("gguf: every skip seeks again (the minutes-long header read)", "src/gguf.rs", "if n <= 1 << 16 {", "if n <= 0 {"),
    ("meminfo: kB read as bytes", "src/meminfo.rs", 'Some("kB") => n.saturating_mul(1024),', 'Some("kB") => n,'),
    ("meminfo: the loosest cgroup limit wins instead of the tightest", "src/meminfo.rs", "c.headroom() < b.headroom()", "c.headroom() > b.headroom()"),
    ("json: a quote is not escaped", "src/json.rs", "'\"' => out.push_str(\"\\\\\\\"\"),", "'\"' => out.push('\"'),"),
]

only = None
if "--only" in sys.argv:
    only = {int(x) for x in sys.argv[sys.argv.index("--only") + 1].split(",")}

shutil.rmtree(WORK, ignore_errors=True)
# copyfile, not copy2: copy2 keeps the sources' OLD modification times, which are older than the artifacts a previous run left in TARGET,
# so cargo would call the copy up to date and run the last mutant's binary as the baseline (it did, once).
shutil.copytree(SRC, WORK, ignore=shutil.ignore_patterns("target"), copy_function=shutil.copyfile)
env = dict(os.environ, CARGO_TARGET_DIR=TARGET)
env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env["PATH"]


def run_tests(timeout):
    t = time.time()
    try:
        p = subprocess.run(["nice", "-n", "19", "cargo", "test", "--offline", "-j", "2", "-q"], cwd=WORK, env=env, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        return "timeout", time.time() - t, ""
    out = p.stdout + p.stderr
    if "error[" in out or "error: could not compile" in out:
        return "nocompile", time.time() - t, out
    if p.returncode != 0:
        return "failed", time.time() - t, out
    return "passed", time.time() - t, out


base, secs, out = run_tests(600)
print("baseline (unmutated copy): %s in %.0f s" % (base, secs), flush=True)
if base != "passed":
    print(out[-2000:])
    sys.exit(2)

results = []
for i, (name, rel, old, new) in enumerate(M, 1):
    if only and i not in only:
        continue
    path = os.path.join(WORK, rel)
    src = open(path, encoding="utf-8").read()
    n = src.count(old)
    if n != 1:
        print("%2d  INVALID  %s  (the old text occurs %d times in %s)" % (i, name, n, rel), flush=True)
        results.append((i, name, "invalid"))
        continue
    open(path, "w", encoding="utf-8", newline="\n").write(src.replace(old, new))
    try:
        verdict, secs, out = run_tests(240)
    finally:
        open(path, "w", encoding="utf-8", newline="\n").write(src)
    shown = {"failed": "caught", "nocompile": "DID NOT COMPILE", "timeout": "caught (timeout)", "passed": "SURVIVED"}[verdict]
    failing = ""
    if verdict == "failed":
        failing = ", ".join(sorted({l.split("::")[-1].split(" ")[0] for l in out.splitlines() if l.strip().startswith("---- ")}))[:150]
    print("%2d  %-16s %s   [%.0f s] %s" % (i, shown, name, secs, failing), flush=True)
    results.append((i, name, shown))

survived = [r for r in results if r[2] == "SURVIVED"]
bad = [r for r in results if r[2] in ("invalid", "DID NOT COMPILE")]
print("\n%d mutants run: %d caught, %d survived, %d invalid" % (len(results), len([r for r in results if r[2].startswith("caught")]), len(survived), len(bad)))
for r in survived:
    print("SURVIVED: %d %s" % (r[0], r[1]))
for r in bad:
    print("FIX THE MUTANT: %d %s (%s)" % (r[0], r[1], r[2]))
sys.exit(1 if survived or bad else 0)
