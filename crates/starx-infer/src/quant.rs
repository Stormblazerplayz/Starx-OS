//! The arithmetic: dequantisation, and the matrix-vector product that is
//! almost all of the time a token costs.
//!
//! The weights stay quantised in memory and the *activation* is quantised
//! instead, to 8 bits, once per product. Then a row of Q8_0 or Q5_1 weights
//! and a row of 8-bit activations multiply out as an integer dot product with
//! two scale factors applied at the end.
//!
//! That is worth spelling out because the obvious alternative — dequantise the
//! weights to f32 and use ordinary floating-point — is both slower and much
//! larger. Larger because f32 weights are 200 MB against 85 MB, on a desktop
//! that idles at ~590 MB total; slower because the dequantisation is then
//! per-product rather than folded into the multiply, and because eight-bit
//! integer multiply-accumulate is what the vector units are quickest at.
//!
//! **Each dot product exists twice: a scalar version and an AVX2 one**, chosen
//! at runtime by `has_avx2`. The binary cannot be compiled for AVX2 because it
//! has to boot on whatever a VM presents, and it would die with an illegal
//! instruction at the first question asked. llama.cpp answers this by shipping
//! a `libggml-cpu-<microarch>.so` for each and opening the right one, which is
//! most of why it needed a directory of libraries; one binary with a cached
//! `is_x86_feature_detected!` is the same idea without them.
//!
//! Hoping the optimiser would do it was tried first and does not work. Shaping
//! the scalar loops for LLVM — fixed trip counts, no early exits, fixed-size
//! arrays instead of slices — bought 1.05x on Q8_0 and 1.14x on Q5_1.
//! Hand-written AVX2 is **4.1x** on Q5_1, which is the loop that matters:
//! `tiny11.gguf` is Q5_1 x87 against Q8_0 x13.
//!
//! **The two versions produce identical bits**, and that is checked rather than
//! hoped for. The accumulator is an integer and integer addition is
//! associative, so grouping the 32 products differently cannot change the
//! total; only the final scaling is floating point and it is unchanged. So the
//! tests compare `to_bits()`, not a tolerance — which is what caught the
//! `_mm256_sign_epi8` formulation being wrong for -128.

use crate::gguf::Kind;

/// Elements per block, for both the weights and the quantised activation.
pub const BLOCK: usize = 32;

/// One block of quantised activation.
///
/// This is ggml's Q8_1 in all but name: eight-bit values, the scale that
/// restores them, and the sum of the block.
///
/// `sum` exists for the Q5_1 weights. Those store a value as `d * q + m`, so a
/// dot product against them expands to `d*dx*Σ(q·qx) + m*dx*Σqx`. The first
/// term is the integer dot product; the second needs the plain sum of the
/// activation block, which is free to accumulate here and expensive to
/// recompute per weight row — and there are 33039 of those in the output
/// projection alone.
#[derive(Clone, Copy)]
pub struct Act {
    /// Scale: the original value is `d * q`.
    pub d: f32,
    /// `d * Σq` — the block's total, already scaled.
    pub sum: f32,
    pub q: [i8; BLOCK],
}

impl Default for Act {
    fn default() -> Self {
        Act {
            d: 0.0,
            sum: 0.0,
            q: [0; BLOCK],
        }
    }
}

/// Quantise an activation vector into 8-bit blocks.
///
/// Symmetric round-to-nearest against the block's largest magnitude, which is
/// what the weights were quantised against and so keeps the two consistent.
pub fn quantize(x: &[f32], out: &mut Vec<Act>) {
    out.clear();
    out.resize(x.len() / BLOCK, Act::default());
    quantize_into(x, out);
}

/// The same, into somewhere that already exists.
///
/// A batch keeps every token's blocks in one vector, so quantising a token
/// means writing a run of it rather than filling a vector of its own.
pub fn quantize_into(x: &[f32], out: &mut [Act]) {
    debug_assert!(x.len() % BLOCK == 0, "activation length must be a whole number of blocks");
    debug_assert_eq!(out.len(), x.len() / BLOCK);

    for (chunk, slot) in x.chunks_exact(BLOCK).zip(out.iter_mut()) {
        let mut amax = 0.0f32;
        for &v in chunk {
            let a = v.abs();
            if a > amax {
                amax = a;
            }
        }

        // An all-zero block is not a special case worth branching on later, so
        // it is given a zero scale here and falls through the same path.
        let d = amax / 127.0;
        let inv = if d > 0.0 { 1.0 / d } else { 0.0 };

        let mut b = Act {
            d,
            sum: 0.0,
            q: [0; BLOCK],
        };
        let mut isum: i32 = 0;
        for (i, &v) in chunk.iter().enumerate() {
            // round-half-away-from-zero, and clamped: 127.4999 rounds to 127,
            // but a value that lands exactly on amax must not round to 128 and
            // wrap the i8.
            let q = (v * inv).round().clamp(-127.0, 127.0) as i32;
            b.q[i] = q as i8;
            isum += q;
        }
        b.sum = d * isum as f32;
        *slot = b;
    }
}

