//! The model: llama-shaped, one token at a time, with a KV cache.
//!
//! Tiny 1.1 is 14 blocks of 640 channels, 10 query heads over 2 key/value
//! heads, a 1664-wide SwiGLU feed-forward, RMS norms and rotary embeddings.
//! Everything here is written for that shape and reads it from the file rather
//! than assuming it, so the same code runs the F16 copy of the model as well —
//! which is what the quantised path gets checked against.

use crate::gguf::{Gguf, Kind};
use crate::pool::Pool;
use crate::quant::{self, Act};

/// Multiplies below which splitting a matrix-vector product costs more than it
/// saves. Measured, not chosen: see `pool::tests::where_splitting_starts_to_pay`.
///
/// In weights rather than rows, because a row is not a fixed amount of work:
/// the feed-forward down-projection has 640 rows of 1728 weights and the query
/// projection has 640 rows of 640, and only one of those is worth splitting on
/// a row count. Every product in this model except the key and value
/// projections is above this.
const WORTH_SPLITTING: usize = 131_072;

#[derive(Clone)]
pub struct Config {
    pub dim: usize,
    pub hidden: usize,
    pub layers: usize,
    pub heads: usize,
    pub kv_heads: usize,
    pub head_dim: usize,
    pub ctx: usize,
    pub eps: f32,
    pub rope_base: f32,
    pub vocab: usize,
}

/// One weight matrix, still in the file's format.
///
/// `in_dim` is the row length and `out_dim` the number of rows, which is the
/// GGUF order and the opposite of how the shapes read aloud: `[640, 33039]` is
/// 33039 outputs of 640 inputs.
struct W<'a> {
    data: &'a [u8],
    kind: Kind,
    in_dim: usize,
    out_dim: usize,
}

impl<'a> W<'a> {
    fn get(g: &'a Gguf, name: &str) -> Result<W<'a>, String> {
        let t = g.tensor(name)?;
        Ok(W {
            data: g.data(t),
            kind: t.kind,
            in_dim: t.row_len(),
            out_dim: t.rows(),
        })
    }

    fn expect(self, in_dim: usize, out_dim: usize, what: &str) -> Result<W<'a>, String> {
        if self.in_dim != in_dim || self.out_dim != out_dim {
            return Err(format!(
                "{what} is {}x{} and the metadata says it should be {in_dim}x{out_dim}",
                self.in_dim, self.out_dim
            ));
        }
        Ok(self)
    }

    /// `y = W · x`, split across the pool's workers.
    ///
    /// The split is by output row, so each worker owns a disjoint run of `y`
    /// and there is nothing to synchronise beyond the pool's own join.
    ///
    /// **There is a threshold, and getting it wrong once made the whole
    /// runtime more than twice as slow.** The split used to be
    /// `thread::scope`, which spawns and joins fresh OS threads on every call
    /// — about 48 µs each — and a token is roughly eighty-five of these
    /// products, so splitting them all cost a hundred and seventy thread
    /// creations per token to do a few million multiplies:
    ///
    /// | threads | tok/s, spawning per call |
    /// |---|---|
    /// | 1 | 142.6 |
    /// | 2 | 65.2 |
    /// | 4 | 33.4 |
    ///
    /// Monotonically slower with more threads, which is the signature of a
    /// fixed cost per call rather than of contention. The workaround was a
    /// threshold of 8192 rows, which left only the output projection being
    /// split — a quarter of the arithmetic, one split a token, everything
    /// else on one core however many threads were asked for.
    ///
    /// The threads now outlive the call (`pool.rs`), so handing them a job
    /// costs an atomic load rather than a `clone3`, and the threshold is
    /// `WORTH_SPLITTING` below — low enough that the attention and
    /// feed-forward projections split too. Same model, same prompt, 144
    /// tokens, best of three:
    ///
    /// | threads | wall | vs one |
    /// |---|---|---|
    /// | 1 | 1.03s | — |
    /// | 2 | 0.62s | 1.66x |
    /// | 4 | 0.55s | 1.87x |
    ///
    /// (Those include about 0.15s of loading, so the generation itself is
    /// nearer 2.2x at four.) The answers are byte-identical at 1, 2, 4 and 8
    /// threads, which is not luck: every row of the output is an independent
    /// sum, so which thread computes it cannot change a bit.
    /// `pool::tests::where_splitting_starts_to_pay` measures the crossover
    /// in-process rather than leaving it to taste, and
    /// `pool::tests::splitting_does_not_change_the_answer` is the bit-equality.
    fn matvec(&self, x: &[f32], xq: &[Act], y: &mut [f32], pool: &Pool) {
        debug_assert_eq!(y.len(), self.out_dim);
        self.matmat(1, x, xq, y, pool);
    }

