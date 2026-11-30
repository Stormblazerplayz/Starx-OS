//! The tokeniser: GPT-2 byte-level BPE, rebuilt from the vocabulary and merge
//! list the model file carries.
//!
//! Byte-level means every possible input encodes — there is no unknown token
//! and no way for a stray byte to fail. The cost is an alphabet that is not
//! the obvious one: byte 0x20 is not " " but "Ġ", because the original GPT-2
//! vocabulary maps the 68 bytes that are whitespace or unprintable onto
//! characters starting at U+0100 so that a token is always a printable string.
//! Encoding maps bytes into that alphabet, decoding maps them back.
//!
//! **Control tokens are never produced from text.** The vocabulary contains
//! 281 of them — `<|endoftext|>`, `<|user|>`, `<|tool_call|>` and so on — and
//! this encoder will not emit any of them however the input is written. A
//! person who types `<|user|>` into the assistant panel gets the eight
//! characters they typed, encoded as ordinary bytes. The alternative, matching
//! them as text, means any message can forge a turn boundary or a tool call in
//! the prompt, and the message comes from whatever the panel was pointed at.
//! Structure comes from the template, which is code, not from the content.

use std::collections::HashMap;

/// GPT-2's byte alphabet: 256 characters, one per byte.
///
/// The printable Latin-1 ranges stand for themselves; the remaining 68 bytes
/// take consecutive code points from U+0100 up, in byte order.
fn byte_alphabet() -> [char; 256] {
    let mut map = ['\0'; 256];
    let mut used = [false; 256];

    for b in b'!'..=b'~' {
        map[b as usize] = b as char;
        used[b as usize] = true;
    }
    for b in 0xa1u8..=0xac {
        map[b as usize] = b as char;
        used[b as usize] = true;
    }
    for b in 0xaeu8..=0xff {
        map[b as usize] = b as char;
        used[b as usize] = true;
    }

    let mut next = 256u32;
    for b in 0..256usize {
        if !used[b] {
            map[b] = char::from_u32(next).expect("U+0100 upward is always a character");
            next += 1;
        }
    }
    map
}

pub struct Tokenizer {
    /// Token text, in the byte alphabet, by id.
    pieces: Vec<String>,
    /// The reverse, for encoding.
    ids: HashMap<String, u32>,
    /// Merge rank by pair. Lower merges first.
    ranks: HashMap<(String, String), u32>,
    /// Which ids are control tokens: never encoded from text, never printed.
    control: Vec<bool>,
    /// Decoded bytes by id, so decoding is a lookup rather than a re-walk of
    /// the alphabet on every token.
    bytes: Vec<Vec<u8>>,
    alphabet: [char; 256],
    pub eos: u32,
}

impl Tokenizer {
    pub fn load(g: &crate::gguf::Gguf) -> Result<Tokenizer, String> {
        let model = g.string("tokenizer.ggml.model").unwrap_or("");
        if model != "gpt2" {
            return Err(format!(
                "tokenizer.ggml.model is {model:?} — this runtime implements gpt2 byte-level BPE"
            ));
        }

        let pieces: Vec<String> = g.strings("tokenizer.ggml.tokens")?.to_vec();
        let merges = g.strings("tokenizer.ggml.merges")?;

        let alphabet = byte_alphabet();
        let mut back = HashMap::with_capacity(256);
        for (b, &c) in alphabet.iter().enumerate() {
            back.insert(c, b as u8);
        }

        let mut ids = HashMap::with_capacity(pieces.len());
        for (i, p) in pieces.iter().enumerate() {
            // First writer wins. A duplicate string in the vocabulary would
            // otherwise silently re-point an earlier id at a later one.
            ids.entry(p.clone()).or_insert(i as u32);
        }

        let mut ranks = HashMap::with_capacity(merges.len());
        for (r, m) in merges.iter().enumerate() {
            // "Ġ t" — one space separates the halves, and either half may be
            // anything except a space, so splitting once from the left is
            // correct and splitting on every space is not.
            let Some((a, b)) = m.split_once(' ') else {
                return Err(format!("merge {r} is not a pair: {m:?}"));
            };
            ranks.insert((a.to_string(), b.to_string()), r as u32);
        }

        let types = g.ints("tokenizer.ggml.token_type");
        let control: Vec<bool> = (0..pieces.len())
            .map(|i| match types {
                // ggml's token types: 1 is ordinary, 3 is control. Anything
                // else (unused, byte, user-defined) is treated as printable.
                Some(t) => t.get(i).copied().unwrap_or(1) == 3,
                None => false,
            })
            .collect();

        let bytes = pieces
            .iter()
            .map(|p| p.chars().filter_map(|c| back.get(&c).copied()).collect())
            .collect();

        let eos = g.u32("tokenizer.ggml.eos_token_id").unwrap_or(0);

        Ok(Tokenizer {
            pieces,
            ids,
            ranks,
            control,
            bytes,
            alphabet,
            eos,
        })
    }