/// IEEE half to f32.
///
/// Written out rather than using `f16`: that is unstable in the standard
/// library, and the whole conversion is a dozen integer operations.
#[inline]
pub fn half(bits: u16) -> f32 {
    let sign = (bits as u32 & 0x8000) << 16;
    let exp = (bits >> 10) & 0x1f;
    let man = bits as u32 & 0x3ff;

    if exp == 0 {
        // Zero or subnormal. Subnormal halves are ordinary f32 numbers, so the
        // value is just built by arithmetic rather than by bit-fiddling.
        if man == 0 {
            return f32::from_bits(sign);
        }
        let v = man as f32 * (1.0 / 16777216.0); // 2^-24
        return f32::from_bits(sign | v.to_bits());
    }
    if exp == 0x1f {
        // Infinity or NaN. Weights should contain neither, but a file that
        // does should produce a visible NaN rather than a quiet wrong number.
        return f32::from_bits(sign | 0x7f80_0000 | (man << 13));
    }
    // Rebias 15 to 127.
    f32::from_bits(sign | ((exp as u32 + 112) << 23) | (man << 13))
}

#[inline]
fn half_at(b: &[u8], at: usize) -> f32 {
    half(u16::from_le_bytes([b[at], b[at + 1]]))
}

/// Dot product of one Q8_0 weight row with a quantised activation.
#[inline]
fn dot_q8_0(row: &[u8], act: &[Act]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if has_avx2() {
        return unsafe { dot_q8_0_avx2(row, act) };
    }
    dot_q8_0_scalar(row, act)
}

/// Q8_0 in AVX2, bit-exact with the scalar loop for the same reason
/// `dot_q5_1_avx2` is: the accumulator is an integer.
///
/// Widened to i16 rather than using the `maddubs` trick, on purpose.
///
/// `_mm256_maddubs_epi16` wants its first operand **unsigned** and both of
/// these are signed. The usual answer, llama.cpp's included, is to move the
/// sign across — `|w|` for the weights and the weight's sign applied to the
/// activation, which leaves each product unchanged. It is faster than this,
/// and it is **wrong for -128**: negating -128 in an `i8` overflows back to
/// -128, so a weight and an activation that are both -128 give -16384 where
/// the answer is +16384.
///
/// Real Q8_0 data never contains -128 — the quantiser divides by `max/127`,
/// so nothing rounds past ±127 — and on real weights the trick is exact. It
/// was still the wrong thing to ship: the guarantee lives in a different file
/// from the code relying on it, nothing checks that a `.gguf` obeys it, and
/// the failure is a silently wrong number rather than a crash.
/// `the_fast_dot_product_is_the_same_arithmetic` generates the full `i8`
/// range and caught it.
///
/// `_mm256_cvtepi8_epi16` sign-extends sixteen lanes at a time, and
/// `_mm256_madd_epi16` then multiplies and pair-sums in i32, which cannot
/// overflow for any `i8` input. Two loads become four converts, and the result
/// is exact for every possible file.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_q8_0_avx2(row: &[u8], act: &[Act]) -> f32 {
    use core::arch::x86_64::*;
    let mut sum = 0.0f32;
    for (b, a) in row.chunks_exact(34).zip(act) {
        let d = half_at(b, 0);
        let w = _mm256_loadu_si256(b.as_ptr().add(2) as *const __m256i);
        let q = _mm256_loadu_si256(a.q.as_ptr() as *const __m256i);

        let w_lo = _mm256_cvtepi8_epi16(_mm256_castsi256_si128(w));
        let w_hi = _mm256_cvtepi8_epi16(_mm256_extracti128_si256(w, 1));
        let q_lo = _mm256_cvtepi8_epi16(_mm256_castsi256_si128(q));
        let q_hi = _mm256_cvtepi8_epi16(_mm256_extracti128_si256(q, 1));
        let quads = _mm256_add_epi32(
            _mm256_madd_epi16(w_lo, q_lo),
            _mm256_madd_epi16(w_hi, q_hi),
        );

        let lo = _mm256_castsi256_si128(quads);
        let hi = _mm256_extracti128_si256(quads, 1);
        let f4 = _mm_add_epi32(lo, hi);
        let f2 = _mm_add_epi32(f4, _mm_shuffle_epi32(f4, 0b0100_1110));
        let f1 = _mm_add_epi32(f2, _mm_shuffle_epi32(f2, 0b0001_0001));

        sum += d * a.d * _mm_cvtsi128_si32(f1) as f32;
    }
    sum
}

#[inline]
fn dot_q8_0_scalar(row: &[u8], act: &[Act]) -> f32 {
    let mut sum = 0.0f32;
    for (b, a) in row.chunks_exact(34).zip(act) {
        let d = half_at(b, 0);

        // A fixed-size array rather than a slice: `chunks_exact(34)` yields
        // `&[u8]`, whose length the compiler cannot see, so the loop below
        // carries a bounds check per element. `a.q` is already
        // `[i8; BLOCK]`, so the weight side was the only opaque one.
        //
        // **Worth about 1.05x, measured, not the several-fold this kind of
        // change is supposed to buy.** Kept because it is not slower and says
        // what the code means, but the bounds checks were never where the time
        // went — and this is the path a machine without AVX2 takes, so it is
        // worth keeping tidy rather than fast. Everything else runs
        // `dot_q8_0_avx2` above.
        let q: &[u8; BLOCK] = b[2..34].try_into().expect("a Q8_0 block is 34 bytes");

        // i32 is enough: 32 products of two values in [-127, 127] cannot
        // exceed 32 * 16129, which is about 516k.
        let mut acc: i32 = 0;
        for i in 0..BLOCK {
            acc += (q[i] as i8 as i32) * (a.q[i] as i32);
        }
        sum += d * a.d * acc as f32;
    }
    sum
}

