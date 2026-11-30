//! The little JSON the pool writes. There is no parser here: nothing in this
//! crate reads JSON, and the one caller that needs it back (the agent) already
//! has one.

#[derive(Clone, Debug, PartialEq)]
pub enum J {
    Null,
    Bool(bool),
    Int(i64),
    Num(f64),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    pub fn obj() -> J {
        J::Obj(Vec::new())
    }

    pub fn with(mut self, key: &str, v: impl Into<J>) -> J {
        if let J::Obj(o) = &mut self {
            o.push((key.to_string(), v.into()));
        }
        self
    }

    pub fn render(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, None, 0);
        s
    }

    /// Two-space indent, for people. The same document as `render`.
    pub fn pretty(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, Some(2), 0);
        s.push('\n');
        s
    }

    fn write(&self, out: &mut String, indent: Option<usize>, depth: usize) {
        let nl = |out: &mut String, d: usize| {
            if let Some(w) = indent {
                out.push('\n');
                for _ in 0..w * d {
                    out.push(' ');
                }
            }
        };
        match self {
            J::Null => out.push_str("null"),
            J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            J::Int(i) => out.push_str(&i.to_string()),
            J::Num(f) => {
                if f.is_finite() {
                    // One decimal place of precision is enough for a ratio and
                    // keeps the text short and stable.
                    let t = format!("{f:.3}");
                    let t = t.trim_end_matches('0').trim_end_matches('.');
                    out.push_str(if t.is_empty() || t == "-" { "0" } else { t });
                } else {
                    out.push_str("null");
                }
            }
            J::Str(s) => write_str(s, out),
            J::Arr(a) => {
                if a.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    nl(out, depth + 1);
                    v.write(out, indent, depth + 1);
                }
                nl(out, depth);
                out.push(']');
            }
            J::Obj(o) => {
                if o.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    nl(out, depth + 1);
                    write_str(k, out);
                    out.push(':');
                    if indent.is_some() {
                        out.push(' ');
                    }
                    v.write(out, indent, depth + 1);
                }
                nl(out, depth);
                out.push('}');
            }
        }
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
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

impl From<&str> for J {
    fn from(s: &str) -> J {
        J::Str(s.to_string())
    }
}
impl From<String> for J {
    fn from(s: String) -> J {
        J::Str(s)
    }
}
impl From<bool> for J {
    fn from(b: bool) -> J {
        J::Bool(b)
    }
}
impl From<i64> for J {
    fn from(i: i64) -> J {
        J::Int(i)
    }
}
impl From<u64> for J {
    fn from(u: u64) -> J {
        J::Int(i64::try_from(u).unwrap_or(i64::MAX))
    }
}
impl From<u32> for J {
    fn from(u: u32) -> J {
        J::Int(u as i64)
    }
}
impl From<usize> for J {
    fn from(u: usize) -> J {
        J::Int(i64::try_from(u).unwrap_or(i64::MAX))
    }
}
impl From<f64> for J {
    fn from(f: f64) -> J {
        J::Num(f)
    }
}
impl From<Vec<J>> for J {
    fn from(v: Vec<J>) -> J {
        J::Arr(v)
    }
}
impl<T: Into<J>> From<Option<T>> for J {
    fn from(o: Option<T>) -> J {
        match o {
            Some(v) => v.into(),
            None => J::Null,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_compact_and_pretty_to_the_same_document() {
        let j = J::obj()
            .with("a", 1u64)
            .with("b", "x\"y\n")
            .with("c", J::Arr(vec![J::Null, true.into(), 2.5f64.into()]))
            .with("d", J::obj())
            .with("e", None::<u64>);
        assert_eq!(j.render(), r#"{"a":1,"b":"x\"y\n","c":[null,true,2.5],"d":{},"e":null}"#);
        let p = j.pretty();
        assert!(p.starts_with("{\n  \"a\": 1,\n"), "{p}");
        let squash: String = p.chars().filter(|c| !c.is_whitespace()).collect();
        let flat: String = j.render().chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(squash, flat);
    }

    #[test]
    fn control_characters_and_non_finite_numbers_stay_valid() {
        assert_eq!(J::from("\u{1}").render(), "\"\\u0001\"");
        assert_eq!(J::from(f64::NAN).render(), "null");
        assert_eq!(J::from(3.0f64).render(), "3");
        assert_eq!(J::from(u64::MAX).render(), i64::MAX.to_string());
    }
}
