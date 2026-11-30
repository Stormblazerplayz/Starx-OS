//! What a GGUF file says about itself -- its metadata and the size of every
//! tensor -- read without touching the weights.
//!
//! That is all a placement needs: how many layers, how many experts, how big
//! each tensor is. The header of a 17 GiB file is a few megabytes (most of it
//! the tokenizer's vocabulary), so this is a read of a few megabytes, not of
//! the model.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    U(u64),
    I(i64),
    F(f64),
    B(bool),
    S(String),
    /// A numeric array of at most 4096 elements (head counts per layer, say).
    Nums(Vec<f64>),
    /// An array that was not kept: only its length. The vocabulary, mostly.
    Arr(u64),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tensor {
    pub name: String,
    pub dims: Vec<u64>,
    pub ty: u32,
    pub offset: u64,
}

impl Tensor {
    pub fn elements(&self) -> u64 {
        self.dims.iter().product()
    }

    pub fn bytes(&self) -> u64 {
        let (_, per_block, per_elems) = type_info(self.ty).unwrap_or(("?", 2, 1));
        self.elements() * per_block / per_elems
    }
}

#[derive(Clone, Debug)]
pub struct Gguf {
    pub version: u32,
    pub kv: BTreeMap<String, Val>,
    pub tensors: Vec<Tensor>,
    pub file_bytes: u64,
}

impl Gguf {
    pub fn int(&self, key: &str) -> Option<u64> {
        match self.kv.get(key)? {
            Val::U(u) => Some(*u),
            Val::I(i) if *i >= 0 => Some(*i as u64),
            _ => None,
        }
    }

    pub fn float(&self, key: &str) -> Option<f64> {
        match self.kv.get(key)? {
            Val::F(f) => Some(*f),
            Val::U(u) => Some(*u as f64),
            Val::I(i) => Some(*i as f64),
            _ => None,
        }
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        match self.kv.get(key)? {
            Val::S(s) => Some(s),
            _ => None,
        }
    }

    /// The architecture's own key: `llama.block_count` for `("block_count")`
    /// when `general.architecture` is `llama`.
    pub fn arch_key(&self, suffix: &str) -> String {
        format!("{}.{}", self.str("general.architecture").unwrap_or(""), suffix)
    }

    pub fn arch_int(&self, suffix: &str) -> Option<u64> {
        self.int(&self.arch_key(suffix))
    }

    pub fn tensor_bytes(&self) -> u64 {
        self.tensors.iter().map(|t| t.bytes()).sum()
    }
}

/// (name, bytes per block, elements per block) for each tensor type the file
/// format defines. A block is the unit a quantisation packs: 32 values in 18
/// bytes for Q4_0, 256 in 144 for Q4_K, and so on.
pub fn type_info(ty: u32) -> Option<(&'static str, u64, u64)> {
    Some(match ty {
        0 => ("F32", 4, 1),
        1 => ("F16", 2, 1),
        2 => ("Q4_0", 18, 32),
        3 => ("Q4_1", 20, 32),
        6 => ("Q5_0", 22, 32),
        7 => ("Q5_1", 24, 32),
        8 => ("Q8_0", 34, 32),
        10 => ("Q2_K", 84, 256),
        11 => ("Q3_K", 110, 256),
        12 => ("Q4_K", 144, 256),
        13 => ("Q5_K", 176, 256),
        14 => ("Q6_K", 210, 256),
        15 => ("Q8_K", 292, 256),
        16 => ("IQ2_XXS", 66, 256),
        17 => ("IQ2_XS", 74, 256),
        18 => ("IQ3_XXS", 98, 256),
        19 => ("IQ1_S", 50, 256),
        20 => ("IQ4_NL", 18, 32),
        21 => ("IQ3_S", 110, 256),
        22 => ("IQ2_S", 82, 256),
        23 => ("IQ4_XS", 136, 256),
        24 => ("I8", 1, 1),
        25 => ("I16", 2, 1),
        26 => ("I32", 4, 1),
        27 => ("I64", 8, 1),
        28 => ("F64", 8, 1),
        29 => ("IQ1_M", 56, 256),
        30 => ("BF16", 2, 1),
        39 => ("MXFP4", 17, 32),
        _ => return None,
    })
}

// -------------------------------------------------------------------- the reader

struct Rd<R: Read + Seek> {
    r: R,
}

/// A string or a count past this is a corrupt file, not a big model.
const SANE: u64 = 1 << 28;