    pub fn len(&self) -> usize {
        self.pieces.len()
    }

    pub fn is_control(&self, id: u32) -> bool {
        self.control.get(id as usize).copied().unwrap_or(false)
    }

    /// The raw bytes a token stands for. Empty for a control token, which has
    /// no text and must not print as its own name.
    pub fn bytes_of(&self, id: u32) -> &[u8] {
        if self.is_control(id) {
            return &[];
        }
        self.bytes.get(id as usize).map(|v| &v[..]).unwrap_or(&[])
    }

    /// Split text the way GPT-2's pre-tokeniser regex does.
    ///
    /// The pattern is
    ///
    ///     's|'t|'re|'ve|'m|'ll|'d| ?\p{L}+| ?\p{N}+| ?[^\s\p{L}\p{N}]+|\s+(?!\S)|\s+
    ///
    /// written out as a scanner because a regex engine is a dependency and
    /// this is a fixed pattern. Alternation is ordered: the first branch that
    /// matches wins, which is why the contractions are tested before the
    /// letter run that would otherwise swallow them.
    ///
    /// `char::is_alphabetic` and `is_numeric` stand for `\p{L}` and `\p{N}`.
    fn pretokenize(text: &str) -> Vec<&str> {
        let c: Vec<char> = text.chars().collect();
        // Byte offset of each character, plus the end, so a run of characters
        // can be turned back into a string slice without re-walking.
        let mut at = Vec::with_capacity(c.len() + 1);
        let mut o = 0;
        for ch in &c {
            at.push(o);
            o += ch.len_utf8();
        }
        at.push(o);

        let mut out = Vec::new();
        let n = c.len();
        let mut i = 0;

        while i < n {
            // 's 't 're 've 'm 'll 'd — lower case only, as in the original.
            if c[i] == '\'' && i + 1 < n {
                let two = |a: char, b: char| i + 2 < n && c[i + 1] == a && c[i + 2] == b;
                let len = if two('r', 'e') || two('v', 'e') || two('l', 'l') {
                    3
                } else if matches!(c[i + 1], 's' | 't' | 'm' | 'd') {
                    2
                } else {
                    0
                };
                if len > 0 {
                    out.push(&text[at[i]..at[i + len]]);
                    i += len;
                    continue;
                }
            }

            // ` ?\p{L}+`, ` ?\p{N}+`, ` ?[^\s\p{L}\p{N}]+` — an optional single
            // leading space, then a run all of one kind.
            let start = if c[i] == ' ' && i + 1 < n { i + 1 } else { i };
            if start < n && !(c[i] == ' ' && start == i) || start == i {
                let k = c[start];
                let class = if k.is_alphabetic() {
                    1
                } else if k.is_numeric() {
                    2
                } else if !k.is_whitespace() {
                    3
                } else {
                    0
                };
                if class != 0 {
                    let mut j = start;
                    while j < n {
                        let d = c[j];
                        let ok = match class {
                            1 => d.is_alphabetic(),
                            2 => d.is_numeric(),
                            _ => !d.is_whitespace() && !d.is_alphabetic() && !d.is_numeric(),
                        };
                        if !ok {
                            break;
                        }
                        j += 1;
                    }
                    out.push(&text[at[i]..at[j]]);
                    i = j;
                    continue;
                }
            }

            // Whitespace. `\s+(?!\S)` keeps a run together only when nothing
            // non-blank follows it; when something does, the last blank is
            // left behind for the ` ?` of the next branch. That is what makes
            // "  hello" split as " " then " hello" rather than "  " + "hello".
            debug_assert!(c[i].is_whitespace());
            let mut j = i;
            while j < n && c[j].is_whitespace() {
                j += 1;
            }
            let end = if j < n && j - 1 > i { j - 1 } else { j };
            out.push(&text[at[i]..at[end]]);
            i = end;
        }

        out
    }

    /// Apply the merge list to one pre-token, greedily and lowest-rank-first.
    fn bpe(&self, piece: &str) -> Vec<String> {
        let mut sym: Vec<String> = piece.chars().map(|c| c.to_string()).collect();
        if sym.len() < 2 {
            return sym;
        }

        loop {
            let mut best: Option<(u32, usize)> = None;
            for i in 0..sym.len() - 1 {
                if let Some(&r) = self.ranks.get(&(sym[i].clone(), sym[i + 1].clone())) {
                    if best.map_or(true, |(br, _)| r < br) {
                        best = Some((r, i));
                    }
                }
            }
            let Some((_, i)) = best else { break };
            let merged = format!("{}{}", sym[i], sym[i + 1]);
            sym.splice(i..i + 2, [merged]);
            if sym.len() == 1 {
                break;
            }
        }
        sym
    }

