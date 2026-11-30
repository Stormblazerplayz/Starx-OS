//! A PNG writer with no compression (stored deflate blocks) and no
//! dependency. The files are big; they exist to be looked at, on a sheet of
//! frames, not to be kept.

fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    for (n, slot) in t.iter_mut().enumerate() {
        let mut c = n as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *slot = c;
    }
    t
}

fn crc32(table: &[u32; 256], parts: &[&[u8]]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for part in parts {
        for &b in *part {
            c = table[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
        }
    }
    c ^ 0xFFFF_FFFF
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, table: &[u32; 256], kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(table, &[kind, data]).to_be_bytes());
}

/// An 8-bit RGB PNG from RGBA pixels (the alpha is dropped: the frames are opaque).
pub fn encode_rgb_from_rgba(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    assert_eq!(rgba.len(), (w * h * 4) as usize);
    let table = crc_table();
    let mut raw = Vec::with_capacity((w * h * 3 + h) as usize);
    for y in 0..h as usize {
        raw.push(0); // filter: none
        for x in 0..w as usize {
            let i = (y * w as usize + x) * 4;
            raw.extend_from_slice(&rgba[i..i + 3]);
        }
    }
    let mut z = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    if chunks.peek().is_none() {
        z.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    }
    while let Some(c) = chunks.next() {
        z.push(if chunks.peek().is_none() { 1 } else { 0 });
        z.extend_from_slice(&(c.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        z.extend_from_slice(c);
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, &table, b"IHDR", &ihdr);
    chunk(&mut out, &table, b"IDAT", &z);
    chunk(&mut out, &table, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// walk the chunks and check every length and checksum
    fn check(png: &[u8]) -> (u32, u32, Vec<u8>) {
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let table = crc_table();
        let mut i = 8;
        let (mut w, mut h) = (0, 0);
        let mut idat = Vec::new();
        let mut ended = false;
        while i < png.len() {
            let len = u32::from_be_bytes(png[i..i + 4].try_into().unwrap()) as usize;
            let kind = &png[i + 4..i + 8];
            let data = &png[i + 8..i + 8 + len];
            let crc = u32::from_be_bytes(png[i + 8 + len..i + 12 + len].try_into().unwrap());
            assert_eq!(crc, crc32(&table, &[kind, data]), "crc of {}", String::from_utf8_lossy(kind));
            match kind {
                b"IHDR" => {
                    w = u32::from_be_bytes(data[0..4].try_into().unwrap());
                    h = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    assert_eq!(&data[8..], &[8, 2, 0, 0, 0]);
                }
                b"IDAT" => idat.extend_from_slice(data),
                b"IEND" => ended = true,
                other => panic!("unexpected chunk {other:?}"),
            }
            i += 12 + len;
        }
        assert!(ended && i == png.len());
        // un-store the zlib stream and verify its adler32
        assert_eq!(&idat[..2], &[0x78, 0x01]);
        let mut j = 2;
        let mut raw = Vec::new();
        loop {
            let last = idat[j] & 1 == 1;
            assert_eq!(idat[j] & 0xFE, 0, "stored block");
            let len = u16::from_le_bytes([idat[j + 1], idat[j + 2]]) as usize;
            let nlen = u16::from_le_bytes([idat[j + 3], idat[j + 4]]);
            assert_eq!(nlen, !(len as u16));
            raw.extend_from_slice(&idat[j + 5..j + 5 + len]);
            j += 5 + len;
            if last {
                break;
            }
        }
        assert_eq!(u32::from_be_bytes(idat[j..j + 4].try_into().unwrap()), adler32(&raw));
        assert_eq!(j + 4, idat.len());
        (w, h, raw)
    }

    #[test]
    fn a_small_image_round_trips_through_its_own_structure() {
        let (w, h) = (5u32, 3u32);
        let mut rgba = Vec::new();
        for i in 0..(w * h) {
            rgba.extend_from_slice(&[i as u8, (i * 3) as u8, (i * 7) as u8, 255]);
        }
        let png = encode_rgb_from_rgba(w, h, &rgba);
        let (cw, ch, raw) = check(&png);
        assert_eq!((cw, ch), (w, h));
        assert_eq!(raw.len(), (h * (1 + w * 3)) as usize);
        // pixel 7 = row 1, column 2
        let row = 1 + 1 * (1 + 3 * w as usize);
        assert_eq!(&raw[row + 2 * 3..row + 2 * 3 + 3], &[7, 21, 49]);
    }

    #[test]
    fn an_image_bigger_than_one_stored_block_is_split_and_still_valid() {
        let (w, h) = (300u32, 100u32); // 90 KB of pixels: two blocks
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
        let png = encode_rgb_from_rgba(w, h, &rgba);
        let (cw, ch, raw) = check(&png);
        assert_eq!((cw, ch), (w, h));
        assert!(raw.len() > 65535);
    }

    #[test]
    fn the_checksums_match_known_values() {
        let t = crc_table();
        assert_eq!(crc32(&t, &[b"123456789"]), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }
}