impl<R: Read + Seek> Rd<R> {
    fn bytes(&mut self, n: usize) -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; n];
        self.r.read_exact(&mut b).map_err(|e| format!("truncated GGUF header: {e}"))?;
        Ok(b)
    }

    fn arr<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut b = [0u8; N];
        self.r.read_exact(&mut b).map_err(|e| format!("truncated GGUF header: {e}"))?;
        Ok(b)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.arr::<1>()?[0])
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.arr()?))
    }

    fn string(&mut self) -> Result<String, String> {
        let n = self.u64()?;
        if n > SANE {
            return Err(format!("a string of {n} bytes in the GGUF header: the file is damaged"));
        }
        Ok(String::from_utf8_lossy(&self.bytes(n as usize)?).into_owned())
    }

    fn skip(&mut self, n: u64) -> Result<(), String> {
        // A short skip is a read that is thrown away. It has to be: a seek on
        // a BufReader drops its buffer, and a vocabulary is 150,000 short
        // strings -- 150,000 refills of a megabyte each, which over a network
        // share took minutes. Only a long skip (a table of scores) seeks.
        if n <= 1 << 16 {
            let mut scratch = [0u8; 4096];
            let mut left = n;
            while left > 0 {
                let k = left.min(scratch.len() as u64) as usize;
                self.r.read_exact(&mut scratch[..k]).map_err(|e| format!("truncated GGUF header: {e}"))?;
                left -= k as u64;
            }
            return Ok(());
        }
        self.r.seek(SeekFrom::Current(n as i64)).map_err(|e| format!("seek in the GGUF header: {e}"))?;
        Ok(())
    }

    fn skip_string(&mut self) -> Result<(), String> {
        let n = self.u64()?;
        if n > SANE {
            return Err(format!("a string of {n} bytes in the GGUF header: the file is damaged"));
        }
        self.skip(n)
    }

    /// Size of one element of a fixed-width value type, or None for strings
    /// and arrays.
    fn width(ty: u32) -> Option<u64> {
        match ty {
            0 | 1 | 7 => Some(1),
            2 | 3 => Some(2),
            4..=6 => Some(4),
            10..=12 => Some(8),
            _ => None,
        }
    }

    fn scalar(&mut self, ty: u32) -> Result<Val, String> {
        Ok(match ty {
            0 => Val::U(self.u8()? as u64),
            1 => Val::I(self.u8()? as i8 as i64),
            2 => Val::U(u16::from_le_bytes(self.arr()?) as u64),
            3 => Val::I(i16::from_le_bytes(self.arr()?) as i64),
            4 => Val::U(self.u32()? as u64),
            5 => Val::I(i32::from_le_bytes(self.arr()?) as i64),
            6 => Val::F(f32::from_le_bytes(self.arr()?) as f64),
            7 => Val::B(self.u8()? != 0),
            10 => Val::U(self.u64()?),
            11 => Val::I(i64::from_le_bytes(self.arr()?)),
            12 => Val::F(f64::from_le_bytes(self.arr()?)),
            other => return Err(format!("value type {other} is not a scalar")),
        })
    }

    fn value(&mut self, ty: u32) -> Result<Val, String> {
        match ty {
            8 => Ok(Val::S(self.string()?)),
            9 => {
                let et = self.u32()?;
                let n = self.u64()?;
                if n > SANE * 4 {
                    return Err(format!("an array of {n} elements in the GGUF header: the file is damaged"));
                }
                if let Some(w) = Self::width(et) {
                    if n <= 4096 {
                        let mut v = Vec::with_capacity(n as usize);
                        for _ in 0..n {
                            v.push(match self.scalar(et)? {
                                Val::U(u) => u as f64,
                                Val::I(i) => i as f64,
                                Val::F(f) => f,
                                Val::B(b) => b as u8 as f64,
                                _ => 0.0,
                            });
                        }
                        return Ok(Val::Nums(v));
                    }
                    self.skip(n * w)?;
                } else if et == 8 {
                    for _ in 0..n {
                        self.skip_string()?;
                    }
                } else if et == 9 {
                    for _ in 0..n {
                        self.value(9)?;
                    }
                } else {
                    return Err(format!("an array of type {et} in the GGUF header"));
                }
                Ok(Val::Arr(n))
            }
            t => self.scalar(t),
        }
    }
}

