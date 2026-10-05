//! Orbit link framing (contract section 3).
//!
//! ```text
//! u32 LE len   // bytes after this field, >= 5, <= 65536 + 5
//! u8  kind
//! u32 LE chan  // 0 for MSG
//! u8  payload[len - 5]
//! ```
//!
//! The decoder is incremental and never trusts the stream: a header that
//! cannot be right (impossible length, unknown kind) means framing was lost,
//! and it skips forward a byte at a time until headers make sense again,
//! counting what it threw away so the agent can say so once.

pub const MSG: u8 = 0x01;
/// Not in the v1 contract table: first/middle piece of a JSON object that did
/// not fit one frame; the next MSG is the last piece. Only used once the host
/// has said it understands it (hello with features:["msgpart"]).
pub const MSGPART: u8 = 0x02;
pub const OPEN: u8 = 0x10;
pub const OPENED: u8 = 0x11;
pub const REFUSED: u8 = 0x12;
pub const DATA: u8 = 0x13;
pub const EOF: u8 = 0x14;
pub const CLOSE: u8 = 0x15;
pub const CREDIT: u8 = 0x16;

pub const MAX_PAYLOAD: usize = 65536;
pub const HEADER: usize = 9;

pub fn known_kind(k: u8) -> bool {
    matches!(k, MSG | MSGPART | OPEN..=CREDIT)
}

pub fn kind_name(k: u8) -> &'static str {
    match k {
        MSG => "MSG",
        MSGPART => "MSGPART",
        OPEN => "OPEN",
        OPENED => "OPENED",
        REFUSED => "REFUSED",
        DATA => "DATA",
        EOF => "EOF",
        CLOSE => "CLOSE",
        CREDIT => "CREDIT",
        _ => "?",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub kind: u8,
    pub chan: u32,
    pub payload: Vec<u8>,
}

/// Append one frame to `out`. Payloads longer than the limit are a bug in the
/// caller; they are cut rather than sent malformed.
pub fn encode(kind: u8, chan: u32, payload: &[u8], out: &mut Vec<u8>) {
    let payload = &payload[..payload.len().min(MAX_PAYLOAD)];
    let len = (payload.len() + 5) as u32;
    out.extend_from_slice(&len.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&chan.to_le_bytes());
    out.extend_from_slice(payload);
}

#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    pos: usize,
    /// Bytes discarded while looking for a believable header.
    pub skipped: u64,
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder::default()
    }

    pub fn feed(&mut self, data: &[u8]) {
        // Compact before growing so the buffer stays about one frame big.
        if self.pos > 0 && (self.pos == self.buf.len() || self.pos > 65536) {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(data);
    }

    pub fn buffered(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// The next complete frame, if one is buffered.
    pub fn next(&mut self) -> Option<Frame> {
        loop {
            let avail = &self.buf[self.pos..];
            if avail.len() < HEADER {
                self.shrink();
                return None;
            }
            let len = u32::from_le_bytes([avail[0], avail[1], avail[2], avail[3]]) as usize;
            let kind = avail[4];
            if !(5..=MAX_PAYLOAD + 5).contains(&len) || !known_kind(kind) {
                self.pos += 1;
                self.skipped += 1;
                continue;
            }
            if avail.len() < 4 + len {
                return None;
            }
            let chan = u32::from_le_bytes([avail[5], avail[6], avail[7], avail[8]]);
            let payload = avail[HEADER..4 + len].to_vec();
            self.pos += 4 + len;
            return Some(Frame { kind, chan, payload });
        }
    }

    fn shrink(&mut self) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            if self.buf.capacity() > 256 * 1024 {
                self.buf.shrink_to(16 * 1024);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_the_contract_layout() {
        let mut out = Vec::new();
        encode(MSG, 0, b"{}", &mut out);
        assert_eq!(out, [7, 0, 0, 0, 1, 0, 0, 0, 0, b'{', b'}']);
        out.clear();
        encode(CREDIT, 0x01020304, &5u32.to_le_bytes(), &mut out);
        assert_eq!(out, [9, 0, 0, 0, 0x16, 4, 3, 2, 1, 5, 0, 0, 0]);
    }

    #[test]
    fn decodes_byte_by_byte() {
        let mut wire = Vec::new();
        encode(MSG, 0, br#"{"op":"hello"}"#, &mut wire);
        encode(DATA, 9, &vec![0xAB; 65536], &mut wire);
        encode(EOF, 9, b"", &mut wire);
        let mut d = Decoder::new();
        let mut got = Vec::new();
        for b in &wire {
            d.feed(std::slice::from_ref(b));
            while let Some(f) = d.next() {
                got.push(f);
            }
        }
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].payload, br#"{"op":"hello"}"#);
        assert_eq!(got[1].chan, 9);
        assert_eq!(got[1].payload.len(), 65536);
        assert_eq!(got[2].kind, EOF);
        assert_eq!(d.skipped, 0);
    }

    #[test]
    fn resyncs_after_garbage() {
        let mut wire = b"\x00garbage\xff\xff\xff\xff junk".to_vec();
        let n = wire.len();
        encode(MSG, 0, b"{\"a\":1}", &mut wire);
        let mut d = Decoder::new();
        d.feed(&wire);
        let f = d.next().expect("frame after garbage");
        assert_eq!(f.payload, b"{\"a\":1}");
        assert_eq!(d.skipped as usize, n);
    }

    #[test]
    fn rejects_impossible_lengths() {
        // len 4 (< 5) and len 70000 (> 65541) are not frames.
        let mut wire = Vec::new();
        wire.extend_from_slice(&4u32.to_le_bytes());
        wire.extend_from_slice(&[1, 0, 0, 0, 0]);
        wire.extend_from_slice(&70000u32.to_le_bytes());
        wire.extend_from_slice(&[1, 0, 0, 0, 0]);
        let mut d = Decoder::new();
        d.feed(&wire);
        assert!(d.next().is_none());
        assert!(d.skipped > 0);
    }
}
