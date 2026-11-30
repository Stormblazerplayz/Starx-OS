//! Putting the pool and a placement into words and into JSON.

use crate::devices::{Device, Kind};
use crate::fit::{InferMem, ModelParts, Placement, Verdict};
use crate::json::J;
use crate::pool::{fmt_bytes, Pool};

fn kind_phrase(d: &Device) -> String {
    match (d.kind, d.likely) {
        (Kind::Unclassified, Some(l)) => format!("unclassified (probably {})", l.word()),
        (k, _) => k.word().to_string(),
    }
}

fn short_why(d: &Device) -> &'static str {
    match d.kind {
        Kind::Virtual => "an emulated adapter: its memory is RAM",
        Kind::Integrated => "it shares system RAM",
        Kind::Unclassified => "not told apart from RAM yet (--explain says how)",
        Kind::Ignored => "set aside in pool.conf",
        Kind::Discrete => "usage not reported",
    }
}

pub fn pool_text(p: &Pool, explain: bool) -> String {
    let mut s = String::new();
    s.push_str(&format!("Memory pool   nominal {}   usable {}\n", fmt_bytes(p.nominal()), fmt_bytes(p.usable())));
    s.push_str(&format!(
        "  RAM         {} total   {} available, keeps {}   -> {} usable\n",
        fmt_bytes(p.ram.total),
        fmt_bytes(p.ram.available),
        fmt_bytes(p.ram_reserve()),
        fmt_bytes(p.ram_usable())
    ));
    for z in &p.zram {
        // A ratio of one page is not a ratio: show it once there is a megabyte to average over.
        let stored = match z.ratio() {
            Some(r) if z.orig >= crate::pool::MIB => format!("{} stored in {} ({r:.1}x)", fmt_bytes(z.orig), fmt_bytes(z.compressed)),
            Some(_) => format!("{} stored", fmt_bytes(z.orig)),
            None => "nothing stored".to_string(),
        };
        s.push_str(&format!("  {:<11} {} of compressed swap carved out of RAM, {}\n", z.device, fmt_bytes(z.disksize), stored));
    }
    if let Some(c) = &p.cgroup {
        s.push_str(&format!(
            "  cgroup      {} is limited to {}, {} in use -> {} left\n",
            c.path,
            fmt_bytes(c.max),
            fmt_bytes(c.current),
            fmt_bytes(c.headroom())
        ));
    }
    for d in &p.devices {
        if d.adds_capacity() {
            let total = d.vram_total.unwrap_or(0);
            let res = p.reserve.dev(total);
            match d.free() {
                Some(f) => s.push_str(&format!(
                    "  {:<11} {} {}  {} of its own memory   {} free, keeps {}   -> {} usable\n",
                    d.card,
                    d.name(),
                    d.kind.word(),
                    fmt_bytes(total),
                    fmt_bytes(f),
                    fmt_bytes(res),
                    fmt_bytes(f.saturating_sub(res))
                )),
                None => s.push_str(&format!(
                    "  {:<11} {} {}  {} of its own memory   use not reported -> 0 usable\n",
                    d.card,
                    d.name(),
                    d.kind.word(),
                    fmt_bytes(total)
                )),
            }
        } else {
            let size = match d.vram_total {
                Some(t) => format!("  {}", fmt_bytes(t)),
                None => String::new(),
            };
            s.push_str(&format!("  {:<11} {}  {}{}   not counted: {}\n", d.card, d.name(), kind_phrase(d), size, short_why(d)));
        }
        if explain {
            s.push_str(&format!("              driver {}{}\n", d.driver, d.bdf.as_ref().map(|b| format!(", pci {b}")).unwrap_or_default()));
            s.push_str(&format!("              {}\n", d.why));
            let mut facts = Vec::new();
            if let Some(v) = d.vram_total {
                facts.push(format!("memory {}", fmt_bytes(v)));
            }
            if let Some(v) = d.vis_vram_total {
                facts.push(format!("CPU-visible {}", fmt_bytes(v)));
            }
            if let Some(v) = d.gtt_total {
                facts.push(format!("system memory the GPU may map {}", fmt_bytes(v)));
            }
            if let Some(v) = d.aperture {
                facts.push(format!("largest PCI window {}", fmt_bytes(v)));
            }
            if !facts.is_empty() {
                s.push_str(&format!("              {}  (from {})\n", facts.join(", "), d.source));
            }
        }
    }
    if p.devices.is_empty() {
        s.push_str("  adapters    none found\n");
    }
    for n in &p.notes {
        s.push_str(&format!("  note: {n}\n"));
    }
    s
}

