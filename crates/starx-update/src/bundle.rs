//! The bundle file: a header, the signed manifest, the signature, and the
//! files' bytes one after another in the manifest's order.
//!
//!   "STARXUP1\n"  9 bytes
//!   manifest length, u32 little-endian
//!   the manifest (text, see manifest.rs)
//!   the signature, 64 bytes, over SIG_CONTEXT + the manifest
//!   the payload: every `file` entry's bytes in order, nothing else
//!
//! Opening a bundle checks the signature and the exact length; the files' own
//! hashes are checked as they are staged.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::ed25519;
use crate::manifest::{Entry, Manifest, MAGIC, MAX_MANIFEST, SIG_CONTEXT};
use crate::sha2::Sha256;

#[derive(Debug)]
pub struct Bundle {
    pub manifest: Manifest,
    pub path: PathBuf,
    pub payload_start: u64,
}

pub fn signed_message(manifest: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(SIG_CONTEXT.len() + manifest.len());
    m.extend_from_slice(SIG_CONTEXT);
    m.extend_from_slice(manifest);
    m
}

/// Open a bundle: the signature must be the owner's, the manifest strictly valid,
/// and the file exactly as long as the manifest says (no truncation, no tail).
pub fn open(path: &Path, pubkey: &[u8; 32]) -> Result<Bundle, String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut head = [0u8; 13];
    f.read_exact(&mut head).map_err(|_| "too short to be an update bundle".to_string())?;
    if &head[..9] != MAGIC {
        return Err("not a Starx update bundle".into());
    }
    let mlen = u32::from_le_bytes(head[9..13].try_into().unwrap()) as usize;
    if mlen == 0 || mlen > MAX_MANIFEST || 13 + mlen as u64 + 64 > len {
        return Err("the manifest is missing, oversize, or runs past the end of the file".into());
    }
    let mut mbytes = vec![0u8; mlen];
    f.read_exact(&mut mbytes).map_err(|e| e.to_string())?;
    let mut sig = [0u8; 64];
    f.read_exact(&mut sig).map_err(|e| e.to_string())?;
    if !ed25519::verify(pubkey, &signed_message(&mbytes), &sig) {
        return Err("the signature is not from this system's update key".into());
    }
    let manifest = Manifest::parse(&mbytes)?;
    let payload_start = 13 + mlen as u64 + 64;
    let want = payload_start + manifest.payload_size();
    if len != want {
        return Err(format!("the file is {len} bytes but the manifest accounts for {want} ({})", if len < want { "truncated" } else { "extra data at the end" }));
    }
    Ok(Bundle { manifest, path: path.into(), payload_start })
}

impl Bundle {
    /// Where each file's bytes are: (index into the manifest's entries, offset in the file, size).
    pub fn ranges(&self) -> Vec<(usize, u64, u64)> {
        let mut at = self.payload_start;
        let mut v = Vec::new();
        for (i, e) in self.manifest.entries.iter().enumerate() {
            if let Entry::File { size, .. } = e {
                v.push((i, at, *size));
                at += size;
            }
        }
        v
    }

    pub fn reader(&self, offset: u64, size: u64) -> std::io::Result<std::io::Take<File>> {
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(offset))?;
        Ok(f.take(size))
    }
}

/// A file to put in a bundle.
pub struct PackFile {
    pub path: String,
    pub mode: u32,
    pub source: PathBuf,
}

fn hash_file(p: &Path) -> Result<(u64, [u8; 32]), String> {
    let mut f = File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut n = 0u64;
    loop {
        let r = f.read(&mut buf).map_err(|e| format!("{}: {e}", p.display()))?;
        if r == 0 {
            break;
        }
        h.update(&buf[..r]);
        n += r as u64;
    }
    Ok((n, h.finalize()))
}

/// Make a bundle. The manifest is parsed again with the receiver's own strict
/// parser before it is signed, so a bundle this refuses to build is one the
/// receiver would have refused.
pub fn pack(seed: &[u8; 32], name: &str, version: u64, created: &str, note: &str, files: &[PackFile], deletes: &[String], out: &Path) -> Result<Manifest, String> {
    pack_with(seed, name, version, created, note, files, deletes, out, &mut || {})
}