/// Is AVX2 available on this machine? Asked once, remembered.
///
/// The image has to boot on whatever the VM presents, so the binary cannot be
/// compiled for AVX2 -- it would crash with an illegal instruction on a CPU
/// that lacks it, at the first question asked in the panel. llama.cpp solves
/// this by shipping a `libggml-cpu-<microarch>.so` for each and opening the
/// right one at runtime, which is most of why it needed a directory of its own
/// (see build-iso.sh). One binary with a runtime check is the same idea
/// without the directory.
///
/// `Relaxed` is enough: the answer is a property of the CPU, every thread
/// computes the same one, and a race just means two threads both ask cpuid.
#[cfg(target_arch = "x86_64")]
fn has_avx2() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    static KNOWN: AtomicU8 = AtomicU8::new(0);
    match KNOWN.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let yes = std::arch::is_x86_feature_detected!("avx2");
            KNOWN.store(if yes { 1 } else { 2 }, Ordering::Relaxed);
            yes
        }
    }
}

/// Dot product of one Q5_1 weight row with a quantised activation.
///
/// Q5_1 packs 32 five-bit values as 16 bytes of low nibbles plus a 32-bit word
/// of high bits, and stores an offset alongside the scale. The awkward part is
/// the interleave: the low nibble of byte `j` is element `j`, and its high
/// nibble is element `j + 16`, not `2j + 1`. Getting that backwards produces a
/// model that loads, runs at full speed, and writes gibberish.
///
/// This is the hot loop: `tiny11.gguf` is Q5_1, so almost every multiply the
/// model does comes through here.
#[inline]
fn dot_q5_1(row: &[u8], act: &[Act]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if has_avx2() {
        // Safe because `has_avx2` just said the instructions exist, which is
        // the whole of what the target_feature contract asks.
        return unsafe { dot_q5_1_avx2(row, act) };
    }
    dot_q5_1_scalar(row, act)
}

/// The same dot product in AVX2, and it must give the *same bits*.
///
/// That is an unusually strong claim for a SIMD rewrite and it is available
/// here because the accumulator is an integer. Integer addition is
/// associative, so summing the 32 products in a different order cannot change
/// the total; only the final `d * a.d * acc` is floating point and it is
/// computed exactly as before. So the test is `to_bits()` equality against the
/// scalar version, not a tolerance -- see `avx2_is_bit_exact`.
///
/// `_mm256_maddubs_epi16` is the instruction that makes this work: unsigned
/// bytes against signed bytes, adjacent pairs summed into i16. The unpacked
/// five-bit weights are 0..31 and the activations are -128..127, so a pair is
/// at most 2 * 31 * 127 = 7874 and the i16 saturation this instruction would
/// otherwise apply cannot be reached.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_q5_1_avx2(row: &[u8], act: &[Act]) -> f32 {
    use core::arch::x86_64::*;
    let ones = _mm256_set1_epi16(1);
    let mut sum = 0.0f32;
    for (b, a) in row.chunks_exact(24).zip(act) {
        let d = half_at(b, 0);
        let m = half_at(b, 2);
        let qh = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        let qs = &b[8..24];

        // The unpack, vectorised too — and it had to be.
        //
        // The first version of this left the unpack scalar on the grounds
        // that it was "a sixteenth of the arithmetic". It is not: sixteen
        // iterations of shift-mask-or is about ninety operations against the
        // multiply-accumulate's thirty-two, so leaving it scalar left the
        // expensive half untouched. Measured, that version was 1.08x — an
        // almost perfect demonstration of vectorising the wrong loop.
        //
        // Four bytes of high bits into thirty-two lanes: broadcast the word,
        // `shuffle_epi8` so lane i holds the byte containing bit i, then OR
        // with a mask of everything-but-bit-i and compare against all-ones.
        // A lane is 0xFF exactly when its bit was set. This is llama.cpp's
        // `bytes_from_bits_32` and it is the only readable way to do it.
        //
        // The lane order falls out right: lane j carries bit j and lane j+16
        // carries bit j+16, which is precisely how Q5_1 assigns the fifth bit
        // to the low and high nibbles.
        let bits = _mm256_shuffle_epi8(
            _mm256_set1_epi32(qh as i32),
            _mm256_set_epi64x(
                0x0303030303030303,
                0x0202020202020202,
                0x0101010101010101,
                0x0000000000000000,
            ),
        );
        let bits = _mm256_or_si256(bits, _mm256_set1_epi64x(0x7fbf_dfef_f7fb_fdfe));
        let fifth = _mm256_and_si256(
            _mm256_cmpeq_epi8(bits, _mm256_set1_epi64x(-1)),
            _mm256_set1_epi8(0x10),
        );

        // The nibbles: low sixteen then high sixteen, matching that order.
        let packed = _mm_loadu_si128(qs.as_ptr() as *const __m128i);
        let low = _mm_and_si128(packed, _mm_set1_epi8(0x0f));
        let high = _mm_and_si128(_mm_srli_epi16(packed, 4), _mm_set1_epi8(0x0f));
        let xv = _mm256_or_si256(_mm256_set_m128i(high, low), fifth);
        let qv = _mm256_loadu_si256(a.q.as_ptr() as *const __m256i);
        // 32 products -> 16 i16 -> 8 i32.
        let pairs = _mm256_maddubs_epi16(xv, qv);
        let quads = _mm256_madd_epi16(pairs, ones);
        // Fold the 8 lanes down to one.
        let lo = _mm256_castsi256_si128(quads);
        let hi = _mm256_extracti128_si256(quads, 1);
        let f4 = _mm_add_epi32(lo, hi);
        let f2 = _mm_add_epi32(f4, _mm_shuffle_epi32(f4, 0b0100_1110));
        let f1 = _mm_add_epi32(f2, _mm_shuffle_epi32(f2, 0b0001_0001));
        let acc = _mm_cvtsi128_si32(f1);

        sum += d * a.d * acc as f32 + m * a.sum;
    }
    sum
}

