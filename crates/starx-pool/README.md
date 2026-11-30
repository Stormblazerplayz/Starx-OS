# starx-pool

RAM and device memory counted as one number, honestly. std only, ~580 KB static.

```
starx-pool                      the pool, in words
starx-pool --explain            and why each graphics adapter is or is not counted
starx-pool --json               the same, for a program (the agent's `pool` op returns this)
starx-pool fit MODEL.gguf       does it fit; where does each part go
starx-pool clients              what each process holds on a graphics card
starx-pool capture              the files it read, to look at on another machine (--dump FILE replays it)
starx-pool selftest             the arithmetic against what llama.cpp logged
```

Exit status: 0 fine (for `fit`: it fits), 3 does not fit, 2 usage or error.

## What "one pool" means here

There is no software that makes a discrete card's memory and RAM one memory. The card's
VRAM is behind PCIe; the CPU reaches it 10-30x slower than the card does. What *is* true is
that a model can be spread across both, and that one number should say how much a load can
plan on. So:

* **nominal** = RAM + the VRAM of every *discrete* card. The spec-sheet sum. Not capacity.
* **usable** = (RAM available - reserve) + sum over cards of (VRAM free - reserve). What a
  load can plan on right now. The reserve scales with the machine: 8% of RAM (48 MiB to
  2 GiB) and 12.5% of a card (128 MiB to 1 GiB).

A graphics adapter is one of:

| kind | memory | in the pool |
|---|---|---|
| discrete | chips of its own behind PCIe | **added** |
| integrated | a slice of the same DRAM as RAM | not added: already counted in RAM |
| virtual | an emulated adapter in a VM (vmwgfx, virtio-gpu, simpledrm, vboxvideo, bochs, hyperv, DisplayLink) | not added |
| unclassified | the kernel does not say which | **not added**, listed with how to tell it |

The kernel does not print "discrete". The pool uses what it does print: `lmem_total_bytes`
(i915 on cards with local memory), and amdgpu's CPU-visible window being smaller than its
VRAM (the rest is behind PCIe). Anything else is `unclassified` and counts as zero until
`/etc/starx/pool.conf` says `gpu.<card or pci address> = discrete`. Under-reporting loads
less than the machine has; over-reporting loads a model that thrashes.

Every read is a counter the kernel keeps. No device node is opened, no ioctl is issued, no
graphics API is started: reading the pool loads nothing onto a GPU and starts no work on it.
(A driver is free to wake a runtime-suspended card to answer a sysfs read; none is known to,
and this has not been tried on real hardware. `--no-gpu` leaves the adapters out entirely.)

## fit

`fit` reads only the header of a GGUF file and does arithmetic.

* `starx-infer` estimate: weights + key/value cache (`2 * layers * ctx * kv_dim * 4`) +
  scratch + the process (3 MiB + 400 B per vocabulary token). Calibrated against what
  starx-infer really held on Tiny 1.1 and 1.2 (estimate 1.08x and 1.12x of resident, on
  purpose a little high: the untouched rows of the embedding table are counted).
* llama.cpp-style placement: `llamacpp_fit` is a port of the crew's calculator. It reproduces
  what llama.cpp logged for qwen3-coder:30b at ctx 4096 and 16384 and lfm2.5:8b at 65536 on the
  Arc A580 (card weights to 0.02 and 1.0 MiB, cache exact, RAM mapping within -3.6%). The
  Rust GGUF reader and role classifier agree with the Python reader on the real tensor tables.

## Tests

```
wsl -d Ubuntu -- nice -n 19 bash crates/starx-pool/tests/build.sh      # 48 unit tests + 3 replayed captures + release build
cargo test --target x86_64-unknown-linux-musl -- --ignored            # + 2 against the real model files (Tiny GGUFs, Ollama blobs)
python3 crates/starx-pool/tests/mutate.py                                  # 29 one-line breaks of a COPY of the crate; every one must be caught
```

`tests/fixtures/*.dump` are real captures (`starx-pool capture`): a Starx Lite 0.2 guest and the
WSL2 VM of the development PC.

Not validated: any discrete-GPU probe on real hardware (the fixtures are modelled on the
kernel documentation, and named as such), a CPU-only llama.cpp load (no log exists), the
per-token read figures as speed (they are bytes, not tokens per second).