    /// The same product for `batch` activations at once — see
    /// `quant::matmat_range` for why that is worth doing separately.
    ///
    /// The splitting threshold counts the whole batch, because a batch of
    /// sixteen is sixteen times the work for the same one handoff.
    fn matmat(&self, batch: usize, x: &[f32], xq: &[Act], y: &mut [f32], pool: &Pool) {
        debug_assert_eq!(y.len(), batch * self.out_dim);
        if pool.ways() <= 1 || batch * self.out_dim * self.in_dim < WORTH_SPLITTING {
            quant::matmat_range(
                self.data, self.kind, self.in_dim, batch, x, xq, 0, self.out_dim,
                self.out_dim, y,
            );
            return;
        }
        pool.matmat(self.data, self.kind, self.in_dim, batch, x, xq, self.out_dim, y);
    }
}

struct Block<'a> {
    attn_norm: Vec<f32>,
    wq: W<'a>,
    wk: W<'a>,
    wv: W<'a>,
    wo: W<'a>,
    ffn_norm: Vec<f32>,
    gate: W<'a>,
    up: W<'a>,
    down: W<'a>,
}

/// Scratch buffers, allocated once.
///
/// A token's forward pass would otherwise allocate and free about a dozen
/// vectors, one of them 33039 wide, at every step.
struct Scratch {
    x: Vec<f32>,
    h: Vec<f32>,
    hq: Vec<Act>,
    q: Vec<f32>,
    att: Vec<f32>,
    out: Vec<f32>,
    proj: Vec<f32>,
    gate: Vec<f32>,
    up: Vec<f32>,
    ffn: Vec<f32>,
    ffnq: Vec<Act>,
    logits: Vec<f32>,
}

/// How many prompt tokens go through the model together.
///
/// Every prompt token reads every weight in the model — about 45 MB — so
/// reading a row once and using it for sixteen tokens removes fifteen
/// sixteenths of that traffic. Measured on a 450-token prompt, best of four,
/// against the same binary built with `BATCH` set to 1:
///
/// | threads | one at a time | batched | |
/// |---|---|---|---|
/// | 1 | 3.06s | 2.83s | 1.08x |
/// | 4 | 2.10s | 1.72s | 1.22x |
///
/// **That is far less than the traffic argument predicts, and the gap is the
/// interesting part.** If the weights were the bottleneck this would be
/// several times faster, not a fifth. It is not: the dot products are
/// compute-bound, and what batching removes is the memory stall around them,
/// which turns out to be about a fifth of a prompt token at four threads. The
/// remaining time is the multiplying itself, and the way to make that quicker
/// is better arithmetic per weight rather than fewer passes over them.
///
/// Kept, because a fifth of the wait before a first answer is worth having and
/// costs nothing at all: `a_batch_is_the_same_as_one_at_a_time` shows the
/// logits and the whole key/value cache come out bit-identical.
///
/// Sixteen and not sixty-four because the scratch is `BATCH` copies of every
/// intermediate, and because the row being reused has to stay in L1 while all
/// of the activations are pushed through it: past a point the activations
/// themselves stop fitting and the reuse goes away.
pub const BATCH: usize = 16;

/// Scratch for a batch: the same intermediates as `Scratch`, `BATCH` wide.
///
/// Allocated on the first prompt rather than at load, because a conversation
/// that only ever generates never touches it.
#[derive(Default)]
struct Wide {
    x: Vec<f32>,
    h: Vec<f32>,
    hq: Vec<Act>,
    q: Vec<f32>,
    out: Vec<f32>,
    proj: Vec<f32>,
    gate: Vec<f32>,
    up: Vec<f32>,
    ffn: Vec<f32>,
    ffnq: Vec<Act>,
}

impl Wide {
    fn ready(&mut self, n: usize, c: &Config) {
        if self.x.len() == n * c.dim && self.gate.len() == n * c.hidden {
            return;
        }
        self.x = vec![0.0; n * c.dim];
        self.h = vec![0.0; n * c.dim];
        self.hq = vec![Act::default(); n * c.dim / quant::BLOCK];
        self.q = vec![0.0; n * c.heads * c.head_dim];
        self.out = vec![0.0; n * c.dim];
        self.proj = vec![0.0; n * c.dim];
        self.gate = vec![0.0; n * c.hidden];
        self.up = vec![0.0; n * c.hidden];
        self.ffn = vec![0.0; n * c.hidden];
        self.ffnq = vec![Act::default(); n * c.hidden / quant::BLOCK];
    }
}

pub struct Model<'a> {
    pub config: Config,
    embed: W<'a>,
    blocks: Vec<Block<'a>>,
    out_norm: Vec<f32>,
    output: W<'a>,
    /// Key and value cache, `[layer][pos * kv_dim + i]`.
    kcache: Vec<Vec<f32>>,
    vcache: Vec<Vec<f32>>,
    s: Scratch,
    /// Scratch for a batch of prompt tokens, allocated on first use.
    wide: Wide,
    /// The workers, created once when the model loads and parked between
    /// products. See `pool.rs`.
    pool: Pool,
    /// How many positions the cache holds.
    pub filled: usize,
}

/// Read a 1-D F32 tensor — the norm weights — into a plain vector.
fn norm(g: &Gguf, name: &str, n: usize) -> Result<Vec<f32>, String> {
    let t = g.tensor(name)?;
    if t.elements() != n {
        return Err(format!("{name} has {} weights, expected {n}", t.elements()));
    }
    let mut v = vec![0.0f32; n];
    quant::dequant_row(g.data(t), t.kind, &mut v);
    Ok(v)
}