fn parse<R: Read + Seek>(r: R, file_bytes: u64) -> Result<Gguf, String> {
    let mut r = Rd { r };
    if &r.arr::<4>()? != b"GGUF" {
        return Err("not a GGUF file".to_string());
    }
    let version = r.u32()?;
    if !(2..=3).contains(&version) {
        return Err(format!("GGUF version {version} is not one this reads (2 and 3 are)"));
    }
    let n_tensors = r.u64()?;
    let n_kv = r.u64()?;
    if n_tensors > 1 << 20 || n_kv > 1 << 20 {
        return Err(format!("{n_tensors} tensors and {n_kv} metadata keys: the file is damaged"));
    }
    let mut kv = BTreeMap::new();
    for _ in 0..n_kv {
        let key = r.string()?;
        let ty = r.u32()?;
        let v = r.value(ty)?;
        kv.insert(key, v);
    }
    let mut tensors = Vec::with_capacity(n_tensors as usize);
    for _ in 0..n_tensors {
        let name = r.string()?;
        let nd = r.u32()?;
        if nd > 8 {
            return Err(format!("tensor {name} has {nd} dimensions: the file is damaged"));
        }
        let mut dims = Vec::with_capacity(nd as usize);
        for _ in 0..nd {
            dims.push(r.u64()?);
        }
        let ty = r.u32()?;
        let offset = r.u64()?;
        tensors.push(Tensor { name, dims, ty, offset });
    }
    Ok(Gguf { version, kv, tensors, file_bytes })
}

