//! Where a model's bytes go, and whether they fit.
//!
//! There are two memories only when there is a card, and a model has two
//! kinds of weight: the ones read for every token (attention, the dense
//! layers, the output projection, the key/value cache) and the ones read for
//! a few tokens in a few layers (a mixture-of-experts' experts: 8 of 128, or 8
//! of 256, per token). The placement that wastes the least is the obvious one:
//! the always-read bytes go where reading is fast, and what is left of the
//! fast memory is filled with experts. That is what llama.cpp's `--fit` does,
//! and `llamacpp_fit` reproduces it to the megabyte against what it logged on
//! the Arc A580 in this PC (see the `pinned_*` tests), which is the reason to
//! trust the same arithmetic for a model that has not been loaded yet.
//!
//! Nothing here loads a model or touches a device. It reads the file's header
//! (`gguf.rs`) and a `Pool` and does arithmetic.

use crate::gguf::{Gguf, Val};
use crate::pool::{Pool, MIB};

// ------------------------------------------------------------ what a model is made of

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layer {
    pub gate: u64,
    pub up: u64,
    pub down: u64,
    /// `ffn_gate_up_exps` in files that fuse the two. It cannot be split
    /// between a card and RAM, so it only counts toward the layer's total.
    pub fused: u64,
    /// Everything else in the block: attention, norms, the router, a shared
    /// expert, the dense feed-forward of a model that has one.
    pub dense: u64,
}

impl Layer {
    pub fn experts(&self) -> u64 {
        self.gate + self.up + self.down + self.fused
    }
}

#[derive(Clone, Debug, Default)]
pub struct ModelParts {
    pub name: String,
    pub arch: String,
    pub file_bytes: u64,
    pub experts: u32,
    pub experts_used: u32,
    pub layers: Vec<Layer>,
    pub tok_embd: u64,
    pub output: u64,
    pub other: u64,
    /// False for a model that ties its output projection to the embedding
    /// table: the card then needs a *copy* of the table.
    pub has_output: bool,
    pub attn_layers: Vec<usize>,
    pub head_kv: Vec<u32>,
    pub key_len: u32,
    pub val_len: u32,
    /// Recurrent state per sequence of a hybrid (DeltaNet / Mamba) model.
    pub rs_bytes: u64,
}

fn block_index(name: &str) -> Option<(usize, &str)> {
    let rest = name.strip_prefix("blk.")?;
    let (n, tail) = rest.split_once('.')?;
    Some((n.parse().ok()?, tail))
}

impl ModelParts {
    pub fn from_gguf(g: &Gguf, name: &str) -> Result<ModelParts, String> {
        let arch = g.str("general.architecture").ok_or("the file has no general.architecture")?.to_string();
        let n_layer = g.arch_int("block_count").ok_or_else(|| format!("no {arch}.block_count"))? as usize;
        let mut m = ModelParts {
            name: name.to_string(),
            arch: arch.clone(),
            file_bytes: g.file_bytes,
            experts: g.arch_int("expert_count").unwrap_or(0) as u32,
            experts_used: g.arch_int("expert_used_count").unwrap_or(0) as u32,
            layers: vec![Layer::default(); n_layer],
            ..ModelParts::default()
        };
        for t in &g.tensors {
            let b = t.bytes();
            if let Some((l, tail)) = block_index(&t.name) {
                if l >= m.layers.len() {
                    m.layers.resize(l + 1, Layer::default());
                }
                let layer = &mut m.layers[l];
                if tail.contains("ffn_gate_exps") {
                    layer.gate += b;
                } else if tail.contains("ffn_up_exps") {
                    layer.up += b;
                } else if tail.contains("ffn_down_exps") {
                    layer.down += b;
                } else if tail.contains("ffn_gate_up_exps") {
                    layer.fused += b;
                } else {
                    layer.dense += b;
                    if (tail.starts_with("attn_k.") || tail.starts_with("attn_k_")) && !m.attn_layers.contains(&l) {
                        m.attn_layers.push(l);
                    }
                }
            } else if t.name.starts_with("token_embd") {
                m.tok_embd += b;
            } else if t.name == "output.weight" {
                m.output += b;
                m.has_output = true;
            } else {
                m.other += b;
            }
        }
        m.attn_layers.sort_unstable();
        let nl = m.layers.len();
        m.head_kv = match g.kv.get(&g.arch_key("attention.head_count_kv")) {
            Some(Val::Nums(v)) => v.iter().map(|x| *x as u32).collect(),
            Some(Val::U(u)) => vec![*u as u32; nl],
            _ => vec![g.arch_int("attention.head_count").unwrap_or(0) as u32; nl],
        };
        let heads = g.arch_int("attention.head_count").unwrap_or(0).max(1);
        let embd = g.arch_int("embedding_length").unwrap_or(0);
        let default_len = (embd / heads) as u32;
        m.key_len = g.arch_int("attention.key_length").map(|x| x as u32).unwrap_or(default_len);
        m.val_len = g.arch_int("attention.value_length").map(|x| x as u32).unwrap_or(default_len);
        // A hybrid model's recurrent layers are the ones that have no attention.
        if let (Some(inner), Some(state), Some(rank), Some(groups), Some(conv)) = (
            g.arch_int("ssm.inner_size"),
            g.arch_int("ssm.state_size"),
            g.arch_int("ssm.time_step_rank"),
            g.arch_int("ssm.group_count"),
            g.arch_int("ssm.conv_kernel"),
        ) {
            if inner > 0 && rank > 0 {
                let ssm_layers = (0..nl).filter(|l| !m.attn_layers.contains(l)).count() as u64;
                let per = (inner / rank) * state * rank * 4 + conv.saturating_sub(1) * (2 * groups * state + inner) * 4;
                m.rs_bytes = per * ssm_layers;
            }
        }
        Ok(m)
    }