fn rmsnorm(out: &mut [f32], x: &[f32], w: &[f32], eps: f32) {
    // The sum is accumulated in f64. In f32 it is a 640-term sum of squares of
    // values that reach the tens, which loses low bits steadily; the norm then
    // scales every channel by a slightly wrong number, in every block, at
    // every token. f64 here costs nothing measurable and removes the question.
    let mut ss = 0.0f64;
    for &v in x {
        ss += (v as f64) * (v as f64);
    }
    let scale = (1.0 / ((ss / x.len() as f64) + eps as f64).sqrt()) as f32;
    for i in 0..x.len() {
        out[i] = x[i] * scale * w[i];
    }
}

fn softmax(v: &mut [f32]) {
    let mut max = f32::NEG_INFINITY;
    for &x in v.iter() {
        if x > max {
            max = x;
        }
    }
    let mut sum = 0.0f32;
    for x in v.iter_mut() {
        *x = (*x - max).exp();
        sum += *x;
    }
    let inv = 1.0 / sum;
    for x in v.iter_mut() {
        *x *= inv;
    }
}

/// Rotary embedding, llama's interleaved form: channels `2i` and `2i+1` are
/// one plane, rotated by `pos * base^(-2i/head_dim)`.
///
/// The other convention in circulation splits each head in half and pairs `i`
/// with `i + head_dim/2`. Both are "RoPE" and they are not compatible; a model
/// run with the wrong one produces text that is locally plausible and loses
/// the thread completely over a sentence or two. Which one a GGUF wants is
/// decided by how the weights were permuted at conversion, and for `llama`
/// that is this one.
fn rope(v: &mut [f32], pos: usize, head_dim: usize, base: f32) {
    let mut i = 0;
    while i < head_dim {
        let freq = 1.0 / base.powf(i as f32 / head_dim as f32);
        let theta = pos as f32 * freq;
        let (sin, cos) = theta.sin_cos();
        let a = v[i];
        let b = v[i + 1];
        v[i] = a * cos - b * sin;
        v[i + 1] = a * sin + b * cos;
        i += 2;
    }
}