/// Read the header and tensor table of a GGUF file.
pub fn read(path: &Path) -> Result<Gguf, String> {
    let f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let file_bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
    parse(BufReader::with_capacity(1 << 20, f), file_bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn read_bytes(bytes: &[u8]) -> Result<Gguf, String> {
    parse(std::io::Cursor::new(bytes), bytes.len() as u64)
}

#[cfg(test)]
pub mod testing {
    //! A GGUF writer small enough to keep in a test, so the reader is checked
    //! against bytes that were laid out by a second piece of code.
    use super::*;

    pub enum W {
        U32(u32),
        U64(u64),
        F32(f32),
        Bool(bool),
        S(&'static str),
        ArrU32(Vec<u32>),
        ArrStr(Vec<&'static str>),
        ArrF32Big(usize),
    }

    fn string(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(&(s.len() as u64).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }

    pub fn build(kv: &[(&str, W)], tensors: &[(&str, &[u64], u32)]) -> Vec<u8> {
        let mut out = b"GGUF".to_vec();
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&(tensors.len() as u64).to_le_bytes());
        out.extend_from_slice(&(kv.len() as u64).to_le_bytes());
        for (k, v) in kv {
            string(&mut out, k);
            match v {
                W::U32(x) => {
                    out.extend_from_slice(&4u32.to_le_bytes());
                    out.extend_from_slice(&x.to_le_bytes());
                }
                W::U64(x) => {
                    out.extend_from_slice(&10u32.to_le_bytes());
                    out.extend_from_slice(&x.to_le_bytes());
                }
                W::F32(x) => {
                    out.extend_from_slice(&6u32.to_le_bytes());
                    out.extend_from_slice(&x.to_le_bytes());
                }
                W::Bool(x) => {
                    out.extend_from_slice(&7u32.to_le_bytes());
                    out.push(*x as u8);
                }
                W::S(s) => {
                    out.extend_from_slice(&8u32.to_le_bytes());
                    string(&mut out, s);
                }
                W::ArrU32(a) => {
                    out.extend_from_slice(&9u32.to_le_bytes());
                    out.extend_from_slice(&4u32.to_le_bytes());
                    out.extend_from_slice(&(a.len() as u64).to_le_bytes());
                    for x in a {
                        out.extend_from_slice(&x.to_le_bytes());
                    }
                }
                W::ArrStr(a) => {
                    out.extend_from_slice(&9u32.to_le_bytes());
                    out.extend_from_slice(&8u32.to_le_bytes());
                    out.extend_from_slice(&(a.len() as u64).to_le_bytes());
                    for s in a {
                        string(&mut out, s);
                    }
                }
                W::ArrF32Big(n) => {
                    out.extend_from_slice(&9u32.to_le_bytes());
                    out.extend_from_slice(&6u32.to_le_bytes());
                    out.extend_from_slice(&(*n as u64).to_le_bytes());
                    out.extend(std::iter::repeat(0u8).take(n * 4));
                }
            }
        }
        let mut off = 0u64;
        for (name, dims, ty) in tensors {
            string(&mut out, name);
            out.extend_from_slice(&(dims.len() as u32).to_le_bytes());
            for d in *dims {
                out.extend_from_slice(&d.to_le_bytes());
            }
            out.extend_from_slice(&ty.to_le_bytes());
            out.extend_from_slice(&off.to_le_bytes());
            let t = Tensor { name: name.to_string(), dims: dims.to_vec(), ty: *ty, offset: off };
            off += t.bytes();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn the_header_is_read_and_arrays_are_kept_only_when_small() {
        let bytes = build(
            &[
                ("general.architecture", W::S("llama")),
                ("llama.block_count", W::U32(14)),
                ("llama.attention.head_count_kv", W::ArrU32(vec![2, 2, 0])),
                ("llama.rope.freq_base", W::F32(10000.0)),
                ("tokenizer.ggml.tokens", W::ArrStr(vec!["a", "bb", "ccc"])),
                ("tokenizer.ggml.scores", W::ArrF32Big(5000)),
                ("llama.some_flag", W::Bool(true)),
                ("general.file_size", W::U64(1 << 40)),
            ],
            &[("token_embd.weight", &[640, 33039], 8), ("blk.0.attn_norm.weight", &[640], 0)],
        );
        let g = read_bytes(&bytes).unwrap();
        assert_eq!(g.version, 3);
        assert_eq!(g.str("general.architecture"), Some("llama"));
        assert_eq!(g.arch_int("block_count"), Some(14));
        assert_eq!(g.kv["llama.attention.head_count_kv"], Val::Nums(vec![2.0, 2.0, 0.0]));
        assert_eq!(g.kv["tokenizer.ggml.tokens"], Val::Arr(3));
        assert_eq!(g.kv["tokenizer.ggml.scores"], Val::Arr(5000));
        assert_eq!(g.kv["llama.some_flag"], Val::B(true));
        assert_eq!(g.int("general.file_size"), Some(1 << 40));
        assert_eq!(g.float("llama.rope.freq_base"), Some(10000.0));
        assert_eq!(g.tensors.len(), 2);
        // Q8_0: 34 bytes per 32 values
        assert_eq!(g.tensors[0].bytes(), 640 * 33039 / 32 * 34);
        assert_eq!(g.tensors[1].bytes(), 640 * 4);
        assert_eq!(g.tensor_bytes(), g.tensors[0].bytes() + g.tensors[1].bytes());
    }

    #[test]
    fn a_vocabulary_of_150000_tokens_is_skipped_quickly_from_a_file() {
        // The header of a real model is dominated by its tokenizer: 150,000 short strings. Skipping
        // each with a seek dropped the reader's buffer and re-read a megabyte per string.
        let toks: Vec<&'static str> = (0..150_000).map(|_| "token-text").collect();
        let bytes = build(&[("general.architecture", W::S("llama")), ("tokenizer.ggml.tokens", W::ArrStr(toks))], &[("x", &[4], 0)]);
        let path = std::env::temp_dir().join(format!("starx-pool-vocab-{}.gguf", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let t = std::time::Instant::now();
        let g = read(&path).unwrap();
        let took = t.elapsed();
        let _ = std::fs::remove_file(&path);
        assert_eq!(g.kv["tokenizer.ggml.tokens"], Val::Arr(150_000));
        assert_eq!(g.tensors.len(), 1);
        assert!(took.as_secs_f64() < 3.0, "took {took:?}");
    }

    #[test]
    fn a_file_that_is_not_gguf_or_is_cut_short_is_an_error_not_a_guess() {
        assert!(read_bytes(b"GGML\0\0\0\0").unwrap_err().contains("not a GGUF"));
        let mut v1 = b"GGUF".to_vec();
        v1.extend_from_slice(&1u32.to_le_bytes());
        v1.extend_from_slice(&[0u8; 16]);
        assert!(read_bytes(&v1).unwrap_err().contains("version 1"));
        let bytes = build(&[("general.architecture", W::S("llama"))], &[("x", &[4], 0)]);
        assert!(read_bytes(&bytes[..bytes.len() - 3]).unwrap_err().contains("truncated"));
        // a tensor count no real model has
        let mut huge = b"GGUF".to_vec();
        huge.extend_from_slice(&3u32.to_le_bytes());
        huge.extend_from_slice(&u64::MAX.to_le_bytes());
        huge.extend_from_slice(&0u64.to_le_bytes());
        assert!(read_bytes(&huge).unwrap_err().contains("damaged"));
    }

    #[test]
    fn every_block_type_has_a_size_and_an_unknown_one_assumes_two_bytes() {
        for ty in [0, 1, 2, 3, 6, 7, 8, 10, 11, 12, 13, 14, 15, 30, 39] {
            let (_, b, e) = type_info(ty).unwrap();
            assert!(b > 0 && e > 0, "type {ty}");
        }
        let t = Tensor { name: "x".into(), dims: vec![10, 10], ty: 999, offset: 0 };
        assert_eq!(t.bytes(), 200);
        // Q4_K: 256 values in 144 bytes = 4.5 bits per weight
        let t = Tensor { name: "x".into(), dims: vec![256, 4], ty: 12, offset: 0 };
        assert_eq!(t.bytes(), 4 * 144);
    }
}
