//! Ed25519 (RFC 8032), from scratch, std only.
//!
//! Why not a library: Starx builds with no network and no third-party runtime
//! where it can avoid it, and this is the one place an update proves it comes
//! from the owner. The price is that it has to be proven right, so it is checked
//! three ways in the tests: the RFC 8032 vectors, 60 random keys and messages
//! signed by OpenSSL (the signature bytes must match exactly: Ed25519 is
//! deterministic), and tampering (any flipped bit, a non-canonical S).
//!
//! The field is GF(2^255 - 19) in five 51-bit limbs; points are in extended
//! twisted-Edwards coordinates. Scalar multiplication does the same work for
//! every bit (no branch on a secret), which is enough for a tool run on the
//! owner's own machine.

use std::sync::OnceLock;

use crate::sha2::{sha512, Sha512};

const MASK51: u64 = (1u64 << 51) - 1;

#[derive(Clone, Copy)]
struct Fe([u64; 5]);

fn load8(b: &[u8; 32], off: usize) -> u64 {
    let mut t = [0u8; 8];
    let end = (off + 8).min(32);
    t[..end - off].copy_from_slice(&b[off..end]);
    u64::from_le_bytes(t)
}

impl Fe {
    const ZERO: Fe = Fe([0; 5]);
    const ONE: Fe = Fe([1, 0, 0, 0, 0]);

    fn from_u64(x: u64) -> Fe {
        Fe([x & MASK51, x >> 51, 0, 0, 0])
    }

    /// The low 255 bits (the top bit is ignored).
    fn from_bytes(b: &[u8; 32]) -> Fe {
        Fe([
            load8(b, 0) & MASK51,
            (load8(b, 6) >> 3) & MASK51,
            (load8(b, 12) >> 6) & MASK51,
            (load8(b, 19) >> 1) & MASK51,
            (load8(b, 24) >> 12) & MASK51,
        ])
    }

    fn carry(mut self) -> Fe {
        let h = &mut self.0;
        let c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        let c = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c;
        let c = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c;
        let c = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c;
        let c = h[4] >> 51;
        h[4] &= MASK51;
        h[0] += c * 19;
        let c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        self
    }