fn device_json(p: &Pool, d: &Device) -> J {
    let counted = d.adds_capacity();
    let usable = match (counted, d.free()) {
        (true, Some(f)) => f.saturating_sub(p.reserve.dev(d.vram_total.unwrap_or(0))),
        _ => 0,
    };
    J::obj()
        .with("card", d.card.as_str())
        .with("name", d.name())
        .with("driver", d.driver.as_str())
        .with("pci", d.bdf.clone())
        .with("kind", d.kind.word())
        .with("likely", d.likely.map(|k| k.word().to_string()))
        .with("counted", counted)
        .with("why", d.why.as_str())
        .with("memory", d.vram_total)
        .with("used", d.vram_used)
        .with("cpu_visible", d.vis_vram_total)
        .with("gtt", d.gtt_total)
        .with("aperture", d.aperture)
        .with("usable", usable)
        .with("source", d.source)
}

pub fn pool_json(p: &Pool) -> J {
    let ram = J::obj()
        .with("total", p.ram.total)
        .with("available", p.ram.available)
        .with("used", p.ram.used())
        .with("reserve", p.ram_reserve())
        .with("usable", p.ram_usable())
        .with("swap_total", p.ram.swap_total)
        .with("estimated_available", p.ram.estimated_available);
    let zram: Vec<J> = p
        .zram
        .iter()
        .map(|z| {
            J::obj()
                .with("device", z.device.as_str())
                .with("disksize", z.disksize)
                .with("stored", z.orig)
                .with("compressed", z.compressed)
                .with("mem_used", z.mem_used)
                .with("ratio", z.ratio())
        })
        .collect();
    let cgroup = match &p.cgroup {
        Some(c) => J::obj().with("path", c.path.as_str()).with("max", c.max).with("current", c.current).with("headroom", c.headroom()),
        None => J::Null,
    };
    let devs: Vec<J> = p.devices.iter().map(|d| device_json(p, d)).collect();
    J::obj()
        .with("nominal", p.nominal())
        .with("usable", p.usable())
        .with("ram", ram)
        .with("device_memory", J::obj().with("total", p.dev_total()).with("free", p.dev_free()).with("reserve", p.dev_reserve()).with("usable", p.dev_usable()))
        .with("zram", J::Arr(zram))
        .with("cgroup", cgroup)
        .with("adapters", J::Arr(devs))
        .with("notes", J::Arr(p.notes.iter().map(|n| J::from(n.as_str())).collect()))
}

// ------------------------------------------------------------------- a placement

