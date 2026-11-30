//! The arithmetic checked against what was logged, with no files: the same
//! vectors the unit tests pin, runnable on any machine by `starx-pool selftest`.
//!
//! A tool that sizes memory is only as good as the evidence that it sizes it
//! right, and the evidence has to be somewhere the person doing the sizing can
//! reach. In a guest with no model and no toolchain, this is it.

use crate::fit::{cpu_moe, llamacpp_fit, Mode};
use crate::fsx::MemFs;
use crate::pool::{snapshot, Options, Reserve, MIB};
use crate::specs;

pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

fn mib(b: u64) -> f64 {
    b as f64 / MIB as f64
}

fn check(out: &mut Vec<Check>, name: &str, ok: bool, detail: String) {
    out.push(Check { name: name.to_string(), ok, detail });
}

pub fn run() -> Vec<Check> {
    let mut out = Vec::new();

    // Ollama's runner, 2026-09-30 and 10-02, Arc A580 with 7327 MiB free.
    let qc = specs::qwen3_coder_30b();
    let p = llamacpp_fit(&qc, 4096, 7327 * MIB, 1024 * MIB);
    check(
        &mut out,
        "qwen3-coder:30b at 4096: card weights match the log (5608.42 MiB)",
        (mib(p.dev_weights) - 5608.42).abs() < 0.5,
        format!("predicted {:.2} MiB", mib(p.dev_weights)),
    );
    check(&mut out, "  cache (384.00 MiB)", mib(p.kv) == 384.0, format!("predicted {:.2} MiB", mib(p.kv)));
    check(&mut out, "  scratch (221.51 MiB)", (mib(p.compute) - 221.51).abs() < 0.2, format!("predicted {:.2} MiB", mib(p.compute)));
    let err = (mib(p.host_mapped) - 12936.43) / 12936.43 * 100.0;
    check(&mut out, "  RAM mapping within -4%..+1% of the log (12936.43 MiB)", (-4.0..=1.0).contains(&err), format!("{err:+.1}%"));

    let p = llamacpp_fit(&qc, 16384, 7327 * MIB, 1024 * MIB);
    check(
        &mut out,
        "qwen3-coder:30b at 16384: card weights match the log (4527.42 MiB)",
        (mib(p.dev_weights) - 4527.42).abs() < 1.5,
        format!("predicted {:.2} MiB", mib(p.dev_weights)),
    );
    check(&mut out, "  cache (1536.00 MiB)", mib(p.kv) == 1536.0, format!("predicted {:.2} MiB", mib(p.kv)));

    let lf = specs::lfm25_8b();
    let p = llamacpp_fit(&lf, 65536, 7327 * MIB, 1024 * MIB);
    check(
        &mut out,
        "lfm2.5:8b at 65536: fits whole, tied embedding copied (4908.87 MiB)",
        p.mode == Mode::AllOnDevice && (mib(p.dev_weights) - 4908.87).abs() < 0.5,
        format!("{:?}, predicted {:.2} MiB", p.mode, mib(p.dev_weights)),
    );

    let big = specs::qwen36_35b(13.7);
    let p = llamacpp_fit(&big, 16384, 7300 * MIB, 1024 * MIB);
    check(&mut out, "35B-A3B at 16k on 7300 MiB: 11 expert layers + 2 tensors on the card", (p.full_layers, p.partial) == (11, 2), format!("{} + {}", p.full_layers, p.partial));
    let busy = llamacpp_fit(&big, 32768, 3500 * MIB, 1024 * MIB);
    check(
        &mut out,
        "35B-A3B with a game holding the card: the fit lands on the all-experts-in-RAM shape",
        busy.full_layers == 0 && busy.dev_total == cpu_moe(&big, 32768).dev_total,
        format!("{} expert layers on the card, {:.2} GiB", busy.full_layers, mib(busy.dev_total) / 1024.0),
    );

    // The Windows gauge's pinned vector: usable 14,618 MiB, nominal 39.0 GiB.
    let fs = MemFs::new()
        .file("/proc/meminfo", &format!("MemTotal: {} kB\nMemAvailable: {} kB\n", 31849 * 1024, 10527 * 1024))
        .file("/sys/class/drm/card0/device/vendor", "0x8086\n")
        .link("/sys/class/drm/card0/device/driver", "i915")
        .file("/sys/class/drm/card0/lmem_total_bytes", &format!("{}\n", 8098 * MIB))
        .file("/sys/class/drm/card0/lmem_avail_bytes", &format!("{}\n", 7163 * MIB));
    match snapshot(&fs, &Options { gpu: true, reserve: Reserve::fixed(2048 * MIB, 1024 * MIB) }) {
        Ok(pool) => {
            check(&mut out, "pool: usable matches the Windows gauge's pinned 14,618 MiB", pool.usable() / MIB == 14618, format!("{} MiB", pool.usable() / MIB));
            check(&mut out, "pool: nominal is RAM plus the card (39,947 MiB)", pool.nominal() / MIB == 39947, format!("{} MiB", pool.nominal() / MIB));
        }
        Err(e) => check(&mut out, "pool: snapshot of a modelled machine", false, e),
    }
    out
}