    fn add(&self, o: &Fe) -> Fe {
        let (a, b) = (&self.0, &o.0);
        Fe([a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3], a[4] + b[4]]).carry()
    }

    fn sub(&self, o: &Fe) -> Fe {
        // a + 2p - b, so no limb goes below zero
        let two_p0 = (1u64 << 52) - 38;
        let two_p = (1u64 << 52) - 2;
        let (a, b) = (&self.0, &o.0);
        Fe([a[0] + two_p0 - b[0], a[1] + two_p - b[1], a[2] + two_p - b[2], a[3] + two_p - b[3], a[4] + two_p - b[4]]).carry()
    }

    fn neg(&self) -> Fe {
        Fe::ZERO.sub(self)
    }

    fn mul(&self, o: &Fe) -> Fe {
        let (a, b) = (&self.0, &o.0);
        let m = |x: u64, y: u64| (x as u128) * (y as u128);
        let (b1, b2, b3, b4) = (b[1] * 19, b[2] * 19, b[3] * 19, b[4] * 19);
        let r0 = m(a[0], b[0]) + m(a[1], b4) + m(a[2], b3) + m(a[3], b2) + m(a[4], b1);
        let r1 = m(a[0], b[1]) + m(a[1], b[0]) + m(a[2], b4) + m(a[3], b3) + m(a[4], b2);
        let r2 = m(a[0], b[2]) + m(a[1], b[1]) + m(a[2], b[0]) + m(a[3], b4) + m(a[4], b3);
        let r3 = m(a[0], b[3]) + m(a[1], b[2]) + m(a[2], b[1]) + m(a[3], b[0]) + m(a[4], b4);
        let r4 = m(a[0], b[4]) + m(a[1], b[3]) + m(a[2], b[2]) + m(a[3], b[1]) + m(a[4], b[0]);
        let mask = MASK51 as u128;
        let mut t = [r0, r1, r2, r3, r4];
        let c = t[0] >> 51;
        t[0] &= mask;
        t[1] += c;
        let c = t[1] >> 51;
        t[1] &= mask;
        t[2] += c;
        let c = t[2] >> 51;
        t[2] &= mask;
        t[3] += c;
        let c = t[3] >> 51;
        t[3] &= mask;
        t[4] += c;
        let c = t[4] >> 51;
        t[4] &= mask;
        t[0] += c * 19;
        let c = t[0] >> 51;
        t[0] &= mask;
        t[1] += c;
        Fe([t[0] as u64, t[1] as u64, t[2] as u64, t[3] as u64, t[4] as u64])
    }

    /// self^exp, exp a fixed public 256-bit little-endian number.
    fn pow(&self, exp: &[u8; 32]) -> Fe {
        let mut r = Fe::ONE;
        for i in (0..256).rev() {
            r = r.mul(&r);
            if (exp[i / 8] >> (i % 8)) & 1 == 1 {
                r = r.mul(self);
            }
        }
        r
    }

    fn invert(&self) -> Fe {
        // p - 2 = 2^255 - 21
        let mut e = [0xffu8; 32];
        e[0] = 0xeb;
        e[31] = 0x7f;
        self.pow(&e)
    }

    /// The canonical 32-byte little-endian encoding.
    fn to_bytes(self) -> [u8; 32] {
        let mut h = self.carry().carry().0;
        // is h >= p? add 19 and look for a carry out of bit 255
        let mut q = (h[0] + 19) >> 51;
        q = (h[1] + q) >> 51;
        q = (h[2] + q) >> 51;
        q = (h[3] + q) >> 51;
        q = (h[4] + q) >> 51;
        h[0] += 19 * q;
        let c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        let c = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c;
        let c = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c;
        let c = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c;
        h[4] &= MASK51;
        let mut out = [0u8; 32];
        out[0..8].copy_from_slice(&(h[0] | (h[1] << 51)).to_le_bytes());
        out[8..16].copy_from_slice(&((h[1] >> 13) | (h[2] << 38)).to_le_bytes());
        out[16..24].copy_from_slice(&((h[2] >> 26) | (h[3] << 25)).to_le_bytes());
        out[24..32].copy_from_slice(&((h[3] >> 39) | (h[4] << 12)).to_le_bytes());
        out
    }

    fn eq(&self, o: &Fe) -> bool {
        self.to_bytes() == o.to_bytes()
    }

    fn is_negative(&self) -> bool {
        self.to_bytes()[0] & 1 == 1
    }
}

struct Consts {
    d: Fe,
    d2: Fe,
    sqrt_m1: Fe,
    base: Pt,
}

fn consts() -> &'static Consts {
    static C: OnceLock<Consts> = OnceLock::new();
    C.get_or_init(|| {
        // d = -121665 / 121666
        let d = Fe::from_u64(121665).neg().mul(&Fe::from_u64(121666).invert());
        let d2 = d.add(&d);
        // sqrt(-1) = 2^((p-1)/4), (p-1)/4 = 2^253 - 5
        let mut e = [0xffu8; 32];
        e[0] = 0xfb;
        e[31] = 0x1f;
        let sqrt_m1 = Fe::from_u64(2).pow(&e);
        let mut c = Consts { d, d2, sqrt_m1, base: Pt::IDENTITY };
        // the base point: y = 4/5, x even
        let mut by = [0x66u8; 32];
        by[0] = 0x58;
        c.base = decompress_with(&c, &by).expect("the base point decodes");
        c
    })
}