pub fn placement_text(m: &ModelParts, ctx: u64, p: &Placement, v: &Verdict) -> String {
    let mut s = String::new();
    let moe = if m.experts > 0 { format!(", {} experts / {} used", m.experts, m.experts_used) } else { String::new() };
    s.push_str(&format!("Model       {}   ({} layers{}, {} on disk)   context {}\n", m.name, m.n_layers(), moe, fmt_bytes(m.file_bytes), ctx));
    s.push_str(&format!("Placement   {}\n", p.mode.word()));
    if p.dev_total > 0 {
        s.push_str(&format!(
            "  card      {} weights + {} cache + {} scratch{} = {}   (usable {})\n",
            fmt_bytes(p.dev_weights),
            fmt_bytes(p.kv),
            fmt_bytes(p.compute),
            if p.rs > 0 { format!(" + {} recurrent state", fmt_bytes(p.rs)) } else { String::new() },
            fmt_bytes(p.dev_total),
            fmt_bytes(v.dev_have)
        ));
    }
    if p.mode == crate::fit::Mode::Hybrid {
        s.push_str(&format!(
            "            {} whole expert layers{} on the card, {} in RAM\n",
            p.full_layers,
            if p.partial > 0 { format!(" + {} tensors of the next", p.partial) } else { String::new() },
            p.overflow_layers
        ));
    }
    s.push_str(&format!("  RAM       {} needed   (usable {})\n", fmt_bytes(p.host_need), fmt_bytes(v.ram_have)));
    if m.experts > 0 {
        s.push_str(&format!(
            "  per token reads about {} from RAM and {} from the card\n",
            fmt_bytes(p.active_host_per_token),
            fmt_bytes(p.active_dev_per_token)
        ));
    }
    if v.fits {
        s.push_str("Verdict     fits\n");
    } else {
        s.push_str(&format!("Verdict     does NOT fit: {}\n", v.reasons.join("; ")));
    }
    s
}

pub fn placement_json(m: &ModelParts, ctx: u64, p: &Placement, v: &Verdict) -> J {
    J::obj()
        .with("model", m.name.as_str())
        .with("layers", m.n_layers())
        .with("experts", m.experts)
        .with("experts_used", m.experts_used)
        .with("context", ctx)
        .with("mode", p.mode.word())
        .with("expert_layers_on_card", p.full_layers)
        .with("extra_tensors_on_card", p.partial)
        .with("expert_layers_in_ram", p.overflow_layers)
        .with("card", J::obj().with("weights", p.dev_weights).with("cache", p.kv).with("scratch", p.compute).with("recurrent", p.rs).with("total", p.dev_total).with("usable", v.dev_have))
        .with("ram", J::obj().with("mapped", p.host_mapped).with("needed", p.host_need).with("usable", v.ram_have))
        .with("per_token", J::obj().with("from_ram", p.active_host_per_token).with("from_card", p.active_dev_per_token))
        .with("fits", v.fits)
        .with("reasons", J::Arr(v.reasons.iter().map(|r| J::from(r.as_str())).collect()))
}

// ------------------------------------------------------------- starx-infer's memory

pub fn infer_text(name: &str, m: &InferMem, pool: &Pool) -> String {
    let have = pool.ram_usable_here();
    let mut s = String::new();
    s.push_str(&format!(
        "Model       {}   context {}{}\n",
        name,
        m.ctx,
        if m.ctx < m.trained_ctx { format!(" (trained to {})", m.trained_ctx) } else { String::new() }
    ));
    s.push_str(&format!(
        "starx-infer weights {} + cache {} + scratch {} + process {} = {}\n",
        fmt_bytes(m.weights),
        fmt_bytes(m.kv),
        fmt_bytes(m.scratch),
        fmt_bytes(m.base),
        fmt_bytes(m.total())
    ));
    if m.total() <= have {
        s.push_str(&format!("Verdict     fits: {} usable, {} left over\n", fmt_bytes(have), fmt_bytes(have - m.total())));
    } else {
        s.push_str(&format!("Verdict     does NOT fit: needs {} and {} is usable\n", fmt_bytes(m.total()), fmt_bytes(have)));
    }
    s
}

pub fn infer_json(name: &str, m: &InferMem, pool: &Pool) -> J {
    let have = pool.ram_usable_here();
    J::obj()
        .with("model", name)
        .with("context", m.ctx)
        .with("trained_context", m.trained_ctx)
        .with("weights", m.weights)
        .with("cache", m.kv)
        .with("scratch", m.scratch)
        .with("process", m.base)
        .with("total", m.total())
        .with("usable", have)
        .with("fits", m.total() <= have)
}