    pub fn n_layers(&self) -> usize {
        self.layers.len()
    }

    pub fn total_experts(&self) -> u64 {
        self.layers.iter().map(|l| l.experts()).sum()
    }

    /// Layers that have experts at all (LFM2 starts with two that do not).
    pub fn expert_layers(&self) -> Vec<usize> {
        (0..self.layers.len()).filter(|&l| self.layers[l].experts() > 0).collect()
    }

    /// Everything that is not an expert and not the token embedding, which
    /// llama.cpp keeps on the host side. With tied embeddings the card needs
    /// the table as its output projection, so it holds a copy.
    pub fn dense_dev(&self) -> u64 {
        self.layers.iter().map(|l| l.dense).sum::<u64>() + self.output + self.other + if self.has_output { 0 } else { self.tok_embd }
    }

    pub fn kv_bytes(&self, ctx: u64, elem_bytes: u64) -> u64 {
        self.attn_layers
            .iter()
            .map(|&l| self.head_kv.get(l).copied().unwrap_or(0) as u64 * (self.key_len + self.val_len) as u64 * elem_bytes * ctx)
            .sum()
    }
}

// --------------------------------------------------------------- llama.cpp's --fit

/// The scratch llama.cpp allocates for a batch: two logged points,
/// 221.51 MiB at 4096 tokens and 233.51 MiB at 16384, fit "217.4 MiB plus
/// 1 KiB per context token" to within 0.1 MiB.
pub fn compute_bytes(ctx: u64) -> u64 {
    (217.4 * MIB as f64) as u64 + ctx * 1024
}

/// The mapped-file span of an overflowing layer is under-predicted by 2.5-3.6%
/// against the logs, so a RAM need is quoted 4% high.
pub const HOST_CORRECTION: f64 = 1.04;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Everything fits in the card's budget.
    AllOnDevice,
    /// Dense and attention on the card, experts split between the card and RAM.
    Hybrid,
    /// Every expert in RAM, the rest on the card: the shape that leaves the
    /// most of the card for something else.
    CpuMoe,
    /// No card: it all runs from RAM.
    CpuOnly,
}

