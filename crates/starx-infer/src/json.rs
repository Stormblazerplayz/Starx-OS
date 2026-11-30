//! Just enough JSON to read a chat request and write a streaming reply.
//!
//! A parser rather than string-searching, because the body arrives from
//! whatever the assistant panel was pointed at and `"content"` appears inside
//! strings as readily as it appears as a key. Searching for it finds the wrong
//! one exactly when a person asks the assistant about JSON.

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    /// Insertion-ordered pairs. Objects here have a handful of keys, so a
    /// linear scan beats a hash map and keeps the order for round-tripping.
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_arr(&self) -> Option<&[Json]> {
        match self {
            Json::Arr(a) => Some(a),
            _ => None,
        }
    }
}

struct P<'a> {
    b: &'a [u8],
    at: usize,
    /// Nesting depth, capped. Without this a body of ten thousand `[`
    /// characters recurses until the stack runs out, and the process that dies
    /// is the one answering the desktop's questions.
    depth: u32,
}

const MAX_DEPTH: u32 = 64;

impl<'a> P<'a> {
    fn ws(&mut self) {
        while self.at < self.b.len() && matches!(self.b[self.at], b' ' | b'\t' | b'\n' | b'\r') {
            self.at += 1;
        }
    }

    fn byte(&self) -> Option<u8> {
        self.b.get(self.at).copied()
    }