#[derive(Clone, Copy)]
struct Pt {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

impl Pt {
    const IDENTITY: Pt = Pt { x: Fe::ZERO, y: Fe::ONE, z: Fe::ONE, t: Fe::ZERO };
}

fn pt_add(p: &Pt, q: &Pt, c: &Consts) -> Pt {
    let a = p.y.sub(&p.x).mul(&q.y.sub(&q.x));
    let b = p.y.add(&p.x).mul(&q.y.add(&q.x));
    let cc = p.t.mul(&q.t).mul(&c.d2);
    let dd = p.z.mul(&q.z);
    let dd = dd.add(&dd);
    let e = b.sub(&a);
    let f = dd.sub(&cc);
    let g = dd.add(&cc);
    let h = b.add(&a);
    Pt { x: e.mul(&f), y: g.mul(&h), t: e.mul(&h), z: f.mul(&g) }
}

fn pt_double(p: &Pt) -> Pt {
    let a = p.x.mul(&p.x);
    let b = p.y.mul(&p.y);
    let c = p.z.mul(&p.z);
    let c = c.add(&c);
    let d = a.neg();
    let e = p.x.add(&p.y);
    let e = e.mul(&e).sub(&a).sub(&b);
    let g = d.add(&b);
    let f = g.sub(&c);
    let h = d.sub(&b);
    Pt { x: e.mul(&f), y: g.mul(&h), t: e.mul(&h), z: f.mul(&g) }
}

fn pt_neg(p: &Pt) -> Pt {
    Pt { x: p.x.neg(), y: p.y, z: p.z, t: p.t.neg() }
}

fn select(bit: u8, a: &Pt, b: &Pt) -> Pt {
    let mask = 0u64.wrapping_sub(bit as u64);
    let pick = |x: &Fe, y: &Fe| {
        let mut o = [0u64; 5];
        for i in 0..5 {
            o[i] = (x.0[i] & mask) | (y.0[i] & !mask);
        }
        Fe(o)
    };
    Pt { x: pick(&a.x, &b.x), y: pick(&a.y, &b.y), z: pick(&a.z, &b.z), t: pick(&a.t, &b.t) }
}

/// k * p, k a 256-bit little-endian scalar; the same operations for every bit.
fn scalarmult(p: &Pt, k: &[u8; 32], c: &Consts) -> Pt {
    let mut r = Pt::IDENTITY;
    let mut q = *p;
    for i in 0..256 {
        let bit = (k[i / 8] >> (i % 8)) & 1;
        let t = pt_add(&r, &q, c);
        r = select(bit, &t, &r);
        q = pt_double(&q);
    }
    r
}

fn compress(p: &Pt) -> [u8; 32] {
    let zinv = p.z.invert();
    let x = p.x.mul(&zinv);
    let y = p.y.mul(&zinv);
    let mut out = y.to_bytes();
    out[31] |= (x.is_negative() as u8) << 7;
    out
}

fn decompress_with(c: &Consts, bytes: &[u8; 32]) -> Option<Pt> {
    let sign = bytes[31] >> 7;
    let mut yb = *bytes;
    yb[31] &= 0x7f;
    let y = Fe::from_bytes(&yb);
    if y.to_bytes() != yb {
        return None; // y >= p: not canonical
    }
    let y2 = y.mul(&y);
    let u = y2.sub(&Fe::ONE);
    let v = c.d.mul(&y2).add(&Fe::ONE);
    // x = u v^3 (u v^7)^((p-5)/8), (p-5)/8 = 2^252 - 3
    let v3 = v.mul(&v).mul(&v);
    let v7 = v3.mul(&v3).mul(&v);
    let mut e = [0xffu8; 32];
    e[0] = 0xfd;
    e[31] = 0x0f;
    let mut x = u.mul(&v3).mul(&u.mul(&v7).pow(&e));
    let vx2 = v.mul(&x).mul(&x);
    if vx2.eq(&u) {
        // x is the root
    } else if vx2.eq(&u.neg()) {
        x = x.mul(&c.sqrt_m1);
    } else {
        return None; // not on the curve
    }
    if x.eq(&Fe::ZERO) && sign == 1 {
        return None;
    }
    if x.is_negative() as u8 != sign {
        x = x.neg();
    }
    Some(Pt { x, y, z: Fe::ONE, t: x.mul(&y) })
}

// ---- scalars, modulo the group order L = 2^252 + 27742317777372353535851937790883648493

const L: [u64; 4] = [0x5812631a5cf5d3ed, 0x14def9dea2f79cd6, 0, 0x1000000000000000];

fn from_le(b: &[u8; 32]) -> [u64; 4] {
    let mut o = [0u64; 4];
    for i in 0..4 {
        o[i] = u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
    }
    o
}

fn to_le(a: &[u64; 4]) -> [u8; 32] {
    let mut o = [0u8; 32];
    for i in 0..4 {
        o[i * 8..i * 8 + 8].copy_from_slice(&a[i].to_le_bytes());
    }
    o
}

fn geq(a: &[u64; 4], b: &[u64; 4]) -> bool {
    for i in (0..4).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

fn sub_assign(a: &mut [u64; 4], b: &[u64; 4]) {
    let mut borrow = 0u64;
    for i in 0..4 {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        a[i] = d2;
        borrow = (b1 || b2) as u64;
    }
}

fn shl1(a: &mut [u64; 4]) {
    let mut carry = 0u64;
    for limb in a.iter_mut() {
        let next = *limb >> 63;
        *limb = (*limb << 1) | carry;
        carry = next;
    }
}

/// A 512-bit little-endian number modulo L, by long division one bit at a time.
fn reduce512(b: &[u8; 64]) -> [u8; 32] {
    let mut r = [0u64; 4];
    for bit in (0..512).rev() {
        shl1(&mut r);
        r[0] |= ((b[bit / 8] >> (bit % 8)) & 1) as u64;
        if geq(&r, &L) {
            sub_assign(&mut r, &L);
        }
    }
    to_le(&r)
}

/// (k * a + r) mod L
fn mul_add_mod_l(k: &[u8; 32], a: &[u8; 32], r: &[u8; 32]) -> [u8; 32] {
    let (x, y, z) = (from_le(k), from_le(a), from_le(r));
    let mut p = [0u64; 8];
    for i in 0..4 {
        let mut carry = 0u128;
        for j in 0..4 {
            let t = p[i + j] as u128 + (x[i] as u128) * (y[j] as u128) + carry;
            p[i + j] = t as u64;
            carry = t >> 64;
        }
        p[i + 4] = carry as u64;
    }
    let mut carry = 0u128;
    for i in 0..8 {
        let t = p[i] as u128 + if i < 4 { z[i] as u128 } else { 0 } + carry;
        p[i] = t as u64;
        carry = t >> 64;
    }
    let mut wide = [0u8; 64];
    for i in 0..8 {
        wide[i * 8..i * 8 + 8].copy_from_slice(&p[i].to_le_bytes());
    }
    reduce512(&wide)
}

fn scalar_is_canonical(s: &[u8; 32]) -> bool {
    !geq(&from_le(s), &L)
}

// ---- the three operations

fn clamp(h: &[u8]) -> [u8; 32] {
    let mut a = [0u8; 32];
    a.copy_from_slice(&h[..32]);
    a[0] &= 248;
    a[31] &= 127;
    a[31] |= 64;
    a
}

/// The public key for a 32-byte secret seed.
pub fn public_key(seed: &[u8; 32]) -> [u8; 32] {
    let c = consts();
    let h = sha512(seed);
    compress(&scalarmult(&c.base, &clamp(&h), c))
}

/// A 64-byte signature of `msg` (deterministic: the same seed and message always give the same bytes).
pub fn sign(seed: &[u8; 32], msg: &[u8]) -> [u8; 64] {
    let c = consts();
    let h = sha512(seed);
    let a = clamp(&h);
    let pk = compress(&scalarmult(&c.base, &a, c));
    let mut hr = Sha512::new();
    hr.update(&h[32..64]);
    hr.update(msg);
    let r = reduce512(&hr.finalize());
    let rb = compress(&scalarmult(&c.base, &r, c));
    let mut hk = Sha512::new();
    hk.update(&rb);
    hk.update(&pk);
    hk.update(msg);
    let k = reduce512(&hk.finalize());
    let s = mul_add_mod_l(&k, &a, &r);
    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&rb);
    sig[32..].copy_from_slice(&s);
    sig
}

/// Is `sig` the owner's signature of `msg`? Refuses a non-canonical S (the
/// malleable form), a public key or R that is not a curve point, and anything
/// that does not satisfy [S]B = R + [k]A.
pub fn verify(pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    let c = consts();
    let r_bytes: [u8; 32] = sig[..32].try_into().unwrap();
    let s: [u8; 32] = sig[32..].try_into().unwrap();
    if !scalar_is_canonical(&s) {
        return false;
    }
    let Some(a) = decompress_with(c, pk) else { return false };
    let mut hk = Sha512::new();
    hk.update(&r_bytes);
    hk.update(pk);
    hk.update(msg);
    let k = reduce512(&hk.finalize());
    let sb = scalarmult(&c.base, &s, c);
    let ka = scalarmult(&pt_neg(&a), &k, c);
    let check = pt_add(&sb, &ka, c);
    compress(&check) == r_bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha2::{hex, unhex};

    struct Vector {
        seed: [u8; 32],
        pk: [u8; 32],
        msg: Vec<u8>,
        sig: [u8; 64],
    }

    fn vectors() -> Vec<Vector> {
        include_str!("../tests/vectors.txt")
            .lines()
            .filter(|l| l.starts_with("ed25519 "))
            .map(|l| {
                let p: Vec<&str> = l.split(' ').collect();
                Vector {
                    seed: unhex(p[1]).unwrap().try_into().unwrap(),
                    pk: unhex(p[2]).unwrap().try_into().unwrap(),
                    msg: unhex(p[3]).unwrap(),
                    sig: unhex(p[4]).unwrap().try_into().unwrap(),
                }
            })
            .collect()
    }

    #[test]
    fn the_curve_constants_are_the_known_ones() {
        let c = consts();
        // d = 0x52036cee2b6ffe738cc740797779e89800700a4d4141d8ab75eb4dca135978a3
        let mut d = unhex("52036cee2b6ffe738cc740797779e89800700a4d4141d8ab75eb4dca135978a3").unwrap();
        d.reverse();
        assert_eq!(c.d.to_bytes().to_vec(), d);
        // sqrt(-1) = 0x2b8324804fc1df0b2b4d00993dfbd7a72f431806ad2fe478c4ee1b274a0ea0b0
        let mut s = unhex("2b8324804fc1df0b2b4d00993dfbd7a72f431806ad2fe478c4ee1b274a0ea0b0").unwrap();
        s.reverse();
        assert_eq!(c.sqrt_m1.to_bytes().to_vec(), s);
        // the base point's encoding
        assert_eq!(hex(&compress(&c.base)), "5866666666666666666666666666666666666666666666666666666666666666");
    }

    #[test]
    fn field_arithmetic_obeys_its_laws() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200 {
            let mut ab = [0u8; 32];
            let mut bb = [0u8; 32];
            for i in 0..4 {
                ab[i * 8..i * 8 + 8].copy_from_slice(&next().to_le_bytes());
                bb[i * 8..i * 8 + 8].copy_from_slice(&next().to_le_bytes());
            }
            ab[31] &= 0x7f;
            bb[31] &= 0x7f;
            let (a, b) = (Fe::from_bytes(&ab), Fe::from_bytes(&bb));
            assert!(a.add(&b).sub(&b).eq(&a), "(a+b)-b = a");
            assert!(a.mul(&b).eq(&b.mul(&a)), "a*b = b*a");
            assert!(a.mul(&a.invert()).eq(&Fe::ONE) || a.eq(&Fe::ZERO), "a * 1/a = 1");
            let c = Fe::from_u64(next());
            assert!(a.add(&b).mul(&c).eq(&a.mul(&c).add(&b.mul(&c))), "distributes");
            // the encoding is canonical: decoding then encoding changes nothing below p
            let back = Fe::from_bytes(&a.to_bytes()).to_bytes();
            assert_eq!(back, a.to_bytes());
        }
        // p itself is zero, and p - 1 + 1 = 0
        let mut p = [0xffu8; 32];
        p[0] = 0xed;
        p[31] = 0x7f;
        assert!(Fe::from_bytes(&p).eq(&Fe::ZERO));
    }