impl<'a> Model<'a> {
    pub fn load(g: &'a Gguf, threads: usize, ctx: usize) -> Result<Model<'a>, String> {
        let arch = g.string("general.architecture").unwrap_or("");
        if arch != "llama" {
            return Err(format!(
                "general.architecture is {arch:?} — this runtime implements llama"
            ));
        }

        let dim = g.u32("llama.embedding_length")? as usize;
        let hidden = g.u32("llama.feed_forward_length")? as usize;
        let layers = g.u32("llama.block_count")? as usize;
        let heads = g.u32("llama.attention.head_count")? as usize;
        let kv_heads = g.u32("llama.attention.head_count_kv")? as usize;
        let trained = g.u32("llama.context_length")? as usize;
        let eps = g.f32("llama.attention.layer_norm_rms_epsilon").unwrap_or(1e-5);
        let rope_base = g.f32("llama.rope.freq_base").unwrap_or(10000.0);

        if heads == 0 || dim % heads != 0 {
            return Err(format!("{dim} channels do not divide into {heads} heads"));
        }
        if kv_heads == 0 || heads % kv_heads != 0 {
            return Err(format!(
                "{heads} query heads do not group onto {kv_heads} key/value heads"
            ));
        }
        let head_dim = dim / heads;
        if head_dim % 2 != 0 {
            return Err(format!("head dimension {head_dim} is odd — rotary needs pairs"));
        }

        // Asked for more than it was trained on, it is given what it was
        // trained on. Rotary embeddings past the training length do not fail,
        // they just stop meaning anything, and an assistant that degrades into
        // noise at message forty is worse than one that forgets message one.
        let ctx = ctx.clamp(1, trained);

        let embed = W::get(g, "token_embd.weight")?;
        let vocab = embed.out_dim;
        let kv_dim = kv_heads * head_dim;

        let mut blocks = Vec::with_capacity(layers);
        for l in 0..layers {
            blocks.push(Block {
                attn_norm: norm(g, &format!("blk.{l}.attn_norm.weight"), dim)?,
                wq: W::get(g, &format!("blk.{l}.attn_q.weight"))?.expect(dim, dim, "attn_q")?,
                wk: W::get(g, &format!("blk.{l}.attn_k.weight"))?.expect(dim, kv_dim, "attn_k")?,
                wv: W::get(g, &format!("blk.{l}.attn_v.weight"))?.expect(dim, kv_dim, "attn_v")?,
                wo: W::get(g, &format!("blk.{l}.attn_output.weight"))?.expect(dim, dim, "attn_output")?,
                ffn_norm: norm(g, &format!("blk.{l}.ffn_norm.weight"), dim)?,
                gate: W::get(g, &format!("blk.{l}.ffn_gate.weight"))?.expect(dim, hidden, "ffn_gate")?,
                up: W::get(g, &format!("blk.{l}.ffn_up.weight"))?.expect(dim, hidden, "ffn_up")?,
                down: W::get(g, &format!("blk.{l}.ffn_down.weight"))?.expect(hidden, dim, "ffn_down")?,
            });
        }

        let out_norm = norm(g, "output_norm.weight", dim)?;
        // Some llama exports tie the output projection to the embedding table
        // and ship no `output.weight`. Tiny 1.1 has its own, but falling back
        // costs one line and turns "the model has no tensor called
        // output.weight" into a model that runs.
        let output = match W::get(g, "output.weight") {
            Ok(w) => w.expect(dim, vocab, "output")?,
            Err(_) => W::get(g, "token_embd.weight")?,
        };

        let config = Config {
            dim,
            hidden,
            layers,
            heads,
            kv_heads,
            head_dim,
            ctx,
            eps,
            rope_base,
            vocab,
        };

        // Say what the model is made of, once, at load.
        //
        // Which quantisation a tensor uses decides which dot product runs, and
        // those differ by four times in speed — so "why is this slow" and
        // "which loop should I optimise" are the same question, and neither
        // could be answered from outside. It is one line and it is printed
        // where a person looking at `journalctl -t starx` will see it.
        //
        // The output projection is called out separately because it is a
        // quarter of the arithmetic in a forward pass on its own: 33039 rows
        // against 640.
        let mut kinds: Vec<(Kind, usize)> = Vec::new();
        let mut note = |k: Kind| {
            match kinds.iter_mut().find(|(c, _)| *c == k) {
                Some((_, n)) => *n += 1,
                None => kinds.push((k, 1)),
            }
        };
        note(embed.kind);
        note(output.kind);
        for b in &blocks {
            for w in [&b.wq, &b.wk, &b.wv, &b.wo, &b.gate, &b.up, &b.down] {
                note(w.kind);
            }
        }
        kinds.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        let summary: Vec<String> = kinds
            .iter()
            .map(|(k, n)| format!("{k:?} x{n}"))
            .collect();
        // The key/value cache is sized here and it is not small.
        //
        // `ctx * kv_dim` floats per layer, twice, allocated up front whether
        // or not a conversation ever gets that long. At ctx 2048 that can be
        // more than the weights are, and it is invisible from outside: the
        // process simply has a resident size nobody can account for. So it is
        // printed next to the thing people do think about.
        let kv_bytes = 2 * blocks.len() * ctx * kv_dim * 4;
        eprintln!(
            "[starx-infer] {} layers, {} tensors: {} — output is {:?}",
            blocks.len(),
            kinds.iter().map(|(_, n)| n).sum::<usize>(),
            summary.join(", "),
            output.kind,
        );
        eprintln!(
            "[starx-infer] kv cache {} MB at ctx {} ({} kv dim)",
            kv_bytes / (1024 * 1024),
            ctx,
            kv_dim,
        );

        Ok(Model {
            embed,
            blocks,
            out_norm,
            output,
            kcache: (0..layers).map(|_| vec![0.0; ctx * kv_dim]).collect(),
            vcache: (0..layers).map(|_| vec![0.0; ctx * kv_dim]).collect(),
            s: Scratch {
                x: vec![0.0; dim],
                h: vec![0.0; dim],
                hq: Vec::new(),
                q: vec![0.0; dim],
                att: vec![0.0; ctx],
                out: vec![0.0; dim],
                proj: vec![0.0; dim],
                gate: vec![0.0; hidden],
                up: vec![0.0; hidden],
                ffn: vec![0.0; hidden],
                ffnq: Vec::new(),
                logits: vec![0.0; vocab],
            },
            wide: Wide::default(),
            pool: Pool::new(threads.max(1)),
            filled: 0,
            config,
        })
    }

    /// Forget everything. The cache is not cleared, only declared empty —
    /// every position is overwritten before it is read.
    pub fn reset(&mut self) {
        self.filled = 0;
    }

    /// Run several tokens at once, at positions `pos0 ..  pos0 + n`.
    ///
    /// **This is for reading a prompt.** Every token of a prompt reads every
    /// weight in the model — 45 MB of memory traffic each — and a
    /// three-hundred-token briefing pays that three hundred times. Pushing
    /// sixteen through together reads those weights once for sixteen tokens,
    /// which is worth about 1.2x; `BATCH` has the measurement and what the
    /// modest size of it says about where a prompt's time really goes.
    ///
    /// It cannot be used for generation: token `n+1` is chosen from the logits
    /// of token `n`, so there is nothing to batch. A prompt is different only
    /// because all of its tokens are already known.
    ///
    /// The arithmetic is not rearranged — `matmat_range` calls exactly the dot
    /// product `forward` would have, in the same order, on the same numbers —
    /// so the logits are bit-identical to running the tokens one at a time,
    /// and `a_batch_is_the_same_as_one_at_a_time` checks that on a whole small
    /// model rather than on one product.
    ///
    /// Attention is still per token, and still causal by construction: keys
    /// and values for the whole batch are written before any of it is scored,
    /// but token `t` is only ever scored against positions up to its own.
    pub fn forward_batch(&mut self, tokens: &[u32], pos0: usize, want_logits: bool) -> &[f32] {
        let n = tokens.len();
        if n <= 1 {
            let t = tokens.first().copied().unwrap_or(0);
            return self.forward(t, pos0, want_logits);
        }
        let c = self.config.clone();
        let kv_dim = c.kv_heads * c.head_dim;
        let group = c.heads / c.kv_heads;
        let scale = 1.0 / (c.head_dim as f32).sqrt();
        let qb = c.dim / quant::BLOCK;
        let fb = c.hidden / quant::BLOCK;

        self.wide.ready(n, &c);
        let w = &mut self.wide;

        let row_bytes = self.embed.kind.row_bytes(self.embed.in_dim);
        for (t, &token) in tokens.iter().enumerate() {
            let at = (token as usize).min(c.vocab - 1) * row_bytes;
            quant::dequant_row(
                &self.embed.data[at..at + row_bytes],
                self.embed.kind,
                &mut w.x[t * c.dim..(t + 1) * c.dim],
            );
        }

        for (l, b) in self.blocks.iter().enumerate() {
            for t in 0..n {
                rmsnorm(
                    &mut w.h[t * c.dim..(t + 1) * c.dim],
                    &w.x[t * c.dim..(t + 1) * c.dim],
                    &b.attn_norm,
                    c.eps,
                );
                quant::quantize_into(
                    &w.h[t * c.dim..(t + 1) * c.dim],
                    &mut w.hq[t * qb..(t + 1) * qb],
                );
            }

            let kv_at = pos0 * kv_dim;
            b.wq.matmat(n, &w.h, &w.hq, &mut w.q, &self.pool);
            b.wk.matmat(
                n,
                &w.h,
                &w.hq,
                &mut self.kcache[l][kv_at..kv_at + n * kv_dim],
                &self.pool,
            );
            b.wv.matmat(
                n,
                &w.h,
                &w.hq,
                &mut self.vcache[l][kv_at..kv_at + n * kv_dim],
                &self.pool,
            );

            for t in 0..n {
                let pos = pos0 + t;
                for hh in 0..c.heads {
                    let o = t * c.heads * c.head_dim + hh * c.head_dim;
                    rope(&mut w.q[o..o + c.head_dim], pos, c.head_dim, c.rope_base);
                }
                for kh in 0..c.kv_heads {
                    let o = (pos * kv_dim) + kh * c.head_dim;
                    rope(
                        &mut self.kcache[l][o..o + c.head_dim],
                        pos,
                        c.head_dim,
                        c.rope_base,
                    );
                }
            }

            for t in 0..n {
                let pos = pos0 + t;
                for hh in 0..c.heads {
                    let kh = hh / group;
                    let qo = t * c.heads * c.head_dim + hh * c.head_dim;
                    let q = &w.q[qo..qo + c.head_dim];

                    let att = &mut self.s.att[..=pos];
                    for (p, a) in att.iter_mut().enumerate() {
                        let k = &self.kcache[l][p * kv_dim + kh * c.head_dim..][..c.head_dim];
                        let mut d = 0.0f32;
                        for i in 0..c.head_dim {
                            d += q[i] * k[i];
                        }
                        *a = d * scale;
                    }
                    softmax(att);

                    let oo = t * c.dim + hh * c.head_dim;
                    let out = &mut w.out[oo..oo + c.head_dim];
                    out.fill(0.0);
                    for (p, &a) in att.iter().enumerate() {
                        let v = &self.vcache[l][p * kv_dim + kh * c.head_dim..][..c.head_dim];
                        for i in 0..c.head_dim {
                            out[i] += a * v[i];
                        }
                    }
                }
            }

            for t in 0..n {
                quant::quantize_into(
                    &w.out[t * c.dim..(t + 1) * c.dim],
                    &mut w.hq[t * qb..(t + 1) * qb],
                );
            }
            b.wo.matmat(n, &w.out, &w.hq, &mut w.proj, &self.pool);
            for i in 0..n * c.dim {
                w.x[i] += w.proj[i];
            }

            for t in 0..n {
                rmsnorm(
                    &mut w.h[t * c.dim..(t + 1) * c.dim],
                    &w.x[t * c.dim..(t + 1) * c.dim],
                    &b.ffn_norm,
                    c.eps,
                );
                quant::quantize_into(
                    &w.h[t * c.dim..(t + 1) * c.dim],
                    &mut w.hq[t * qb..(t + 1) * qb],
                );
            }
            b.gate.matmat(n, &w.h, &w.hq, &mut w.gate, &self.pool);
            b.up.matmat(n, &w.h, &w.hq, &mut w.up, &self.pool);
            for i in 0..n * c.hidden {
                let g = w.gate[i];
                w.ffn[i] = (g / (1.0 + (-g).exp())) * w.up[i];
            }
            for t in 0..n {
                quant::quantize_into(
                    &w.ffn[t * c.hidden..(t + 1) * c.hidden],
                    &mut w.ffnq[t * fb..(t + 1) * fb],
                );
            }
            b.down.matmat(n, &w.ffn, &w.ffnq, &mut w.proj, &self.pool);
            for i in 0..n * c.dim {
                w.x[i] += w.proj[i];
            }
        }

        self.filled = self.filled.max(pos0 + n);

        if !want_logits {
            return &[];
        }
        // Only the last token's logits are ever wanted, and the output
        // projection is 33039 rows: doing it for all sixteen would cost more
        // than the batch saves.
        self.s.x.copy_from_slice(&self.wide.x[(n - 1) * c.dim..n * c.dim]);
        let s = &mut self.s;
        rmsnorm(&mut s.h, &s.x, &self.out_norm, c.eps);
        quant::quantize(&s.h, &mut s.hq);
        self.output.matvec(&s.h, &s.hq, &mut s.logits, &self.pool);
        &s.logits
    }

    /// Run one token at position `pos`.
    ///
    /// `want_logits` is false for every prompt token but the last. The output
    /// projection is 33039 rows against 640 — a quarter of the arithmetic in
    /// the whole forward pass — and its result is thrown away for a token
    /// whose successor is already known.
    pub fn forward(&mut self, token: u32, pos: usize, want_logits: bool) -> &[f32] {
        let c = &self.config;
        let kv_dim = c.kv_heads * c.head_dim;
        let group = c.heads / c.kv_heads;
        let scale = 1.0 / (c.head_dim as f32).sqrt();
        let s = &mut self.s;

        // Embedding: one row of the table, expanded.
        let row_bytes = self.embed.kind.row_bytes(self.embed.in_dim);
        let at = (token as usize).min(c.vocab - 1) * row_bytes;
        quant::dequant_row(
            &self.embed.data[at..at + row_bytes],
            self.embed.kind,
            &mut s.x,
        );

        for (l, b) in self.blocks.iter().enumerate() {
            rmsnorm(&mut s.h, &s.x, &b.attn_norm, c.eps);
            quant::quantize(&s.h, &mut s.hq);

            let kv_at = pos * kv_dim;
            b.wq.matvec(&s.h, &s.hq, &mut s.q, &self.pool);
            b.wk.matvec(
                &s.h,
                &s.hq,
                &mut self.kcache[l][kv_at..kv_at + kv_dim],
                &self.pool,
            );
            b.wv.matvec(
                &s.h,
                &s.hq,
                &mut self.vcache[l][kv_at..kv_at + kv_dim],
                &self.pool,
            );

            // Rotate the queries and this position's keys. Values are not
            // rotated, and earlier keys were rotated when they were written.
            for hh in 0..c.heads {
                rope(
                    &mut s.q[hh * c.head_dim..(hh + 1) * c.head_dim],
                    pos,
                    c.head_dim,
                    c.rope_base,
                );
            }
            for kh in 0..c.kv_heads {
                let o = kv_at + kh * c.head_dim;
                rope(
                    &mut self.kcache[l][o..o + c.head_dim],
                    pos,
                    c.head_dim,
                    c.rope_base,
                );
            }

            // Attention is scalar and on one thread, and that is a deliberate
            // place to have stopped rather than an oversight.
            //
            // Measured, by building the same source with this section removed
            // and timing a 450-token prompt at four threads: **35% of a prompt
            // token**. It grows with position while the weight products do
            // not, so it is a larger share of a long conversation than of a
            // short one, and it is the largest single thing left.
            //
            // Two things were ruled out on the way to that number. The `exp`
            // in the softmax costs nothing measurable — replacing it with a
            // constant was 1.33s against 1.29s, which is noise — so the cost
            // is the two dot products here and not libm. And a first attempt
            // to measure it by stubbing `exp` to a plain subtraction came back
            // *slower* than doing the work, because the sums then went to NaN
            // and NaN arithmetic is slow: a stub has to leave the numbers
            // finite or it measures itself.
            //
            // What it is not is a candidate for the AVX2 treatment the weight
            // products got. Those are bit-exact against the scalar path
            // because the accumulator is an integer; these are f32, so any
            // vectorisation reassociates the sum and changes the answer — and
            // the answer matching llama.cpp token for token on Q8_0 is the
            // evidence this whole runtime rests on. Splitting the heads across
            // the pool would keep every sum where it is and is the way in.
            for hh in 0..c.heads {
                let kh = hh / group;
                let q = &s.q[hh * c.head_dim..(hh + 1) * c.head_dim];

                // Causal by construction: only positions up to `pos` are
                // scored, so there is no mask to get wrong.
                let att = &mut s.att[..=pos];
                for (t, a) in att.iter_mut().enumerate() {
                    let k = &self.kcache[l][t * kv_dim + kh * c.head_dim..][..c.head_dim];
                    let mut dot = 0.0f32;
                    for i in 0..c.head_dim {
                        dot += q[i] * k[i];
                    }
                    *a = dot * scale;
                }
                softmax(att);

                let out = &mut s.out[hh * c.head_dim..(hh + 1) * c.head_dim];
                out.fill(0.0);
                for (t, &a) in att.iter().enumerate() {
                    let v = &self.vcache[l][t * kv_dim + kh * c.head_dim..][..c.head_dim];
                    for i in 0..c.head_dim {
                        out[i] += a * v[i];
                    }
                }
            }

            quant::quantize(&s.out, &mut s.hq);
            b.wo.matvec(&s.out, &s.hq, &mut s.proj, &self.pool);
            for i in 0..c.dim {
                s.x[i] += s.proj[i];
            }

            rmsnorm(&mut s.h, &s.x, &b.ffn_norm, c.eps);
            quant::quantize(&s.h, &mut s.hq);
            b.gate.matvec(&s.h, &s.hq, &mut s.gate, &self.pool);
            b.up.matvec(&s.h, &s.hq, &mut s.up, &self.pool);

            // SwiGLU: silu(gate) * up.
            for i in 0..c.hidden {
                let g = s.gate[i];
                s.ffn[i] = (g / (1.0 + (-g).exp())) * s.up[i];
            }

            quant::quantize(&s.ffn, &mut s.ffnq);
            b.down.matvec(&s.ffn, &s.ffnq, &mut s.proj, &self.pool);
            for i in 0..c.dim {
                s.x[i] += s.proj[i];
            }
        }

        self.filled = self.filled.max(pos + 1);

        if !want_logits {
            return &[];
        }
        rmsnorm(&mut s.h, &s.x, &self.out_norm, c.eps);
        quant::quantize(&s.h, &mut s.hq);
        self.output
            .matvec(&s.h, &s.hq, &mut s.logits, &self.pool);
        &s.logits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A whole model, small, built here rather than read from a file.
    ///
    /// `Model::load` needs a GGUF and a GGUF needs a file, and the thing worth
    /// testing — that a batch of tokens and the same tokens one at a time give
    /// the same answer — is a property of the forward pass rather than of the
    /// reader. So the weights are made up, deterministically, and the shape is
    /// the smallest one that still has everything: grouped-query attention
    /// (4 heads over 2 key/value heads), a SwiGLU wider than the residual, and
    /// more than one block, so a mistake in how a batch carries the residual
    /// stream forward has somewhere to show up.
    fn toy(threads: usize) -> Model<'static> {
        let c = Config {
            dim: 64,
            hidden: 128,
            layers: 2,
            heads: 4,
            kv_heads: 2,
            head_dim: 16,
            ctx: 64,
            eps: 1e-5,
            rope_base: 10000.0,
            vocab: 32,
        };
        // A small LCG: the weights have to vary in both directions so that a
        // transposed or shifted index cannot come out looking right, and they
        // have to be the same on every run so a failure is reproducible.
        // A `Cell` rather than a `mut` capture, so that the two closures
        // below can both draw from it: two `FnMut`s over the same variable
        // cannot coexist.
        let seed = std::cell::Cell::new(0x2545F491u32);
        let next = || {
            let s = seed.get().wrapping_mul(1664525).wrapping_add(1013904223);
            seed.set(s);
            ((s >> 8) as f32 / 8388608.0 - 1.0) * 0.1
        };
        let w = |rows: usize, cols: usize| -> W<'static> {
            let mut v = Vec::with_capacity(rows * cols * 4);
            for _ in 0..rows * cols {
                v.extend_from_slice(&next().to_le_bytes());
            }
            W {
                data: Box::leak(v.into_boxed_slice()),
                kind: Kind::F32,
                in_dim: cols,
                out_dim: rows,
            }
        };
        let norm = |n: usize| -> Vec<f32> { (0..n).map(|_| 1.0 + next()).collect() };

        let kv_dim = c.kv_heads * c.head_dim;
        let blocks = (0..c.layers)
            .map(|_| Block {
                attn_norm: norm(c.dim),
                wq: w(c.heads * c.head_dim, c.dim),
                wk: w(kv_dim, c.dim),
                wv: w(kv_dim, c.dim),
                wo: w(c.dim, c.heads * c.head_dim),
                ffn_norm: norm(c.dim),
                gate: w(c.hidden, c.dim),
                up: w(c.hidden, c.dim),
                down: w(c.dim, c.hidden),
            })
            .collect();

        Model {
            embed: w(c.vocab, c.dim),
            blocks,
            out_norm: norm(c.dim),
            output: w(c.vocab, c.dim),
            kcache: (0..c.layers).map(|_| vec![0.0; c.ctx * kv_dim]).collect(),
            vcache: (0..c.layers).map(|_| vec![0.0; c.ctx * kv_dim]).collect(),
            s: Scratch {
                x: vec![0.0; c.dim],
                h: vec![0.0; c.dim],
                hq: Vec::new(),
                q: vec![0.0; c.heads * c.head_dim],
                att: vec![0.0; c.ctx],
                out: vec![0.0; c.dim],
                proj: vec![0.0; c.dim],
                gate: vec![0.0; c.hidden],
                up: vec![0.0; c.hidden],
                ffn: vec![0.0; c.hidden],
                ffnq: Vec::new(),
                logits: vec![0.0; c.vocab],
            },
            wide: Wide::default(),
            pool: Pool::new(threads),
            filled: 0,
            config: c,
        }
    }

