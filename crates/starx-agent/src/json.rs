//! A small, strict JSON value type with a parser and a serializer.
//!
//! Written here because the agent builds offline with no outside crates. It is
//! RFC 8259 JSON: objects keep their key order (replies read better that way),
//! numbers are f64, strings are UTF-8 with full `\u` escape support including
//! surrogate pairs. The parser never panics on bad input and limits nesting
//! depth, because every byte it sees comes from outside the agent.

use std::fmt::Write as _;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

const MAX_DEPTH: usize = 128;

impl Json {
    pub fn obj() -> Json {
        Json::Obj(Vec::new())
    }

    /// Builder: add or replace a key on an object (no-op on anything else).
    pub fn with(mut self, key: &str, v: impl Into<Json>) -> Json {
        self.set(key, v);
        self
    }

    pub fn set(&mut self, key: &str, v: impl Into<Json>) {
        if let Json::Obj(items) = self {
            let v = v.into();
            if let Some(slot) = items.iter_mut().find(|(k, _)| k == key) {
                slot.1 = v;
            } else {
                items.push((key.to_string(), v));
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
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

    pub fn as_arr(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Arr(a) => Some(a),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }

    /// A string argument; `None` when absent or not a string.
    pub fn str_arg(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|v| v.as_str())
    }

    /// A numeric argument. Numeric strings ("5") are accepted too, because a
    /// model writing a tool call does that often enough to be worth forgiving.
    pub fn num_arg(&self, key: &str) -> Option<f64> {
        match self.get(key)? {
            Json::Num(n) if n.is_finite() => Some(*n),
            Json::Str(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
            _ => None,
        }
    }

    /// A boolean argument; accepts true/false, 1/0 and "true"/"false".
    pub fn bool_arg(&self, key: &str) -> Option<bool> {
        match self.get(key)? {
            Json::Bool(b) => Some(*b),
            Json::Num(n) => Some(*n != 0.0),
            Json::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" => Some(true),
                "false" | "no" | "0" | "" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn to_string(&self) -> String {
        let mut out = String::new();
        write_value(self, &mut out);
        out
    }

    pub fn parse(text: &str) -> Result<Json, String> {
        let mut p = Parser { s: text.as_bytes(), i: 0, depth: 0 };
        p.ws();
        let v = p.value()?;
        p.ws();
        if p.i != p.s.len() {
            return Err(format!("unexpected data after the JSON value at byte {}", p.i));
        }
        Ok(v)
    }

    pub fn parse_bytes(bytes: &[u8]) -> Result<Json, String> {
        match std::str::from_utf8(bytes) {
            Ok(s) => Json::parse(s),
            Err(e) => Err(format!("not UTF-8 ({e})")),
        }
    }
}

impl From<&str> for Json {
    fn from(s: &str) -> Json {
        Json::Str(s.to_string())
    }
}
impl From<String> for Json {
    fn from(s: String) -> Json {
        Json::Str(s)
    }
}
impl From<&String> for Json {
    fn from(s: &String) -> Json {
        Json::Str(s.clone())
    }
}
impl From<bool> for Json {
    fn from(b: bool) -> Json {
        Json::Bool(b)
    }
}
impl From<f64> for Json {
    fn from(n: f64) -> Json {
        Json::Num(n)
    }
}
impl From<i64> for Json {
    fn from(n: i64) -> Json {
        Json::Num(n as f64)
    }
}
impl From<u64> for Json {
    fn from(n: u64) -> Json {
        Json::Num(n as f64)
    }
}
impl From<i32> for Json {
    fn from(n: i32) -> Json {
        Json::Num(n as f64)
    }
}
impl From<u32> for Json {
    fn from(n: u32) -> Json {
        Json::Num(n as f64)
    }
}
impl From<usize> for Json {
    fn from(n: usize) -> Json {
        Json::Num(n as f64)
    }
}
impl From<Vec<Json>> for Json {
    fn from(v: Vec<Json>) -> Json {
        Json::Arr(v)
    }
}
impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(v: Option<T>) -> Json {
        match v {
            Some(v) => v.into(),
            None => Json::Null,
        }
    }
}

// ---------------------------------------------------------------- serializer

fn write_value(v: &Json, out: &mut String) {
    match v {
        Json::Null => out.push_str("null"),
        Json::Bool(true) => out.push_str("true"),
        Json::Bool(false) => out.push_str("false"),
        Json::Num(n) => write_num(*n, out),
        Json::Str(s) => write_str(s, out),
        Json::Arr(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(x, out);
            }
            out.push(']');
        }
        Json::Obj(items) => {
            out.push('{');
            for (i, (k, x)) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_str(k, out);
                out.push(':');
                write_value(x, out);
            }
            out.push('}');
        }
    }
}

fn write_num(n: f64, out: &mut String) {
    if !n.is_finite() {
        // JSON has no NaN/Infinity; null is the conventional stand-in.
        out.push_str("null");
    } else if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        let _ = write!(out, "{}", n as i64);
    } else {
        // Rust's shortest round-trip formatting; never uses exponent forms
        // that JSON rejects.
        let _ = write!(out, "{}", n);
    }
}

pub fn write_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || c == '\u{7f}' || c == '\u{2028}' || c == '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// How many bytes `s` takes once written as a JSON string (quotes included).
pub fn str_json_len(s: &str) -> usize {
    let mut n = 2;
    for c in s.chars() {
        n += match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
            c if (c as u32) < 0x20 || c == '\u{7f}' || c == '\u{2028}' || c == '\u{2029}' => 6,
            c => c.len_utf8(),
        };
    }
    n
}