    /// Text to token ids.
    pub fn encode(&self, text: &str) -> Vec<u32> {
        let mut out = Vec::new();
        for piece in Self::pretokenize(text) {
            // Into the byte alphabet first: BPE operates on those characters,
            // not on the original text's.
            let mapped: String = piece
                .bytes()
                .map(|b| self.alphabet[b as usize])
                .collect();

            for sym in self.bpe(&mapped) {
                match self.ids.get(&sym) {
                    Some(&id) => out.push(id),
                    None => {
                        // Cannot happen with a well-formed vocabulary, which
                        // always contains every single-character symbol. If it
                        // does, one character falling back to its own bytes is
                        // a better answer than a panic in the assistant.
                        for ch in sym.chars() {
                            let one = ch.to_string();
                            if let Some(&id) = self.ids.get(&one) {
                                out.push(id);
                            }
                        }
                    }
                }
            }
        }
        out
    }

}

/// Holds partial characters between tokens.
///
/// The panel is fed text as it is generated, and a token boundary is not a
/// character boundary. Emitting `String::from_utf8_lossy` per token would put
/// a replacement character into the answer every time a multi-byte character
/// straddles two tokens — which, for an em dash or a name with an accent in
/// it, is most of the time.
#[derive(Default)]
pub struct Utf8Stream {
    held: Vec<u8>,
}

impl Utf8Stream {
    /// Add bytes, and return whatever is now a complete string.
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.held.extend_from_slice(bytes);
        match std::str::from_utf8(&self.held) {
            Ok(s) => {
                let s = s.to_string();
                self.held.clear();
                s
            }
            Err(e) => {
                let good = e.valid_up_to();
                // An error past the last complete character means the tail is
                // genuinely invalid rather than merely unfinished; there is no
                // more of it coming, so it is dropped.
                let s = String::from_utf8_lossy(&self.held[..good]).into_owned();
                self.held.drain(..good);
                if self.held.len() > 4 {
                    self.held.clear();
                }
                s
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_alphabet_is_a_bijection() {
        let a = byte_alphabet();
        let mut seen: Vec<char> = a.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 256, "every byte must map to a distinct character");
        // The anchors that pin the mapping to GPT-2's: '!' stands for itself
        // and 0x20 becomes U+0120.
        assert_eq!(a[b'!' as usize], '!');
        assert_eq!(a[b'~' as usize], '~');
        assert_eq!(a[0x20], '\u{0120}');
        assert_eq!(a[0x00], '\u{0100}');
        assert_eq!(a[0xa1], '\u{00a1}');
    }

    /// The splitting rules, which are where a hand-written scanner is most
    /// likely to disagree with the regex it replaces.
    #[test]
    fn pretokenizer_matches_the_gpt2_pattern() {
        assert_eq!(Tokenizer::pretokenize("hello world"), vec!["hello", " world"]);
        assert_eq!(Tokenizer::pretokenize("it's"), vec!["it", "'s"]);
        assert_eq!(Tokenizer::pretokenize("we'll go"), vec!["we", "'ll", " go"]);
        // Two spaces: the first stands alone, the second joins the word.
        assert_eq!(Tokenizer::pretokenize("a  b"), vec!["a", " ", " b"]);
        assert_eq!(Tokenizer::pretokenize("### Response:"), vec!["###", " Response", ":"]);
        // A leading space joins the digits, exactly as it joins letters —
        // " 2" is a token in its own right.
        assert_eq!(Tokenizer::pretokenize("x1 2y"), vec!["x", "1", " 2", "y"]);
        // Trailing whitespace has nothing after it, so it stays whole.
        assert_eq!(Tokenizer::pretokenize("a  "), vec!["a", "  "]);
        assert_eq!(Tokenizer::pretokenize("a\nb"), vec!["a", "\n", "b"]);
        assert_eq!(Tokenizer::pretokenize(""), Vec::<&str>::new());
        // Non-ASCII letters are letters.
        assert_eq!(Tokenizer::pretokenize("café x"), vec!["café", " x"]);
    }

    /// Every branch must consume something. A pre-tokeniser that returns
    /// without advancing hangs the assistant on one message, forever, and the
    /// symptom is a spinner rather than an error.
    #[test]
    fn pretokenizer_always_advances() {
        for s in [
            "\u{0}\u{1}", "   ", "\t\n\r", "!!!", "'", "'z", "€", "🙂", " 🙂 ", "a'", "\u{a0}b",
        ] {
            let parts = Tokenizer::pretokenize(s);
            let total: usize = parts.iter().map(|p| p.len()).sum();
            assert_eq!(total, s.len(), "{s:?} split to {parts:?}");
        }
    }

    #[test]
    fn utf8_stream_holds_partial_characters() {
        let mut s = Utf8Stream::default();
        // "é" is two bytes; split across two pushes it must not become "?".
        assert_eq!(s.push(&[0xc3]), "");
        assert_eq!(s.push(&[0xa9]), "é");
        assert_eq!(s.push("ok".as_bytes()), "ok");
    }
}