#[inline]
fn dot_q5_1_scalar(row: &[u8], act: &[Act]) -> f32 {
    let mut sum = 0.0f32;
    for (b, a) in row.chunks_exact(24).zip(act) {
        let d = half_at(b, 0);
        let m = half_at(b, 2);
        let qh = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        // Fixed-size, for the reason given in `dot_q8_0`: a `&[u8]` of
        // unprovable length keeps a bounds check per element and blocks
        // vectorisation. This is the hot loop for Q5_1 weights, which is what
        // tiny11.gguf is mostly made of.
        let qs: &[u8; BLOCK / 2] = b[8..24].try_into().expect("a Q5_1 block is 24 bytes");

        // Unpack first, multiply second, in two separate loops.
        //
        // Written as one loop this interleaves bit-twiddling with the
        // multiply-accumulate, and the shifts and masks are enough to stop
        // LLVM vectorising any of it -- the whole block came out as scalar
        // code at 2.6 GMAC/s on one core, which is most of the gap against
        // llama.cpp.
        //
        // Split, the second loop is a plain 32-wide product of two
        // fixed-length arrays with no branching in it, which is the shape a
        // vectoriser can take. The unpack stays scalar and is a sixteenth of
        // the work.
        //
        // Bit-exact with the interleaved version, and not approximately: the
        // same integers are added in a different order, and integer addition
        // is associative. `the_q5_1_split_is_the_same_arithmetic` pins that.
        let mut x = [0i16; BLOCK];
        for j in 0..BLOCK / 2 {
            let h0 = ((qh >> j) << 4) & 0x10;
            let h1 = (qh >> (j + 12)) & 0x10;
            x[j] = ((qs[j] & 0x0f) as u32 | h0) as i16;
            x[j + BLOCK / 2] = ((qs[j] >> 4) as u32 | h1) as i16;
        }
        let mut acc: i32 = 0;
        for i in 0..BLOCK {
            acc += x[i] as i32 * a.q[i] as i32;
        }

        // d*dx*Σ(q·qx) for the scaled part, and m times the block's own sum
        // for the offset — see the note on `Act::sum`.
        sum += d * a.d * acc as f32 + m * a.sum;
    }
    sum
}

#[inline]
fn dot_f32(row: &[u8], x: &[f32]) -> f32 {
    let mut sum = 0.0f32;
    for (b, &v) in row.chunks_exact(4).zip(x) {
        sum += f32::from_le_bytes([b[0], b[1], b[2], b[3]]) * v;
    }
    sum
}

#[inline]
fn dot_f16(row: &[u8], x: &[f32]) -> f32 {
    let mut sum = 0.0f32;
    for (b, &v) in row.chunks_exact(2).zip(x) {
        sum += half(u16::from_le_bytes([b[0], b[1]])) * v;
    }
    sum
}

/// One row against one activation, in whichever arithmetic the row is in.
#[inline]
fn dot(kind: Kind, row: &[u8], x: &[f32], xq: &[Act]) -> f32 {
    match kind {
        Kind::Q8_0 => dot_q8_0(row, xq),
        Kind::Q5_1 => dot_q5_1(row, xq),
        Kind::F32 => dot_f32(row, x),
        Kind::F16 => dot_f16(row, x),
    }
}