    /// **A batch has to be the same arithmetic, not merely similar.**
    ///
    /// Reading a prompt sixteen tokens at a time instead of one is worth
    /// several seconds on a first question, and it is only safe to do because
    /// nothing about a single dot product changes: `matmat_range` calls the
    /// same function on the same numbers in the same order. So the test is
    /// `to_bits()` equality and not a tolerance — anything else would pass
    /// while quietly giving a different answer to the same question, which is
    /// exactly the failure a person would report as "it got worse".
    ///
    /// The key/value cache is compared as well as the logits. Logits alone
    /// would miss a batch that wrote position `t` to slot `t-1`, because the
    /// last token's own row is right either way and its attention over a
    /// slightly wrong prefix is still a plausible number.
    #[test]
    fn a_batch_is_the_same_as_one_at_a_time() {
        let ids: Vec<u32> = vec![3, 1, 4, 1, 5, 9, 2, 6, 5, 3, 5, 8, 9, 7, 9, 3, 2, 3, 8, 4];

        for threads in [1usize, 3] {
            let mut one = toy(threads);
            let mut want = Vec::new();
            for (i, &t) in ids.iter().enumerate() {
                let l = one.forward(t, i, i == ids.len() - 1);
                if i == ids.len() - 1 {
                    want = l.to_vec();
                }
            }

            // The same tokens, in batches, crossing a batch boundary — 20
            // tokens at BATCH 16 is one full batch and a short one, which is
            // what a real prompt does and where an off-by-one in `pos0` lives.
            let mut many = toy(threads);
            let mut at = 0;
            let mut got = Vec::new();
            while at < ids.len() {
                let n = BATCH.min(ids.len() - at);
                let l = many.forward_batch(&ids[at..at + n], at, at + n == ids.len());
                if at + n == ids.len() {
                    got = l.to_vec();
                }
                at += n;
            }

            assert_eq!(want.len(), got.len());
            for (i, (a, b)) in want.iter().zip(got.iter()).enumerate() {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "logit {i} differs at {threads} threads: {a} vs {b}"
                );
            }
            for l in 0..one.config.layers {
                assert_eq!(one.kcache[l], many.kcache[l], "keys of layer {l}");
                assert_eq!(one.vcache[l], many.vcache[l], "values of layer {l}");
            }
            assert_eq!(one.filled, many.filled);
        }
    }

    /// A batch of one is the ordinary path, and has to stay that way: it is
    /// what a one-token prompt and the tail of every other prompt take.
    #[test]
    fn a_batch_of_one_is_a_single_token() {
        let mut a = toy(2);
        let mut b = toy(2);
        let want = a.forward(7, 0, true).to_vec();
        let got = b.forward_batch(&[7], 0, true).to_vec();
        assert_eq!(want.len(), got.len());
        assert!(want.iter().zip(&got).all(|(x, y)| x.to_bits() == y.to_bits()));
    }

    #[test]
    fn rmsnorm_normalises() {
        let x = [3.0f32, 4.0, 0.0, 0.0];
        let w = [1.0f32; 4];
        let mut out = [0.0f32; 4];
        rmsnorm(&mut out, &x, &w, 0.0);
        // rms of (3,4,0,0) is sqrt(25/4) = 2.5.
        assert!((out[0] - 1.2).abs() < 1e-5, "{out:?}");
        assert!((out[1] - 1.6).abs() < 1e-5, "{out:?}");
    }

    #[test]
    fn softmax_sums_to_one_and_survives_large_inputs() {
        let mut v = [1.0f32, 2.0, 3.0];
        softmax(&mut v);
        assert!((v.iter().sum::<f32>() - 1.0).abs() < 1e-6);
        assert!(v[2] > v[1] && v[1] > v[0]);

        // Without subtracting the maximum this overflows to NaN.
        let mut big = [1000.0f32, 1001.0];
        softmax(&mut big);
        assert!((big.iter().sum::<f32>() - 1.0).abs() < 1e-6, "{big:?}");
    }

    /// Position zero must not rotate anything, and the rotation must preserve
    /// length. Both hold for either RoPE convention, which is the point: these
    /// catch an arithmetic slip, not the convention itself. The convention is
    /// settled against llama.cpp's output in scripts/infer-check.py.
    #[test]
    fn rope_at_zero_is_identity_and_preserves_norm() {
        let mut v = [0.3f32, -0.7, 1.1, 0.2];
        let before = v;
        rope(&mut v, 0, 4, 10000.0);
        assert_eq!(v, before);

        let mut v = [0.3f32, -0.7, 1.1, 0.2];
        let n0: f32 = v.iter().map(|x| x * x).sum();
        rope(&mut v, 7, 4, 10000.0);
        let n1: f32 = v.iter().map(|x| x * x).sum();
        assert!((n0 - n1).abs() < 1e-5, "rotation changed the norm");
        assert!(v != [0.3f32, -0.7, 1.1, 0.2], "position 7 should rotate");
    }
}