/// `between_passes` runs after the files are hashed and before they are written: the tests use it
/// to change a file in that gap.
#[allow(clippy::too_many_arguments)]
pub fn pack_with(
    seed: &[u8; 32],
    name: &str,
    version: u64,
    created: &str,
    note: &str,
    files: &[PackFile],
    deletes: &[String],
    out: &Path,
    between_passes: &mut dyn FnMut(),
) -> Result<Manifest, String> {
    let mut entries = Vec::new();
    for f in files {
        let (size, sha256) = hash_file(&f.source)?;
        entries.push(Entry::File { path: f.path.clone(), mode: f.mode, size, sha256 });
    }
    between_passes();
    for d in deletes {
        entries.push(Entry::Delete { path: d.clone() });
    }
    let manifest = Manifest { name: name.into(), version, created: created.into(), note: note.into(), entries };
    let text = manifest.to_text();
    let checked = Manifest::parse(text.as_bytes()).map_err(|e| format!("this bundle would be refused by the receiver: {e}"))?;
    let sig = ed25519::sign(seed, &signed_message(text.as_bytes()));

    let tmp = out.with_extension("part");
    let mut w = File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let mut write = |b: &[u8]| w.write_all(b).map_err(|e| e.to_string());
    write(MAGIC)?;
    write(&(text.len() as u32).to_le_bytes())?;
    write(text.as_bytes())?;
    write(&sig)?;
    for (f, e) in files.iter().zip(&checked.entries) {
        let Entry::File { sha256, size, .. } = e else { continue };
        let mut src = File::open(&f.source).map_err(|e| format!("{}: {e}", f.source.display()))?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut n = 0u64;
        loop {
            let r = src.read(&mut buf).map_err(|e| e.to_string())?;
            if r == 0 {
                break;
            }
            h.update(&buf[..r]);
            write(&buf[..r])?;
            n += r as u64;
        }
        if n != *size || h.finalize() != *sha256 {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("{} changed while the bundle was being made", f.source.display()));
        }
    }
    w.sync_all().map_err(|e| e.to_string())?;
    drop(w);
    std::fs::rename(&tmp, out).map_err(|e| e.to_string())?;
    Ok(checked)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::testutil::TempDir;

    pub fn key() -> ([u8; 32], [u8; 32]) {
        let seed = [42u8; 32];
        (seed, ed25519::public_key(&seed))
    }

    pub fn make(dir: &TempDir, version: u64, files: &[(&str, &[u8])], deletes: &[&str]) -> PathBuf {
        let (seed, _) = key();
        let mut pf = Vec::new();
        for (i, (p, data)) in files.iter().enumerate() {
            let src = dir.path().join(format!("src{version}-{i}"));
            std::fs::write(&src, data).unwrap();
            pf.push(PackFile { path: (*p).into(), mode: 0o755, source: src });
        }
        let out = dir.path().join(format!("b{version}.starxup"));
        let del: Vec<String> = deletes.iter().map(|s| s.to_string()).collect();
        pack(&seed, &format!("test-{version}"), version, "2026-10-11", "a test", &pf, &del, &out).unwrap();
        out
    }

    #[test]
    fn a_bundle_packs_opens_and_reads_back_its_files() {
        let dir = TempDir::new("bundle");
        let b = make(&dir, 1, &[("usr/bin/one", b"first file"), ("usr/share/two", b"second")], &["usr/share/old"]);
        let (_, pk) = key();
        let bundle = open(&b, &pk).unwrap();
        assert_eq!(bundle.manifest.entries.len(), 3);
        let r = bundle.ranges();
        assert_eq!(r.len(), 2);
        let mut got = Vec::new();
        bundle.reader(r[1].1, r[1].2).unwrap().read_to_end(&mut got).unwrap();
        assert_eq!(got, b"second");
    }

    #[test]
    fn the_wrong_key_a_changed_manifest_or_a_wrong_length_is_refused() {
        let dir = TempDir::new("bundle-bad");
        let b = make(&dir, 1, &[("usr/bin/one", b"first file")], &[]);
        let (_, pk) = key();
        assert!(open(&b, &pk).is_ok());
        let mut other = pk;
        other[5] ^= 1;
        assert!(open(&b, &other).unwrap_err().contains("signature"));
        let good = std::fs::read(&b).unwrap();
        // flip a byte inside the manifest
        let mut bad = good.clone();
        bad[20] ^= 1;
        let p = dir.path().join("flipped.starxup");
        std::fs::write(&p, &bad).unwrap();
        assert!(open(&p, &pk).is_err(), "a changed manifest");
        // truncated, and with a tail
        std::fs::write(&p, &good[..good.len() - 1]).unwrap();
        assert!(open(&p, &pk).unwrap_err().contains("truncated"));
        let mut tail = good.clone();
        tail.push(0);
        std::fs::write(&p, &tail).unwrap();
        assert!(open(&p, &pk).unwrap_err().contains("extra data"));
        // not a bundle at all, and empty
        std::fs::write(&p, b"hello world, this is not a bundle at all").unwrap();
        assert!(open(&p, &pk).is_err());
        std::fs::write(&p, b"").unwrap();
        assert!(open(&p, &pk).is_err());
        // a changed payload byte is NOT caught by open (the file's own hash catches it when it is staged)
        let mut payload = good.clone();
        let n = payload.len();
        payload[n - 1] ^= 1;
        std::fs::write(&p, &payload).unwrap();
        assert!(open(&p, &pk).is_ok());
    }

    #[test]
    fn packing_refuses_what_the_receiver_would_refuse() {
        let dir = TempDir::new("pack-refuse");
        let (seed, _) = key();
        let src = dir.path().join("s");
        std::fs::write(&src, b"x").unwrap();
        let out = dir.path().join("o.starxup");
        for (path, mode) in [("etc/passwd", 0o644), ("usr/../etc/passwd", 0o644), ("usr/bin/x", 0o4755), ("usr/bin/x", 0o666)] {
            let r = pack(&seed, "n", 1, "", "", &[PackFile { path: path.into(), mode, source: src.clone() }], &[], &out);
            assert!(r.is_err(), "{path} {mode:o} was packed");
        }
        assert!(!out.exists(), "nothing was written for a refused bundle");
    }

    #[test]
    fn a_source_that_changes_while_packing_is_noticed() {
        // hash it, change it (same length), write it: the second pass compares against the first
        let dir = TempDir::new("pack-race");
        let (seed, _) = key();
        let src = dir.path().join("s");
        std::fs::write(&src, b"before").unwrap();
        let out = dir.path().join("o.starxup");
        let files = [PackFile { path: "usr/bin/x".into(), mode: 0o755, source: src.clone() }];
        let r = pack_with(&seed, "n", 1, "", "", &files, &[], &out, &mut || std::fs::write(&src, b"AFTER!").unwrap());
        assert!(r.unwrap_err().contains("changed while the bundle was being made"));
        assert!(!out.exists() && !out.with_extension("part").exists(), "nothing is left behind");
        // and without the change it packs
        std::fs::write(&src, b"before").unwrap();
        assert_eq!(pack(&seed, "n", 1, "", "", &files, &[], &out).unwrap().payload_size(), 6);
    }
}