/// `y[t][r] = row r of w · x[t]`, for every row and every activation.
///
/// **This is the same arithmetic in a different order, and the order is the
/// point.** A prompt is processed a token at a time, and every token reads
/// every weight in the model: 45 MB streamed from memory per token. Reading a
/// row once and using it for sixteen tokens reads those 45 MB once for sixteen
/// tokens instead of sixteen times.
///
/// It is worth about 1.2x on a prompt and not the several times that argument
/// suggests — see `model::BATCH` for the numbers and for what that says about
/// where the time actually goes.
///
/// Nothing about a single dot product changes — same function, same inputs,
/// same order of accumulation — so the logits are bit-identical to running the
/// tokens one at a time. `model::tests::a_batch_is_the_same_as_one_at_a_time`
/// is what says so.
///
/// `x` and `xq` hold the batch end to end, `row_len` and `row_len / BLOCK`
/// apart. `y` is the whole `batch * out_dim` output, and this writes only rows
/// `first .. first + rows` of each column, which is what lets the pool hand
/// different rows to different threads.
#[allow(clippy::too_many_arguments)]
pub fn matmat_range(
    w: &[u8],
    kind: Kind,
    row_len: usize,
    batch: usize,
    x: &[f32],
    xq: &[Act],
    first: usize,
    rows: usize,
    out_dim: usize,
    y: &mut [f32],
) {
    let stride = kind.row_bytes(row_len);
    let qlen = row_len / BLOCK;

    // Generating a token is one activation at a time — a batch only ever
    // happens while a prompt is being read — so the `batch == 1` case is the
    // hot one, and it goes through the same loop as any other.
    //
    // It had a special case for a while: an iterator over a subslice, to avoid
    // a bounds check per row and an inner loop of one step, 33039 times in the
    // output projection alone. Measured against the general loop, interleaved,
    // best of five on the real model: **1.01x at one thread and 0.93x at
    // four** — no difference at all. LLVM already knows `for t in 0..1` is not
    // a loop. The special case was deleted rather than kept as insurance,
    // because a branch justified by a cost that does not exist is worse than
    // no branch, and this note is what stops it coming back.
    for r in first..first + rows {
        let row = &w[r * stride..(r + 1) * stride];
        for t in 0..batch {
            y[t * out_dim + r] = dot(
                kind,
                row,
                &x[t * row_len..(t + 1) * row_len],
                &xq[t * qlen..(t + 1) * qlen],
            );
        }
    }
}