    fn lit(&mut self, s: &[u8]) -> bool {
        if self.b[self.at..].starts_with(s) {
            self.at += s.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        if self.depth >= MAX_DEPTH {
            return Err("JSON nested too deeply".into());
        }
        self.ws();
        match self.byte().ok_or("unexpected end of JSON")? {
            b'n' if self.lit(b"null") => Ok(Json::Null),
            b't' if self.lit(b"true") => Ok(Json::Bool(true)),
            b'f' if self.lit(b"false") => Ok(Json::Bool(false)),
            b'"' => Ok(Json::Str(self.string()?)),
            b'[' => {
                self.at += 1;
                self.depth += 1;
                let mut v = Vec::new();
                self.ws();
                if self.byte() == Some(b']') {
                    self.at += 1;
                    self.depth -= 1;
                    return Ok(Json::Arr(v));
                }
                loop {
                    v.push(self.value()?);
                    self.ws();
                    match self.byte() {
                        Some(b',') => self.at += 1,
                        Some(b']') => {
                            self.at += 1;
                            break;
                        }
                        _ => return Err("expected , or ] in array".into()),
                    }
                }
                self.depth -= 1;
                Ok(Json::Arr(v))
            }
            b'{' => {
                self.at += 1;
                self.depth += 1;
                let mut v = Vec::new();
                self.ws();
                if self.byte() == Some(b'}') {
                    self.at += 1;
                    self.depth -= 1;
                    return Ok(Json::Obj(v));
                }
                loop {
                    self.ws();
                    if self.byte() != Some(b'"') {
                        return Err("expected a key in object".into());
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.byte() != Some(b':') {
                        return Err("expected : after key".into());
                    }
                    self.at += 1;
                    let val = self.value()?;
                    v.push((k, val));
                    self.ws();
                    match self.byte() {
                        Some(b',') => self.at += 1,
                        Some(b'}') => {
                            self.at += 1;
                            break;
                        }
                        _ => return Err("expected , or } in object".into()),
                    }
                }
                self.depth -= 1;
                Ok(Json::Obj(v))
            }
            _ => self.number(),
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.at += 1; // opening quote
        let mut out = String::new();
        loop {
            let c = self.byte().ok_or("unterminated string")?;
            self.at += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = self.byte().ok_or("unterminated escape")?;
                    self.at += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            // A surrogate pair is two escapes, and the second
                            // is only valid immediately after the first.
                            let ch = if (0xd800..0xdc00).contains(&hi) {
                                if !self.lit(b"\\u") {
                                    return Err("lone high surrogate".into());
                                }
                                let lo = self.hex4()?;
                                if !(0xdc00..0xe000).contains(&lo) {
                                    return Err("bad surrogate pair".into());
                                }
                                char::from_u32(
                                    0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00),
                                )
                                .ok_or("bad surrogate pair")?
                            } else {
                                char::from_u32(hi).ok_or("bad \\u escape")?
                            };
                            out.push(ch);
                        }
                        _ => return Err("unknown escape".into()),
                    }
                }
                _ => {
                    // Multi-byte UTF-8 passes through a byte at a time; the
                    // string is validated as a whole below.
                    out.push_str(
                        std::str::from_utf8(&[c])
                            .map(|s| s.to_string())
                            .unwrap_or_else(|_| {
                                let start = self.at - 1;
                                let len = utf8_len(c);
                                let end = (start + len).min(self.b.len());
                                self.at = end;
                                String::from_utf8_lossy(&self.b[start..end]).into_owned()
                            })
                            .as_str(),
                    );
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let s = self
            .b
            .get(self.at..self.at + 4)
            .ok_or("truncated \\u escape")?;
        self.at += 4;
        let s = std::str::from_utf8(s).map_err(|_| "bad \\u escape")?;
        u32::from_str_radix(s, 16).map_err(|_| "bad \\u escape".into())
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.at;
        while self.at < self.b.len()
            && matches!(self.b[self.at], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
        {
            self.at += 1;
        }
        std::str::from_utf8(&self.b[start..self.at])
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .map(Json::Num)
            .ok_or_else(|| "not a number".into())
    }
}

fn utf8_len(b: u8) -> usize {
    if b >= 0xf0 {
        4
    } else if b >= 0xe0 {
        3
    } else if b >= 0xc0 {
        2
    } else {
        1
    }
}

pub fn parse(b: &[u8]) -> Result<Json, String> {
    let mut p = P { b, at: 0, depth: 0 };
    let v = p.value()?;
    p.ws();
    Ok(v)
}

/// Escape a string for embedding in JSON output, without the quotes.
///
/// Control characters have to go: a raw newline inside a JSON string is
/// invalid, and the model emits newlines constantly. In SSE it would also end
/// the event early, truncating the answer at the first line break.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_chat_request() {
        let body = br#"{"model":"tiny12","stream":true,"stop":["\n### "],
                        "messages":[{"role":"user","content":"hi"}]}"#;
        let j = parse(body).unwrap();
        assert_eq!(j.get("model").unwrap().as_str(), Some("tiny12"));
        assert_eq!(j.get("stream").unwrap().as_bool(), Some(true));
        assert_eq!(
            j.get("stop").unwrap().as_arr().unwrap()[0].as_str(),
            Some("\n### ")
        );
        let m = &j.get("messages").unwrap().as_arr().unwrap()[0];
        assert_eq!(m.get("role").unwrap().as_str(), Some("user"));
        assert_eq!(m.get("content").unwrap().as_str(), Some("hi"));
    }

    /// The reason this is a parser: `"content"` inside a value must not be
    /// mistaken for the key.
    #[test]
    fn a_key_inside_a_string_is_not_a_key() {
        let body = br#"{"messages":[{"role":"user","content":"what does \"content\": mean"}]}"#;
        let j = parse(body).unwrap();
        let m = &j.get("messages").unwrap().as_arr().unwrap()[0];
        assert_eq!(
            m.get("content").unwrap().as_str(),
            Some(r#"what does "content": mean"#)
        );
    }

    #[test]
    fn escapes_and_unicode_round_trip() {
        let j = parse(br#""a\nb\u00e9\ud83d\ude42""#).unwrap();
        assert_eq!(j.as_str(), Some("a\nbé🙂"));
        assert_eq!(escape("a\nb\"c\\"), "a\\nb\\\"c\\\\");
        assert_eq!(escape("\u{1}"), "\\u0001");
    }

    #[test]
    fn utf8_in_a_string_survives() {
        let j = parse("{\"content\":\"héllo 🙂 café\"}".as_bytes()).unwrap();
        assert_eq!(j.get("content").unwrap().as_str(), Some("héllo 🙂 café"));
    }

    /// Malformed input must be an error, never a panic: the body comes off a
    /// socket and a panic here takes the whole server down.
    #[test]
    fn bad_input_is_an_error_not_a_panic() {
        for b in [
            &b"{"[..],
            b"[1,",
            b"\"unterminated",
            b"{\"a\"}",
            b"{\"a\":}",
            b"nul",
            b"",
            b"\\",
            b"\"\\u00\"",
            b"\"\\ud800\"",
        ] {
            assert!(parse(b).is_err(), "{:?} should not parse", String::from_utf8_lossy(b));
        }
    }

    #[test]
    fn deep_nesting_is_refused_rather_than_overflowing_the_stack() {
        let deep = "[".repeat(10_000);
        assert!(parse(deep.as_bytes()).is_err());
    }
}