impl Mode {
    pub fn word(self) -> &'static str {
        match self {
            Mode::AllOnDevice => "all on the card",
            Mode::Hybrid => "split between the card and RAM",
            Mode::CpuMoe => "experts in RAM, the rest on the card",
            Mode::CpuOnly => "all in RAM",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Placement {
    pub mode: Mode,
    pub full_layers: usize,
    /// Of the next layer: how many of its `up` and `gate` tensors also fit (0-2).
    pub partial: u32,
    pub overflow_layers: usize,
    pub dev_weights: u64,
    pub host_weights: u64,
    /// What the host-side mapping covers, which includes the dense tensors of
    /// the layers that overflow (they are also copied to the card).
    pub host_mapped: u64,
    pub kv: u64,
    pub rs: u64,
    pub compute: u64,
    pub dev_total: u64,
    /// RAM to plan on: `host_mapped` + 4%, plus the cache and scratch when no
    /// card holds them.
    pub host_need: u64,
    /// Bytes of expert weights one token reads from each side, on average.
    pub active_host_per_token: u64,
    pub active_dev_per_token: u64,
}

fn finish(mut p: Placement, m: &ModelParts, layers: &[usize], full: usize) -> Placement {
    p.host_need = (p.host_mapped as f64 * HOST_CORRECTION) as u64;
    if m.experts > 0 {
        let frac = m.experts_used as f64 / m.experts as f64;
        for (i, &l) in layers.iter().enumerate() {
            let active = (m.layers[l].experts() as f64 * frac) as u64;
            if i < full {
                p.active_dev_per_token += active;
            } else {
                p.active_host_per_token += active;
            }
        }
    }
    p
}

fn blank(mode: Mode) -> Placement {
    Placement {
        mode,
        full_layers: 0,
        partial: 0,
        overflow_layers: 0,
        dev_weights: 0,
        host_weights: 0,
        host_mapped: 0,
        kv: 0,
        rs: 0,
        compute: 0,
        dev_total: 0,
        host_need: 0,
        active_host_per_token: 0,
        active_dev_per_token: 0,
    }
}

/// llama.cpp's placement for a model, a context and a card's free memory.
///
/// The order is the one its log prints: if everything fits in the budget
/// (`dev_free - margin`) it all goes to the card; if not, the dense weights,
/// cache and scratch go first, then whole expert layers front to back until
/// one does not fit, then that next layer's `up` and `gate` tensors if they do.
pub fn llamacpp_fit(m: &ModelParts, ctx: u64, dev_free: u64, margin: u64) -> Placement {
    let budget = dev_free.saturating_sub(margin) as i128;
    let kv = m.kv_bytes(ctx, 2);
    let rs = m.rs_bytes;
    let cb = compute_bytes(ctx);
    let dense = m.dense_dev();
    let experts = m.total_experts();
    let layers = m.expert_layers();
    let mut p = blank(Mode::AllOnDevice);
    p.kv = kv;
    p.rs = rs;
    p.compute = cb;
    if (dense + experts + kv + rs + cb) as i128 <= budget {
        p.full_layers = layers.len();
        p.dev_weights = dense + experts;
        p.host_weights = m.tok_embd;
        p.host_mapped = m.tok_embd;
        p.dev_total = p.dev_weights + kv + rs + cb;
        return finish(p, m, &layers, layers.len());
    }
    let mut left = budget - (dense + kv + rs + cb) as i128;
    let mut on_dev = 0u64;
    let mut full = 0usize;
    for &l in &layers {
        let e = m.layers[l].experts() as i128;
        if left - e < 0 {
            break;
        }
        left -= e;
        on_dev += e as u64;
        full += 1;
    }
    let mut partial = 0;
    if full < layers.len() {
        let nl = &m.layers[layers[full]];
        for b in [nl.up, nl.gate] {
            if b > 0 && left - b as i128 >= 0 {
                left -= b as i128;
                on_dev += b;
                partial += 1;
            }
        }
    }
    let span: u64 = layers[full..].iter().map(|&l| m.layers[l].dense).sum();
    p.mode = Mode::Hybrid;
    p.full_layers = full;
    p.partial = partial;
    p.overflow_layers = layers.len() - full;
    p.dev_weights = dense + on_dev;
    p.host_weights = experts - on_dev + m.tok_embd;
    p.host_mapped = p.host_weights + span;
    p.dev_total = p.dev_weights + kv + rs + cb;
    finish(p, m, &layers, full)
}

/// The shape that keeps the card nearly free: every expert in RAM.
pub fn cpu_moe(m: &ModelParts, ctx: u64) -> Placement {
    let layers = m.expert_layers();
    let mut p = blank(Mode::CpuMoe);
    p.kv = m.kv_bytes(ctx, 2);
    p.rs = m.rs_bytes;
    p.compute = compute_bytes(ctx);
    p.overflow_layers = layers.len();
    p.dev_weights = m.dense_dev();
    p.host_weights = m.total_experts() + m.tok_embd;
    p.host_mapped = p.host_weights + layers.iter().map(|&l| m.layers[l].dense).sum::<u64>();
    p.dev_total = p.dev_weights + p.kv + p.rs + p.compute;
    finish(p, m, &layers, 0)
}

/// No card: weights are mapped from the file, the cache and scratch are
/// ordinary memory. Not checked against a log (nothing on this PC has logged
/// a CPU-only llama.cpp load) -- it is the file size plus what the other two
/// modes also pay for the cache.
pub fn cpu_only(m: &ModelParts, ctx: u64) -> Placement {
    let mut p = blank(Mode::CpuOnly);
    p.kv = m.kv_bytes(ctx, 2);
    p.rs = m.rs_bytes;
    p.compute = compute_bytes(ctx);
    p.host_weights = m.layers.iter().map(|l| l.dense + l.experts()).sum::<u64>() + m.tok_embd + m.output + m.other;
    p.host_mapped = p.host_weights;
    p.host_need = p.host_weights + p.kv + p.rs + p.compute;
    if m.experts > 0 {
        p.active_host_per_token = (m.total_experts() as f64 * m.experts_used as f64 / m.experts as f64) as u64;
    }
    p
}

// ------------------------------------------------------------------------ verdict

#[derive(Clone, Debug)]
pub struct Verdict {
    pub fits: bool,
    pub dev_need: u64,
    pub dev_have: u64,
    pub ram_need: u64,
    pub ram_have: u64,
    pub reasons: Vec<String>,
}

/// Whether a placement fits the pool as it is now.
pub fn judge(p: &Placement, pool: &Pool) -> Verdict {
    let dev_have = pool
        .cards()
        .filter_map(|d| d.free().map(|f| f.saturating_sub(pool.reserve.dev(d.vram_total.unwrap_or(0)))))
        .max()
        .unwrap_or(0);
    let ram_have = pool.ram_usable_here();
    let mut v = Verdict { fits: true, dev_need: p.dev_total, dev_have, ram_need: p.host_need, ram_have, reasons: Vec::new() };
    if p.dev_total > dev_have {
        v.fits = false;
        v.reasons.push(format!(
            "needs {} on the card and {} is usable",
            crate::pool::fmt_bytes(p.dev_total),
            crate::pool::fmt_bytes(dev_have)
        ));
    }
    if p.host_need > ram_have {
        v.fits = false;
        v.reasons.push(format!(
            "needs {} of RAM and {} is usable{}",
            crate::pool::fmt_bytes(p.host_need),
            crate::pool::fmt_bytes(ram_have),
            if pool.cgroup.as_ref().map(|c| c.headroom() < pool.ram_usable()).unwrap_or(false) { " (the cgroup limit is what binds)" } else { "" }
        ));
    }
    v
}

/// Place a model in the pool as it is: on the card with the most room if the
/// pool has one that adds memory, in RAM if not.
pub fn plan(m: &ModelParts, ctx: u64, pool: &Pool) -> (Placement, Verdict) {
    let best = pool.cards().filter(|d| d.free().is_some()).max_by_key(|d| d.free().unwrap_or(0));
    let p = match best {
        Some(d) => llamacpp_fit(m, ctx, d.free().unwrap_or(0), pool.reserve.dev(d.vram_total.unwrap_or(0))),
        None => cpu_only(m, ctx),
    };
    let v = judge(&p, pool);
    (p, v)
}

// -------------------------------------------------------------- starx-infer's memory

/// What `starx-infer` holds for a model: the mapped weights, the key/value
/// cache (4-byte floats, `2 * layers * ctx * kv_dim`, allocated up front), the
/// per-token scratch and the 16-token prompt batch scratch (`BATCH`), plus a
/// base for the process itself.
#[derive(Clone, Debug, PartialEq)]
pub struct InferMem {
    pub ctx: u64,
    pub trained_ctx: u64,
    pub weights: u64,
    pub kv: u64,
    pub scratch: u64,
    pub base: u64,
}

impl InferMem {
    pub fn total(&self) -> u64 {
        self.weights + self.kv + self.scratch + self.base
    }
}

/// What the process holds before the first request, apart from the weights:
/// the binary and its heap, and the vocabulary (the tokenizer's tables and the
/// metadata arrays of the GGUF). Measured on Tiny 1.1 and 1.2, which both
/// have a vocabulary of 33,039 and 16.3 MiB of anonymous memory 0.1 s after
/// loading, whether the model has 14 layers or 20: so it is not the model.
/// The split into 3 MiB fixed plus 400 bytes a token is an assumption that
/// fits those two points; the slope was not measured on any other vocabulary.
pub fn infer_base(vocab: u64) -> u64 {
    3 * MIB + vocab * 400
}

pub fn infer_memory(g: &Gguf, ctx: u64) -> Result<InferMem, String> {
    let need = |k: &str| g.arch_int(k).ok_or_else(|| format!("no {}.{k}", g.str("general.architecture").unwrap_or("?")));
    let dim = need("embedding_length")?;
    let hidden = need("feed_forward_length")?;
    let layers = need("block_count")?;
    let heads = need("attention.head_count")?.max(1);
    let kv_heads = need("attention.head_count_kv")?.max(1);
    let trained = need("context_length")?;
    let vocab = g.tensors.iter().find(|t| t.name == "token_embd.weight").and_then(|t| t.dims.get(1).copied()).ok_or("no token_embd.weight")?;
    let ctx = ctx.clamp(1, trained);
    let kv_dim = kv_heads * (dim / heads);
    let kv = 2 * layers * ctx * kv_dim * 4;
    // Scratch: x h q out proj (dim), gate up ffn (hidden), att (ctx), logits (vocab), f32 each.
    let step = 4 * (5 * dim + 3 * hidden + ctx + vocab);
    // The batch scratch: the same intermediates, 16 wide, plus two quantised
    // activation buffers (40 bytes per 32 values).
    let batch = 16;
    let wide = batch * 4 * (5 * dim + 3 * hidden) + (batch * dim / 32) * 40 + (batch * hidden / 32) * 40;
    Ok(InferMem { ctx, trained_ctx: trained, weights: g.tensor_bytes(), kv, scratch: step + wide, base: infer_base(vocab) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::testing::*;
    use crate::specs;

    fn mib(b: u64) -> f64 {
        b as f64 / MIB as f64
    }

    #[test]
    fn pinned_qwen3_coder_at_4096_matches_what_llama_cpp_logged() {
        // Ollama's runner, 2026-09-30, Arc A580 with 7327 MiB free: Vulkan0
        // model buffer 5608.42 MiB, KV 384.00, compute 221.51, CPU_Mapped
        // 12936.43, 36 layers overflowing (35 + the output layer).
        let m = specs::qwen3_coder_30b();
        let p = llamacpp_fit(&m, 4096, 7327 * MIB, 1024 * MIB);
        assert_eq!(p.mode, Mode::Hybrid);
        assert!((mib(p.dev_weights) - 5608.42).abs() < 0.5, "{}", mib(p.dev_weights));
        assert_eq!(mib(p.kv), 384.0);
        assert!((mib(p.compute) - 221.51).abs() < 0.2, "{}", mib(p.compute));
        assert_eq!(p.overflow_layers, 35);
        let err = (mib(p.host_mapped) - 12936.43) / 12936.43;
        assert!((-0.04..=0.01).contains(&err), "CPU_Mapped off by {:.1}%", err * 100.0);
    }

    #[test]
    fn pinned_qwen3_coder_at_16384_matches_what_llama_cpp_logged() {
        // Vulkan0 4527.42, CPU_Mapped 13942.11, KV 1536.00, compute 233.51, 39 overflowing
        let m = specs::qwen3_coder_30b();
        let p = llamacpp_fit(&m, 16384, 7327 * MIB, 1024 * MIB);
        assert!((mib(p.dev_weights) - 4527.42).abs() < 1.5, "{}", mib(p.dev_weights));
        assert_eq!(mib(p.kv), 1536.0);
        assert!((mib(p.compute) - 233.51).abs() < 0.2, "{}", mib(p.compute));
        assert_eq!(p.overflow_layers, 38);
        let err = (mib(p.host_mapped) - 13942.11) / 13942.11;
        assert!((-0.04..=0.01).contains(&err), "CPU_Mapped off by {:.1}%", err * 100.0);
    }

    #[test]
    fn pinned_lfm2_fits_whole_at_65536_with_the_tied_embedding_copied() {
        // Vulkan0 4908.87 MiB, CPU_Mapped 205.08, KV 768.00, nothing overflowing
        let m = specs::lfm25_8b();
        let p = llamacpp_fit(&m, 65536, 7327 * MIB, 1024 * MIB);
        assert_eq!(p.mode, Mode::AllOnDevice);
        assert!((mib(p.dev_weights) - 4908.87).abs() < 0.5, "{}", mib(p.dev_weights));
        assert_eq!(mib(p.kv), 768.0);
        assert!((mib(p.host_weights) - 205.08).abs() < 0.5, "{}", mib(p.host_weights));
        assert_eq!(p.overflow_layers, 0);
    }

    #[test]
    fn the_35b_puts_eleven_expert_layers_and_two_tensors_on_a_7300_mib_card_at_16k() {
        // chip-unified-memory.md section 4: "11 + 2 tensors", GPU 6.0 GiB, RAM 10.2 GiB
        let m = specs::qwen36_35b(13.7);
        let p = llamacpp_fit(&m, 16384, 7300 * MIB, 1024 * MIB);
        assert_eq!((p.full_layers, p.partial), (11, 2));
        let gpu = mib(p.dev_total);
        assert!((6100.0..6300.0).contains(&gpu), "{gpu}");
        // the design note's "RAM 10.2 GiB (9.4-10.6)" is the weights on the host side...
        let ram_gib = mib(p.host_weights) / 1024.0;
        assert!((9.4..10.7).contains(&ram_gib), "{ram_gib}");
        // ...and the mapping also covers the dense tensors of the 29 layers that overflow
        let span = mib(p.host_mapped - p.host_weights);
        assert!((29.0 * 25.0..29.0 * 26.0).contains(&span), "{span}");
        assert_eq!(HOST_CORRECTION, 1.04, "the mapped span runs 2.5-3.6% under the logs; 4% is the margin the crew chose");
        assert_eq!(p.host_need, (p.host_mapped as f64 * 1.04) as u64);
    }

    #[test]
    fn with_a_game_holding_the_card_every_expert_goes_to_ram() {
        // 3500 MiB free at 32k: the dense part alone (about 2.4 GiB) is what is left on the card
        let m = specs::qwen36_35b(13.7);
        let p = llamacpp_fit(&m, 32768, 3500 * MIB, 1024 * MIB);
        assert_eq!(p.full_layers, 0);
        assert_eq!(p.overflow_layers, 40);
        let gib = mib(p.dev_total) / 1024.0;
        assert!((2.2..2.7).contains(&gib), "{gib}");
        let c = cpu_moe(&m, 32768);
        assert_eq!(c.dev_total, p.dev_total, "the gaming-safe shape is where the fit lands when the card is nearly full");
    }

    /// Expert layers of the given (gate, up, down) MiB and nothing else: no dense weights, no
    /// cache, so the only things competing for the card are the experts and the fixed scratch.
    fn experts_only(layers: &[(u64, u64, u64)]) -> ModelParts {
        ModelParts {
            name: "synthetic".into(),
            experts: 8,
            experts_used: 2,
            layers: layers.iter().map(|&(g, u, d)| Layer { gate: g * MIB, up: u * MIB, down: d * MIB, fused: 0, dense: 0 }).collect(),
            ..ModelParts::default()
        }
    }

    #[test]
    fn the_fill_stops_at_the_first_layer_that_does_not_fit() {
        // Four layers of 300, 300, 50 and 50 MiB with 450 MiB to spend: the first goes whole, the
        // second does not fit in the 150 left, and llama.cpp STOPS there -- it does not go on to
        // squeeze the two small ones in behind it. (Skipping ahead would be a better packing and a
        // different placement from the one the logs show.)
        let m = experts_only(&[(100, 100, 100), (100, 100, 100), (17, 17, 16), (17, 17, 16)]);
        let free = compute_bytes(1) + 450 * MIB;
        let p = llamacpp_fit(&m, 1, free, 0);
        assert_eq!((p.full_layers, p.partial), (1, 1), "layer 0 whole, then one tensor of layer 1");
        assert_eq!(p.dev_weights, 400 * MIB);
        assert_eq!(p.overflow_layers, 3);
    }

    #[test]
    fn the_leftover_goes_to_the_up_tensor_before_the_gate_tensor() {
        // The next layer's tensors are offered in the order the log prints: up, then gate. With
        // unequal sizes the order shows in the bytes: 130 MiB left, up 100 and gate 120.
        let m = experts_only(&[(120, 100, 200), (120, 100, 200)]);
        let free = compute_bytes(1) + 130 * MIB;
        let p = llamacpp_fit(&m, 1, free, 0);
        assert_eq!((p.full_layers, p.partial), (0, 1));
        assert_eq!(p.dev_weights, 100 * MIB, "up (100) fits and leaves 30, gate (120) then does not");
    }

    #[test]
    fn a_dense_model_has_nothing_to_split_and_a_cpu_only_pool_runs_it_from_ram() {
        let g = crate::gguf::read_bytes(&llama_header(32, 4096, 11008, 32, 8, 4096, 32000)).unwrap();
        let m = ModelParts::from_gguf(&g, "dense").unwrap();
        let p = cpu_only(&m, 4096);
        assert_eq!(p.mode, Mode::CpuOnly);
        assert_eq!(p.dev_total, 0);
        assert_eq!(p.host_weights, g.tensor_bytes());
        assert!(p.host_need > p.host_weights, "the cache and scratch are paid for too");
        // 32 layers * 8 KV heads * (128 + 128) * 2 bytes * 4096 tokens = 512 MiB
        assert_eq!(p.kv, 512 * MIB);
        assert_eq!(p.active_host_per_token, 0, "no experts, no sparsity to report");
    }

    #[test]
    fn plan_uses_the_card_with_the_most_room_and_falls_back_to_ram() {
        use crate::fsx::MemFs;
        use crate::pool::{snapshot, Options, Reserve};
        let ram = MemFs::new().file("/proc/meminfo", &format!("MemTotal: {} kB\nMemAvailable: {} kB\n", 31849 * 1024, 24000 * 1024));
        let arc = MemFs::new()
            .file("/sys/class/drm/card0/device/vendor", "0x8086\n")
            .link("/sys/class/drm/card0/device/driver", "i915")
            .file("/sys/class/drm/card0/lmem_total_bytes", &format!("{}\n", 8098 * MIB))
            .file("/sys/class/drm/card0/lmem_avail_bytes", &format!("{}\n", 7327 * MIB));
        let opt = Options { gpu: true, reserve: Reserve::fixed(2048 * MIB, 1024 * MIB) };
        let m = specs::qwen3_coder_30b();
        let with_card = snapshot(&ram.clone().merge(arc), &opt).unwrap();
        let (p, v) = plan(&m, 4096, &with_card);
        assert_eq!(p.mode, Mode::Hybrid);
        assert!(v.fits, "{:?}", v.reasons);
        let no_card = snapshot(&ram, &opt).unwrap();
        let (p, v) = plan(&m, 4096, &no_card);
        assert_eq!(p.mode, Mode::CpuOnly);
        assert!(v.fits, "{:?}", v.reasons);
        // and a pool too small for it says so, with the numbers
        let small = MemFs::new().file("/proc/meminfo", &format!("MemTotal: {} kB\nMemAvailable: {} kB\n", 8192 * 1024, 5000 * 1024));
        let (_, v) = plan(&m, 4096, &snapshot(&small, &opt).unwrap());
        assert!(!v.fits);
        assert!(v.reasons[0].contains("of RAM"), "{:?}", v.reasons);
    }

    /// The Ollama blob behind `library/<name>/<tag>`, if this machine has the store.
    fn ollama_blob(name: &str, tag: &str) -> Option<std::path::PathBuf> {
        let store = std::env::var("STARX_POOL_OLLAMA").unwrap_or_else(|_| "/mnt/c/Users/Stormblazer/.ollama/models".to_string());
        let manifest = std::fs::read_to_string(format!("{store}/manifests/registry.ollama.ai/library/{name}/{tag}")).ok()?;
        let at = manifest.find("application/vnd.ollama.image.model")?;
        let rest = &manifest[at..];
        let d = rest.find("\"digest\":\"sha256:")? + "\"digest\":\"sha256:".len();
        let hex = &rest[d..d + 64];
        let p = std::path::PathBuf::from(format!("{store}/blobs/sha256-{hex}"));
        p.exists().then_some(p)
    }

    /// Cross-check against the numbers the crew generated with a Python reader on
    /// 2026-10-06: this Rust reader and role classifier are a second, independent
    /// implementation, so agreement on the real tensor tables is evidence for both.
    /// Needs the model blobs; skipped where they are not.
    #[test]
    #[ignore]
    fn the_rust_reader_agrees_with_the_python_one_on_the_real_tensor_tables() {
        let mut compared = 0;
        for (name, tag, want) in [("qwen3-coder", "30b", specs::qwen3_coder_30b()), ("lfm2.5", "8b", specs::lfm25_8b())] {
            let Some(path) = ollama_blob(name, tag) else {
                eprintln!("no blob for {name}:{tag}: not compared");
                continue;
            };
            compared += 1;
            let g = crate::gguf::read(&path).unwrap();
            let got = ModelParts::from_gguf(&g, &want.name).unwrap();
            assert_eq!(got.file_bytes, want.file_bytes, "{name}: file size");
            assert_eq!((got.experts, got.experts_used), (want.experts, want.experts_used), "{name}: experts");
            assert_eq!(got.layers, want.layers, "{name}: per-layer bytes by role");
            assert_eq!((got.tok_embd, got.output, got.other, got.has_output), (want.tok_embd, want.output, want.other, want.has_output), "{name}: embeddings");
            assert_eq!(got.attn_layers, want.attn_layers, "{name}: attention layers");
            assert_eq!(got.head_kv, want.head_kv, "{name}: kv heads");
            assert_eq!((got.key_len, got.val_len), (want.key_len, want.val_len), "{name}: head dims");
            assert_eq!(got.rs_bytes, want.rs_bytes, "{name}: recurrent state");
        }
        // a test that compared nothing must not pass: a skipped check passes for the wrong reason
        assert!(compared > 0 || std::env::var("STARX_POOL_ALLOW_SKIP").is_ok(), "no model blob found; set STARX_POOL_OLLAMA to the Ollama store");
        eprintln!("compared {compared} real models");
    }

    #[test]
    fn roles_are_read_from_a_tensor_table() {
        let bytes = build(
            &[
                ("general.architecture", W::S("tiny")),
                ("tiny.block_count", W::U32(2)),
                ("tiny.expert_count", W::U32(4)),
                ("tiny.expert_used_count", W::U32(2)),
                ("tiny.attention.head_count", W::U32(8)),
                ("tiny.attention.head_count_kv", W::ArrU32(vec![2, 0])),
                ("tiny.embedding_length", W::U32(64)),
            ],
            &[
                ("token_embd.weight", &[64, 100], 1),
                ("output.weight", &[64, 100], 1),
                ("output_norm.weight", &[64], 0),
                ("blk.0.attn_k.weight", &[64, 16], 0),
                ("blk.0.attn_k_norm.weight", &[16], 0),
                ("blk.0.ffn_gate_exps.weight", &[64, 32, 4], 0),
                ("blk.0.ffn_up_exps.weight", &[64, 32, 4], 0),
                ("blk.0.ffn_down_exps.weight", &[32, 64, 4], 0),
                ("blk.1.ffn_gate_up_exps.weight", &[64, 64, 4], 0),
                ("blk.1.ssm_conv1d.weight", &[4, 64], 0),
            ],
        );
        let g = crate::gguf::read_bytes(&bytes).unwrap();
        let m = ModelParts::from_gguf(&g, "tiny").unwrap();
        assert_eq!(m.n_layers(), 2);
        assert_eq!(m.tok_embd, 64 * 100 * 2);
        assert_eq!(m.output, 64 * 100 * 2);
        assert!(m.has_output);
        assert_eq!(m.other, 64 * 4);
        assert_eq!(m.attn_layers, vec![0], "attn_k and attn_k_norm in one layer are one attention layer");
        assert_eq!(m.layers[0].dense, 64 * 16 * 4 + 16 * 4);
        assert_eq!(m.layers[0].gate, 64 * 32 * 4 * 4);
        assert_eq!(m.layers[1].fused, 64 * 64 * 4 * 4);
        assert_eq!(m.layers[1].dense, 4 * 64 * 4);
        assert_eq!(m.expert_layers(), vec![0, 1]);
        assert_eq!(m.head_kv, vec![2, 0]);
        assert_eq!((m.key_len, m.val_len), (8, 8), "head dim defaults to embedding / heads");
        assert_eq!(m.kv_bytes(100, 2), 2 * (8 + 8) * 2 * 100);
        assert_eq!(m.experts_used, 2);
    }

    fn llama_header(layers: u32, dim: u32, hidden: u32, heads: u32, kv_heads: u32, trained: u32, vocab: u64) -> Vec<u8> {
        let mut t: Vec<(String, Vec<u64>, u32)> = vec![("token_embd.weight".into(), vec![dim as u64, vocab], 8), ("output_norm.weight".into(), vec![dim as u64], 0)];
        for l in 0..layers {
            let kvd = (dim / heads * kv_heads) as u64;
            for (n, d) in [
                ("attn_norm", vec![dim as u64]),
                ("attn_q", vec![dim as u64, dim as u64]),
                ("attn_k", vec![dim as u64, kvd]),
                ("attn_v", vec![dim as u64, kvd]),
                ("attn_output", vec![dim as u64, dim as u64]),
                ("ffn_norm", vec![dim as u64]),
                ("ffn_gate", vec![dim as u64, hidden as u64]),
                ("ffn_up", vec![dim as u64, hidden as u64]),
                ("ffn_down", vec![hidden as u64, dim as u64]),
            ] {
                let ty = if n.ends_with("norm") { 0 } else { 8 };
                t.push((format!("blk.{l}.{n}.weight"), d, ty));
            }
        }
        let tr: Vec<(&str, &[u64], u32)> = t.iter().map(|(n, d, ty)| (n.as_str(), d.as_slice(), *ty)).collect();
        build(
            &[
                ("general.architecture", W::S("llama")),
                ("llama.block_count", W::U32(layers)),
                ("llama.embedding_length", W::U32(dim)),
                ("llama.feed_forward_length", W::U32(hidden)),
                ("llama.attention.head_count", W::U32(heads)),
                ("llama.attention.head_count_kv", W::U32(kv_heads)),
                ("llama.context_length", W::U32(trained)),
            ],
            &tr,
        )
    }

    #[test]
    fn infer_memory_follows_model_rs_and_clamps_the_context() {
        // 14 layers, 640 wide, 2 KV heads of 80 -> kv_dim 160 (Tiny-shaped)
        let g = crate::gguf::read_bytes(&llama_header(14, 640, 1728, 8, 2, 2048, 33039)).unwrap();
        let m512 = infer_memory(&g, 512).unwrap();
        // 2 * 14 layers * 512 * 160 * 4 bytes
        assert_eq!(m512.kv, 2 * 14 * 512 * 160 * 4);
        let m4096 = infer_memory(&g, 4096).unwrap();
        assert_eq!(m4096.ctx, 2048, "asked for more than it was trained on, it is given what it was trained on");
        assert_eq!(m4096.kv, 4 * m512.kv);
        assert!(m4096.total() > m512.total());
        assert_eq!(m512.weights, g.tensor_bytes());
        assert_eq!(m512.base, 3 * MIB + 33039 * 400, "the process base follows the vocabulary");
    }

    /// Needs the real Tiny GGUFs (the WSL cache, `~/.cache/starx/models`); skipped
    /// where they are not. What starx-infer really held (VmRSS after one
    /// 439-token prompt at context 512, `crew-scratch/barry/pool/infer-rss.sh`,
    /// 2026-10-07): Tiny 1.2 105.6 MiB, Tiny 1.1 92.9 MiB. The estimate is
    /// meant to be a little above, never below: the untouched rows of the
    /// embedding table are not resident but are counted.
    #[test]
    #[ignore]
    fn infer_memory_is_a_little_above_what_starx_infer_really_holds() {
        let dir = std::env::var("STARX_POOL_MODELS").unwrap_or_else(|_| format!("{}/.cache/starx/models", std::env::var("HOME").unwrap()));
        for (file, measured_kb) in [("tiny12.gguf", 108112u64), ("tiny11.gguf", 95152u64)] {
            let g = crate::gguf::read(std::path::Path::new(&format!("{dir}/{file}"))).unwrap();
            let m = infer_memory(&g, 512).unwrap();
            let ratio = m.total() as f64 / (measured_kb * 1024) as f64;
            assert!((1.0..=1.25).contains(&ratio), "{file}: estimate {} MiB against {} MiB held ({ratio:.3}x)", m.total() / MIB, measured_kb / 1024);
        }
    }
}