/// Expand one row of weights to f32.
///
/// Used for the embedding table, where a "product" would be a one-hot vector
/// against 33039 rows — reading the one row is the same answer for a
/// twenty-thousandth of the work.
pub fn dequant_row(row: &[u8], kind: Kind, out: &mut [f32]) {
    match kind {
        Kind::F32 => {
            for (b, o) in row.chunks_exact(4).zip(out.iter_mut()) {
                *o = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            }
        }
        Kind::F16 => {
            for (b, o) in row.chunks_exact(2).zip(out.iter_mut()) {
                *o = half(u16::from_le_bytes([b[0], b[1]]));
            }
        }
        Kind::Q8_0 => {
            for (b, o) in row.chunks_exact(34).zip(out.chunks_mut(BLOCK)) {
                let d = half_at(b, 0);
                for i in 0..o.len() {
                    o[i] = d * b[2 + i] as i8 as f32;
                }
            }
        }
        Kind::Q5_1 => {
            for (b, o) in row.chunks_exact(24).zip(out.chunks_mut(BLOCK)) {
                let d = half_at(b, 0);
                let m = half_at(b, 2);
                let qh = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                let qs = &b[8..24];
                for j in 0..BLOCK / 2 {
                    let h0 = ((qh >> j) << 4) & 0x10;
                    let h1 = (qh >> (j + 12)) & 0x10;
                    if j < o.len() {
                        o[j] = d * ((qs[j] & 0x0f) as u32 | h0) as f32 + m;
                    }
                    if j + BLOCK / 2 < o.len() {
                        o[j + BLOCK / 2] = d * ((qs[j] >> 4) as u32 | h1) as f32 + m;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_matches_known_values() {
        assert_eq!(half(0x0000), 0.0);
        assert_eq!(half(0x3c00), 1.0);
        assert_eq!(half(0xbc00), -1.0);
        assert_eq!(half(0x4000), 2.0);
        assert_eq!(half(0x3555), 0.33325195);
        // The smallest subnormal, which the fast path would flush to zero.
        assert!((half(0x0001) - 5.9604645e-8).abs() < 1e-14);
        assert!(half(0x7c00).is_infinite());
    }

    /// Quantising and immediately restoring should be close, and — the part
    /// worth asserting — `sum` must equal the scaled total, because the Q5_1
    /// dot product trusts it instead of recomputing it.
    #[test]
    fn activation_round_trip() {
        let x: Vec<f32> = (0..BLOCK).map(|i| (i as f32 - 15.5) * 0.37).collect();
        let mut q = Vec::new();
        quantize(&x, &mut q);
        assert_eq!(q.len(), 1);

        let mut restored = 0.0;
        for i in 0..BLOCK {
            let v = q[0].d * q[0].q[i] as f32;
            assert!((v - x[i]).abs() <= q[0].d, "element {i}: {v} vs {}", x[i]);
            restored += v;
        }
        assert!((q[0].sum - restored).abs() < 1e-3, "{} vs {restored}", q[0].sum);
    }

    #[test]
    fn zero_block_does_not_divide_by_zero() {
        let mut q = Vec::new();
        quantize(&[0.0; BLOCK], &mut q);
        assert_eq!(q[0].d, 0.0);
        assert_eq!(q[0].sum, 0.0);
        assert!(q[0].q.iter().all(|&v| v == 0));
    }

    /// A Q8_0 block built by hand, then dotted against a known activation.
    ///
    /// The point of building the bytes here rather than reading them from the
    /// model is that this fails if the block layout is wrong, which is exactly
    /// the fault that otherwise shows up only as bad prose.
    #[test]
    fn q8_0_dot_is_the_scaled_integer_product() {
        // d = 1.0 (0x3c00), then q[i] = i - 16.
        let mut row = vec![0u8; 34];
        row[0..2].copy_from_slice(&0x3c00u16.to_le_bytes());
        for i in 0..BLOCK {
            row[2 + i] = (i as i32 - 16) as i8 as u8;
        }

        let x: Vec<f32> = (0..BLOCK).map(|i| i as f32).collect();
        let mut q = Vec::new();
        quantize(&x, &mut q);

        let got = dot_q8_0(&row, &q);
        // Against the *quantised* activation, not the original: computing that
        // product is the kernel's whole job, and comparing with `x` would
        // measure the quantiser's rounding instead — which for this block is
        // bounded by Σ|w|·d/2, about 31, and would need a tolerance so wide it
        // would accept a genuinely wrong answer.
        let want: f32 = (0..BLOCK)
            .map(|i| (i as i32 - 16) as f32 * (q[0].d * q[0].q[i] as f32))
            .sum();
        assert!((got - want).abs() < 1e-3, "{got} vs {want}");
    }

    /// The Q5_1 interleave, asserted directly: element j is the low nibble of
    /// byte j and element j+16 is its high nibble.
    #[test]
    fn q5_1_unpacks_low_nibbles_first_then_high() {
        let mut row = vec![0u8; 24];
        row[0..2].copy_from_slice(&0x3c00u16.to_le_bytes()); // d = 1
        row[2..4].copy_from_slice(&0x0000u16.to_le_bytes()); // m = 0
        // High bit set for element 0 only.
        row[4..8].copy_from_slice(&1u32.to_le_bytes());
        // Byte 0: low nibble 1, high nibble 2. So element 0 = 1 + 16 = 17
        // (its high bit is set) and element 16 = 2.
        row[8] = 0x21;

        let mut out = vec![0.0f32; BLOCK];
        dequant_row(&row, Kind::Q5_1, &mut out);
        assert_eq!(out[0], 17.0, "element 0 takes the low nibble and the high bit");
        assert_eq!(out[16], 2.0, "element 16 takes the high nibble");
        assert_eq!(out[1], 0.0);

        // And the dot product must agree with the expansion it stands in for.
        let x: Vec<f32> = (0..BLOCK).map(|i| ((i % 7) as f32) - 3.0).collect();
        let mut q = Vec::new();
        quantize(&x, &mut q);
        let got = dot_q5_1(&row, &q);
        let want: f32 = out
            .iter()
            .enumerate()
            .map(|(i, w)| w * (q[0].d * q[0].q[i] as f32))
            .sum();
        assert!((got - want).abs() < 1e-2, "{got} vs {want}");
    }

    /// The offset term is the one the `sum` field exists for, so it gets a
    /// case where it is the only thing contributing.
    #[test]
    fn q5_1_offset_term_is_applied() {
        let mut row = vec![0u8; 24];
        row[0..2].copy_from_slice(&0u16.to_le_bytes()); // d = 0
        row[2..4].copy_from_slice(&0x3c00u16.to_le_bytes()); // m = 1

        let x: Vec<f32> = (0..BLOCK).map(|i| i as f32 * 0.25).collect();
        let mut q = Vec::new();
        quantize(&x, &mut q);

        // Every weight is exactly 1.0, so the dot product is the block's sum —
        // which is the field the offset term reads instead of recomputing.
        let got = dot_q5_1(&row, &q);
        let want: f32 = (0..BLOCK).map(|i| q[0].d * q[0].q[i] as f32).sum();
        assert!((got - want).abs() < 1e-2, "{got} vs {want}");
    }

    /// The old slice-based inner loop, kept so the fast one can be checked
    /// against it. This is what `dot_q8_0` looked like before the weight side
    /// was made a fixed-size array.
    fn dot_q8_0_via_slice(row: &[u8], act: &[Act]) -> f32 {
        let mut sum = 0.0f32;
        for (b, a) in row.chunks_exact(34).zip(act) {
            let d = half_at(b, 0);
            let q = &b[2..34];
            let mut acc: i32 = 0;
            for i in 0..BLOCK {
                acc += (q[i] as i8 as i32) * (a.q[i] as i32);
            }
            sum += d * a.d * acc as f32;
        }
        sum
    }

    /// The fixed-size version must compute exactly what the slice version did.
    ///
    /// Bit-for-bit, not approximately: the change was about what the compiler
    /// can prove, not about the arithmetic, so any difference at all means the
    /// rewrite altered the maths and the speed is beside the point.
    #[test]
    fn the_fast_dot_product_is_the_same_arithmetic() {
        let blocks = 64;
        let mut row = Vec::new();
        let mut act = Vec::new();
        // Deterministic, and spread over the whole signed range so a sign or
        // width mistake cannot hide in small numbers.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            (seed >> 33) as u32
        };
        for _ in 0..blocks {
            // A half-precision scale of 1.0 is 0x3C00.
            row.extend_from_slice(&0x3C00u16.to_le_bytes());
            for _ in 0..BLOCK {
                row.push((next() % 255) as u8);
            }
            let mut a = Act {
                d: 0.5,
                sum: 0.0,
                q: [0; BLOCK],
            };
            for i in 0..BLOCK {
                a.q[i] = (next() % 255) as i8;
            }
            act.push(a);
        }
        assert_eq!(
            dot_q8_0(&row, &act).to_bits(),
            dot_q8_0_via_slice(&row, &act).to_bits(),
            "the fixed-size rewrite changed the result"
        );
    }

    /// Which of the two is faster, measured inside one process.
    ///
    /// Timing a whole model against a wall clock is at the mercy of whatever
    /// else the machine is doing -- the first attempt at this compared 21.6
    /// tok/s against a 25.8 tok/s figure taken under a completely different
    /// load, and said nothing at all. Both implementations here run in the
    /// same process, alternating, so the ratio survives a busy machine even
    /// when neither absolute number does.
    ///
    /// It asserts nothing about the ratio. A speed assertion is a test that
    /// fails on somebody else's laptop; this prints, and a person reads it.
    /// Run with `cargo test --release -p starx-infer -- --nocapture fast_dot`.
    #[test]
    fn fast_dot_product_timing() {
        let blocks = 128;
        let mut row = vec![0u8; 0];
        let mut act = Vec::new();
        for _ in 0..blocks {
            row.extend_from_slice(&0x3C00u16.to_le_bytes());
            row.extend((0..BLOCK).map(|i| (i * 7 % 255) as u8));
            let mut a = Act { d: 0.5, sum: 0.0, q: [0; BLOCK] };
            for i in 0..BLOCK {
                a.q[i] = (i * 13 % 255) as i8;
            }
            act.push(a);
        }
        // `black_box` on both ends, or this measures nothing.
        //
        // Without it the arguments are loop-invariant and the result is
        // unused, so LLVM hoists the call out of the loop and runs it once.
        // The first version of this reported 0.1 ms for 160,000 calls --
        // 6.5 TFLOP/s, which no CPU here can do -- and a ratio of 0.92x that
        // looked entirely reasonable. A benchmark that optimises away does not
        // fail; it returns a plausible number.
        use std::hint::black_box;
        // A hundredth of the work without optimisation. These loops exist
        // to be timed, and timing unoptimised code says nothing -- but
        // running them anyway keeps them compiling and exercised, and
        // 20,000 rounds of debug build turned 
        // into a forty-second wait. Read the numbers from a release run.
        let rounds = if cfg!(debug_assertions) { 200 } else { 20_000 };
        let mut fast_ns = 0u128;
        let mut slow_ns = 0u128;
        let mut sink = 0.0f32;
        // Alternating rather than one after the other, so a machine that gets
        // busy halfway through penalises both equally.
        for _ in 0..8 {
            let t = std::time::Instant::now();
            for _ in 0..rounds {
                sink += dot_q8_0(black_box(&row), black_box(&act));
            }
            fast_ns += t.elapsed().as_nanos();
            let t = std::time::Instant::now();
            for _ in 0..rounds {
                sink += dot_q8_0_via_slice(black_box(&row), black_box(&act));
            }
            slow_ns += t.elapsed().as_nanos();
            black_box(sink);
        }
        assert!(sink.is_finite());
        println!(
            "  dot_q8_0: fixed-size {:.1} ms, slice {:.1} ms — {:.2}x",
            fast_ns as f64 / 1e6,
            slow_ns as f64 / 1e6,
            slow_ns as f64 / fast_ns as f64
        );
    }

    /// The one-loop version of `dot_q5_1`, kept as the thing to beat.
    fn dot_q5_1_interleaved(row: &[u8], act: &[Act]) -> f32 {
        let mut sum = 0.0f32;
        for (b, a) in row.chunks_exact(24).zip(act) {
            let d = half_at(b, 0);
            let m = half_at(b, 2);
            let qh = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
            let qs = &b[8..24];
            let mut acc: i32 = 0;
            for j in 0..BLOCK / 2 {
                let h0 = ((qh >> j) << 4) & 0x10;
                let h1 = (qh >> (j + 12)) & 0x10;
                let x0 = ((qs[j] & 0x0f) as u32 | h0) as i32;
                let x1 = ((qs[j] >> 4) as u32 | h1) as i32;
                acc += x0 * a.q[j] as i32 + x1 * a.q[j + BLOCK / 2] as i32;
            }
            sum += d * a.d * acc as f32 + m * a.sum;
        }
        sum
    }

    /// Splitting the unpack from the multiply must not change the answer.
    ///
    /// Bit-for-bit: the same integers are summed in a different order, and
    /// integer addition is associative, so there is no rounding to argue
    /// about. If this is ever not exact, the unpack is wrong.
    #[test]
    fn the_q5_1_split_is_the_same_arithmetic() {
        let (row, act) = q5_1_fixture(64);
        assert_eq!(
            dot_q5_1_scalar(&row, &act).to_bits(),
            dot_q5_1_interleaved(&row, &act).to_bits(),
        );
    }

    /// The AVX2 path must produce the identical bits, not a close answer.
    ///
    /// It can, because the accumulator is an integer: the 32 products are the
    /// same integers however they are grouped, and only the final scaling is
    /// floating point. A tolerance here would hide exactly the bugs worth
    /// catching — a wrong lane order, a mis-shifted high bit, a saturation
    /// that should not be reachable.
    ///
    /// Skipped rather than failed on a machine without AVX2, because that is
    /// a fact about the machine and not about this code.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn avx2_is_bit_exact() {
        if !has_avx2() {
            println!("  no AVX2 on this machine — skipped");
            return;
        }
        // Several sizes: the tail handling of a block loop is where an
        // off-by-one lives, and one fixture of one length would not see it.
        for blocks in [1, 2, 7, 64] {
            let (row, act) = q5_1_fixture(blocks);
            let fast = unsafe { dot_q5_1_avx2(&row, &act) };
            let slow = dot_q5_1_scalar(&row, &act);
            assert_eq!(
                fast.to_bits(),
                slow.to_bits(),
                "{blocks} blocks: avx2 {fast} vs scalar {slow}"
            );
        }
    }

    /// Deterministic Q5_1 weights and activations, spread over the range.
    fn q5_1_fixture(blocks: usize) -> (Vec<u8>, Vec<Act>) {
        let mut row = Vec::new();
        let mut act = Vec::new();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            (seed >> 33) as u32
        };
        for _ in 0..blocks {
            row.extend_from_slice(&0x3C00u16.to_le_bytes()); // scale 1.0
            row.extend_from_slice(&0x3800u16.to_le_bytes()); // offset 0.5
            row.extend_from_slice(&next().to_le_bytes()); // high bits
            for _ in 0..BLOCK / 2 {
                row.push((next() % 255) as u8);
            }
            let mut a = Act { d: 0.5, sum: 3.0, q: [0; BLOCK] };
            for i in 0..BLOCK {
                a.q[i] = (next() % 255) as i8;
            }
            act.push(a);
        }
        (row, act)
    }

    /// Which shape of `dot_q5_1` is faster, and how fast either is.
    ///
    /// `tiny11.gguf` is Q5_1 -- 85 MB for about 100M parameters is roughly six
    /// bits each, and Q8_0 of the same model is 108 MB -- so this is the loop
    /// the shipped image actually runs, and `dot_q8_0` is not.
    ///
    /// Both versions, in one process, alternating. That is not fussiness: the
    /// single-rate version of this test reported 2.60 GMAC/s and then 1.95
    /// GMAC/s for *the same code*, because a suite of QEMU guests was running
    /// in between. Timings from separate runs of this crate cannot be compared
    /// at all on a busy machine. Only the ratio within one run means anything.
    #[test]
    fn q5_1_dot_product_rate() {
        use std::hint::black_box;
        let blocks = 128;
        let mut row = Vec::new();
        let mut act = Vec::new();
        for _ in 0..blocks {
            row.extend_from_slice(&0x3C00u16.to_le_bytes()); // scale 1.0
            row.extend_from_slice(&0x0000u16.to_le_bytes()); // offset 0.0
            row.extend_from_slice(&0x1234_5678u32.to_le_bytes()); // high bits
            row.extend((0..BLOCK / 2).map(|i| (i * 11 % 255) as u8));
            let mut a = Act { d: 0.5, sum: 0.0, q: [0; BLOCK] };
            for i in 0..BLOCK {
                a.q[i] = (i * 13 % 255) as i8;
            }
            act.push(a);
        }
        // A hundredth of the work without optimisation. These loops exist
        // to be timed, and timing unoptimised code says nothing -- but
        // running them anyway keeps them compiling and exercised, and
        // 20,000 rounds of debug build turned 
        // into a forty-second wait. Read the numbers from a release run.
        let rounds = if cfg!(debug_assertions) { 200 } else { 20_000 };
        let mut sink = 0.0f32;
        let mut fast_ns = 0u128;
        let mut slow_ns = 0u128;
        for _ in 0..8 {
            let t = std::time::Instant::now();
            for _ in 0..rounds {
                // Whatever this machine dispatches to: AVX2 where there is
                // any, the scalar loop otherwise.
                sink += dot_q5_1(black_box(&row), black_box(&act));
            }
            fast_ns += t.elapsed().as_nanos();
            let t = std::time::Instant::now();
            for _ in 0..rounds {
                sink += dot_q5_1_scalar(black_box(&row), black_box(&act));
            }
            slow_ns += t.elapsed().as_nanos();
            black_box(sink);
        }
        assert!(sink.is_finite());
        let macs = 8.0 * rounds as f64 * blocks as f64 * BLOCK as f64;
        println!(
            "  dot_q5_1: dispatched {:.1} ms ({:.2} GMAC/s), scalar {:.1} ms \
             ({:.2} GMAC/s) — {:.2}x",
            fast_ns as f64 / 1e6,
            macs / fast_ns as f64,
            slow_ns as f64 / 1e6,
            macs / slow_ns as f64,
            slow_ns as f64 / fast_ns as f64
        );
    }
}