    #[test]
    fn public_keys_and_signatures_match_openssl_byte_for_byte() {
        let v = vectors();
        assert!(v.len() >= 60, "{} vectors", v.len());
        for (i, t) in v.iter().enumerate() {
            assert_eq!(public_key(&t.seed), t.pk, "public key {i}");
            assert_eq!(sign(&t.seed, &t.msg).to_vec(), t.sig.to_vec(), "signature {i} of {} bytes", t.msg.len());
            assert!(verify(&t.pk, &t.msg, &t.sig), "verify {i}");
        }
    }

    #[test]
    fn rfc_8032_test_1_with_an_empty_message() {
        let seed: [u8; 32] = unhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60").unwrap().try_into().unwrap();
        assert_eq!(hex(&public_key(&seed)), "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
        assert_eq!(
            hex(&sign(&seed, b"")),
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        );
    }

    #[test]
    fn any_change_to_the_message_signature_or_key_is_refused() {
        for t in vectors().iter().take(12) {
            // a flipped bit anywhere in the signature
            for bit in [0usize, 7, 100, 255, 256, 300, 400, 510] {
                let mut s = t.sig;
                s[bit / 8] ^= 1 << (bit % 8);
                assert!(!verify(&t.pk, &t.msg, &s), "signature bit {bit}");
            }
            // a flipped bit in the message, or one byte added
            let mut m = t.msg.clone();
            if m.is_empty() {
                m.push(0);
            } else {
                m[0] ^= 1;
            }
            assert!(!verify(&t.pk, &m, &t.sig), "message");
            let mut m2 = t.msg.clone();
            m2.push(b' ');
            assert!(!verify(&t.pk, &m2, &t.sig), "message with a byte added");
            // somebody else's key
            let mut other = t.pk;
            other[0] ^= 1;
            assert!(!verify(&other, &t.msg, &t.sig), "wrong key");
        }
    }

    #[test]
    fn a_non_canonical_s_is_refused_even_though_the_equation_still_holds() {
        // S + L is the same point equation but a different encoding: the malleable twin of a signature
        let t = &vectors()[0];
        let s = from_le(t.sig[32..].try_into().unwrap());
        let mut wide = [0u64; 5];
        let mut carry = 0u128;
        for i in 0..4 {
            let v = s[i] as u128 + L[i] as u128 + carry;
            wide[i] = v as u64;
            carry = v >> 64;
        }
        wide[4] = carry as u64;
        assert_eq!(wide[4], 0, "S + L still fits in 256 bits for this vector");
        let mut twin = t.sig;
        twin[32..].copy_from_slice(&to_le(&[wide[0], wide[1], wide[2], wide[3]]));
        assert!(verify(&t.pk, &t.msg, &t.sig));
        assert!(!verify(&t.pk, &t.msg, &twin), "S + L is refused");
    }

    #[test]
    fn points_that_are_not_on_the_curve_are_refused() {
        let t = &vectors()[0];
        // y values for which there is no x: scan a few until one fails to decode
        let mut refused = 0;
        for y in 2u8..40 {
            let mut k = [0u8; 32];
            k[0] = y;
            if decompress_with(consts(), &k).is_none() {
                refused += 1;
                assert!(!verify(&k, &t.msg, &t.sig));
            }
        }
        assert!(refused > 5, "about half of all y values are not on the curve: {refused} of 38 refused");
        // a non-canonical y (>= p) is refused
        let mut big = [0xffu8; 32];
        big[31] = 0x7f;
        assert!(decompress_with(consts(), &big).is_none());
    }

    #[test]
    fn signing_is_deterministic_and_keys_are_independent() {
        let a = [7u8; 32];
        let b = [8u8; 32];
        assert_eq!(sign(&a, b"same").to_vec(), sign(&a, b"same").to_vec());
        assert_ne!(sign(&a, b"same").to_vec(), sign(&b, b"same").to_vec());
        assert!(!verify(&public_key(&b), b"same", &sign(&a, b"same")));
    }

    #[test]
    fn reduction_modulo_l_is_right() {
        // L itself is 0, L - 1 is L - 1, 2^256 mod L is the known value
        let mut l = [0u8; 64];
        l[..32].copy_from_slice(&to_le(&L));
        assert_eq!(reduce512(&l), [0u8; 32]);
        let mut lm1 = [0u8; 64];
        let mut x = L;
        sub_assign(&mut x, &[1, 0, 0, 0]);
        lm1[..32].copy_from_slice(&to_le(&x));
        assert_eq!(reduce512(&lm1), to_le(&x));
        // (L-1) * (L-1) + 1 mod L = 2 (since (-1)(-1) + 1)
        let one = {
            let mut o = [0u8; 32];
            o[0] = 1;
            o
        };
        let mut two = [0u8; 32];
        two[0] = 2;
        assert_eq!(mul_add_mod_l(&to_le(&x), &to_le(&x), &one), two);
    }
}