// ---------------------------------------------------------------- parser

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn err<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("{what} at byte {}", self.i))
    }

    fn value(&mut self) -> Result<Json, String> {
        if self.i >= self.s.len() {
            return self.err("unexpected end of JSON");
        }
        match self.s[self.i] {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(Json::Str(self.string()?)),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'n' => self.literal("null", Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => self.err("unexpected character"),
        }
    }

    fn literal(&mut self, word: &str, v: Json) -> Result<Json, String> {
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(v)
        } else {
            self.err("bad literal")
        }
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.err("JSON nested too deeply");
        }
        Ok(())
    }

    fn object(&mut self) -> Result<Json, String> {
        self.enter()?;
        self.i += 1; // {
        let mut items: Vec<(String, Json)> = Vec::new();
        self.ws();
        if self.i < self.s.len() && self.s[self.i] == b'}' {
            self.i += 1;
            self.depth -= 1;
            return Ok(Json::Obj(items));
        }
        loop {
            self.ws();
            if self.i >= self.s.len() || self.s[self.i] != b'"' {
                return self.err("expected a key string");
            }
            let k = self.string()?;
            self.ws();
            if self.i >= self.s.len() || self.s[self.i] != b':' {
                return self.err("expected ':'");
            }
            self.i += 1;
            self.ws();
            let v = self.value()?;
            // Duplicate keys: the last one wins, as in most parsers.
            if let Some(slot) = items.iter_mut().find(|(kk, _)| *kk == k) {
                slot.1 = v;
            } else {
                items.push((k, v));
            }
            self.ws();
            if self.i >= self.s.len() {
                return self.err("unterminated object");
            }
            match self.s[self.i] {
                b',' => self.i += 1,
                b'}' => {
                    self.i += 1;
                    break;
                }
                _ => return self.err("expected ',' or '}'"),
            }
        }
        self.depth -= 1;
        Ok(Json::Obj(items))
    }

    fn array(&mut self) -> Result<Json, String> {
        self.enter()?;
        self.i += 1; // [
        let mut items = Vec::new();
        self.ws();
        if self.i < self.s.len() && self.s[self.i] == b']' {
            self.i += 1;
            self.depth -= 1;
            return Ok(Json::Arr(items));
        }
        loop {
            self.ws();
            items.push(self.value()?);
            self.ws();
            if self.i >= self.s.len() {
                return self.err("unterminated array");
            }
            match self.s[self.i] {
                b',' => self.i += 1,
                b']' => {
                    self.i += 1;
                    break;
                }
                _ => return self.err("expected ',' or ']'"),
            }
        }
        self.depth -= 1;
        Ok(Json::Arr(items))
    }

    fn hex4(&mut self) -> Result<u32, String> {
        if self.i + 4 > self.s.len() {
            return self.err("short \\u escape");
        }
        let mut v = 0u32;
        for k in 0..4 {
            let c = self.s[self.i + k];
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return self.err("bad hex digit in \\u escape"),
            };
            v = v * 16 + d as u32;
        }
        self.i += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, String> {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            // Copy the run of plain bytes in one go.
            let start = self.i;
            while self.i < self.s.len() {
                let c = self.s[self.i];
                if c == b'"' || c == b'\\' || c < 0x20 {
                    break;
                }
                self.i += 1;
            }
            if self.i > start {
                // The input is a &str, so any run that stops at an ASCII byte
                // is valid UTF-8 on its own.
                match std::str::from_utf8(&self.s[start..self.i]) {
                    Ok(t) => out.push_str(t),
                    Err(_) => return self.err("invalid UTF-8 in string"),
                }
            }
            if self.i >= self.s.len() {
                return self.err("unterminated string");
            }
            let c = self.s[self.i];
            if c == b'"' {
                self.i += 1;
                return Ok(out);
            }
            if c < 0x20 {
                return self.err("raw control character in string");
            }
            // Backslash escape.
            self.i += 1;
            if self.i >= self.s.len() {
                return self.err("unterminated escape");
            }
            let e = self.s[self.i];
            self.i += 1;
            match e {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{08}'),
                b'f' => out.push('\u{0c}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let hi = self.hex4()?;
                    let cp = if (0xD800..0xDC00).contains(&hi) {
                        // A high surrogate must be followed by \uDC00-\uDFFF.
                        if self.i + 6 <= self.s.len()
                            && self.s[self.i] == b'\\'
                            && self.s[self.i + 1] == b'u'
                        {
                            self.i += 2;
                            let lo = self.hex4()?;
                            if !(0xDC00..0xE000).contains(&lo) {
                                return self.err("bad low surrogate");
                            }
                            0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                        } else {
                            // Lone surrogate: replace rather than reject, the
                            // way browsers' JSON.stringify output sometimes has.
                            0xFFFD
                        }
                    } else if (0xDC00..0xE000).contains(&hi) {
                        0xFFFD
                    } else {
                        hi
                    };
                    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                }
                _ => return self.err("unknown escape"),
            }
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.i;
        if self.s[self.i] == b'-' {
            self.i += 1;
        }
        let digits = |p: &mut Parser| {
            let s = p.i;
            while p.i < p.s.len() && p.s[p.i].is_ascii_digit() {
                p.i += 1;
            }
            p.i - s
        };
        if self.i < self.s.len() && self.s[self.i] == b'0' {
            self.i += 1;
        } else if digits(self) == 0 {
            return self.err("bad number");
        }
        if self.i < self.s.len() && self.s[self.i] == b'.' {
            self.i += 1;
            if digits(self) == 0 {
                return self.err("bad number fraction");
            }
        }
        if self.i < self.s.len() && (self.s[self.i] == b'e' || self.s[self.i] == b'E') {
            self.i += 1;
            if self.i < self.s.len() && (self.s[self.i] == b'+' || self.s[self.i] == b'-') {
                self.i += 1;
            }
            if digits(self) == 0 {
                return self.err("bad number exponent");
            }
        }
        let text = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("x");
        match text.parse::<f64>() {
            Ok(n) => Ok(Json::Num(n)),
            Err(_) => self.err("bad number"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_ordinary_values() {
        let cases = [
            r#"{"id":7,"op":"exec","cmd":"echo hi","timeout_s":2.5}"#,
            r#"[1,-2,3.25,true,false,null,"x",[],{}]"#,
            r#"{"a":{"b":{"c":[1,{"d":"e"}]}}}"#,
            r#""\"\\\n\r\t\b\f""#,
            r#"-0.000123"#,
        ];
        for c in cases {
            let v = Json::parse(c).unwrap();
            let again = Json::parse(&v.to_string()).unwrap();
            assert_eq!(v, again, "{c}");
        }
    }

    #[test]
    fn integers_print_without_a_fraction() {
        assert_eq!(Json::Num(7.0).to_string(), "7");
        assert_eq!(Json::Num(-12.0).to_string(), "-12");
        assert_eq!(Json::Num(2.5).to_string(), "2.5");
        assert_eq!(Json::Num(f64::NAN).to_string(), "null");
        assert_eq!(Json::Num(1e300).to_string().parse::<f64>().unwrap(), 1e300);
    }

    #[test]
    fn unicode_escapes_and_surrogates() {
        let v = Json::parse(r#""caf\u00e9 \ud83d\ude00 \u4e2d""#).unwrap();
        assert_eq!(v.as_str().unwrap(), "café 😀 中");
        // Lone surrogates do not fail the whole message.
        let v = Json::parse(r#""a\ud800b""#).unwrap();
        assert_eq!(v.as_str().unwrap(), "a\u{FFFD}b");
        // Raw UTF-8 passes straight through.
        let v = Json::parse("\"ünï😀\"").unwrap();
        assert_eq!(v.as_str().unwrap(), "ünï😀");
    }

    #[test]
    fn control_characters_are_escaped_on_output() {
        let s = Json::Str("a\u{1}b\u{7f}c\u{2028}".into()).to_string();
        assert_eq!(s, "\"a\\u0001b\\u007fc\\u2028\"");
        assert_eq!(str_json_len("a\u{1}b\u{7f}c\u{2028}"), s.len());
        assert_eq!(str_json_len("é\"\n"), "\"é\\\"\\n\"".len());
    }

    #[test]
    fn rejects_bad_input_without_panicking() {
        let bad = [
            "", " ", "{", "}", "[1,", "[1 2]", "{\"a\" 1}", "{\"a\":}", "{a:1}", "\"abc",
            "\"\\x\"", "\"\\u12\"", "01", "1.", "1e", "-", "tru", "nul", "[1]x", "\"a\nb\"",
            "{\"a\":1,}", "[,]", "\u{0}",
        ];
        for b in bad {
            assert!(Json::parse(b).is_err(), "accepted {b:?}");
        }
        // Deep nesting is refused, not a stack overflow.
        let deep = "[".repeat(100_000);
        assert!(Json::parse(&deep).is_err());
        let deep_ok = format!("{}{}", "[".repeat(100), "]".repeat(100));
        assert!(Json::parse(&deep_ok).is_ok());
    }

    #[test]
    fn fuzz_never_panics() {
        // A cheap deterministic fuzz: mutate valid documents byte by byte.
        let seed = br#"{"id":1,"op":"x","a":[1,2.5e3,"\u00e9\ud83d\ude00",{"b":null}],"t":true}"#;
        let mut rng = 0x1234_5678_u64;
        for _ in 0..20000 {
            let mut doc = seed.to_vec();
            for _ in 0..3 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let pos = (rng as usize) % doc.len();
                doc[pos] = (rng >> 32) as u8;
            }
            let _ = Json::parse_bytes(&doc);
        }
    }

    #[test]
    fn argument_helpers_forgive_common_model_mistakes() {
        let v = Json::parse(r#"{"n":"5","b":"true","c":1,"s":"x","f":3.5}"#).unwrap();
        assert_eq!(v.num_arg("n"), Some(5.0));
        assert_eq!(v.bool_arg("b"), Some(true));
        assert_eq!(v.bool_arg("c"), Some(true));
        assert_eq!(v.str_arg("s"), Some("x"));
        assert_eq!(v.num_arg("f"), Some(3.5));
        assert_eq!(v.num_arg("missing"), None);
        assert_eq!(v.str_arg("n"), Some("5"));
    }

    #[test]
    fn builder_keeps_order_and_replaces() {
        let v = Json::obj().with("id", 1).with("ok", true).with("id", 2);
        assert_eq!(v.to_string(), r#"{"id":2,"ok":true}"#);
    }
}
