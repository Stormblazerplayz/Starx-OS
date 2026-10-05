//! A Marionette client: Firefox's own remote-control protocol, which is what
//! `firefox --marionette` serves on 127.0.0.1:2828.
//!
//! Wire format: every message is `<decimal byte length>:<JSON>`. On connect
//! the server sends a hello object (`{"applicationType":"gecko",
//! "marionetteProtocol":3}`). Commands are `[0, id, "Command:Name", params]`,
//! answers `[1, id, error-or-null, result-or-null]`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use crate::json::Json;

/// The W3C WebDriver key for element references.
pub const ELEMENT_KEY: &str = "element-6066-11e4-a52e-4f735466cecf";

#[derive(Debug, Clone)]
pub struct MnError {
    /// The WebDriver error code ("no such element", "timeout", ...), or
    /// "connection" when the socket itself failed.
    pub error: String,
    pub message: String,
}

impl MnError {
    pub fn conn(m: impl Into<String>) -> MnError {
        MnError { error: "connection".into(), message: m.into() }
    }
    pub fn is_conn(&self) -> bool {
        self.error == "connection"
    }
}

impl std::fmt::Display for MnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "{}", self.error)
        } else {
            write!(f, "{}: {}", self.error, self.message)
        }
    }
}

pub struct Marionette {
    stream: TcpStream,
    next_id: u64,
    pub protocol: u64,
}

const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// Read one `len:json` message.
pub fn read_message<R: Read>(r: &mut R) -> Result<Vec<u8>, MnError> {
    let mut len: usize = 0;
    let mut digits = 0;
    let mut b = [0u8; 1];
    loop {
        r.read_exact(&mut b).map_err(|e| MnError::conn(format!("read: {e}")))?;
        match b[0] {
            b'0'..=b'9' => {
                len = len.saturating_mul(10).saturating_add((b[0] - b'0') as usize);
                digits += 1;
                if digits > 10 {
                    return Err(MnError::conn("bad message length"));
                }
            }
            b':' if digits > 0 => break,
            _ => return Err(MnError::conn(format!("bad byte {:#x} in message length", b[0]))),
        }
    }
    if len > MAX_MESSAGE {
        return Err(MnError::conn(format!("message of {len} bytes is too big")));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).map_err(|e| MnError::conn(format!("read: {e}")))?;
    Ok(body)
}

pub fn write_message<W: Write>(w: &mut W, body: &[u8]) -> std::io::Result<()> {
    let mut out = format!("{}:", body.len()).into_bytes();
    out.extend_from_slice(body);
    w.write_all(&out)?;
    w.flush()
}

impl Marionette {
    pub fn connect(port: u16, timeout: Duration) -> Result<Marionette, MnError> {
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        let stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| MnError::conn(format!("connect: {e}")))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut m = Marionette { stream, next_id: 1, protocol: 0 };
        let hello = read_message(&mut m.stream)?;
        let hello = Json::parse_bytes(&hello).map_err(|e| MnError::conn(format!("hello: {e}")))?;
        m.protocol = hello.num_arg("marionetteProtocol").unwrap_or(0.0) as u64;
        if hello.str_arg("applicationType") != Some("gecko") {
            return Err(MnError::conn("the thing on the Marionette port is not Firefox"));
        }
        Ok(m)
    }

    /// Run one command and wait (up to `timeout`) for its answer.
    pub fn cmd(&mut self, name: &str, params: Json, timeout: Duration) -> Result<Json, MnError> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = Json::Arr(vec![Json::from(0), Json::from(id), Json::from(name), params]);
        write_message(&mut self.stream, msg.to_string().as_bytes()).map_err(|e| MnError::conn(format!("write: {e}")))?;
        let _ = self.stream.set_read_timeout(Some(timeout));
        loop {
            let body = read_message(&mut self.stream)?;
            let v = Json::parse_bytes(&body).map_err(|e| MnError::conn(format!("bad answer: {e}")))?;
            let Some(a) = v.as_arr() else { continue };
            if a.len() < 4 || a[0].as_f64() != Some(1.0) {
                continue;
            }
            // Answers to commands that timed out earlier are skipped.
            if a[1].as_f64() != Some(id as f64) {
                continue;
            }
            if !a[2].is_null() {
                let e = &a[2];
                return Err(MnError {
                    error: e.str_arg("error").unwrap_or("unknown error").to_string(),
                    message: e.str_arg("message").unwrap_or("").to_string(),
                });
            }
            return Ok(a[3].clone());
        }
    }
}

/// `{"element-6066-...": "<uuid>"}` -> the uuid.
pub fn element_id(v: &Json) -> Option<String> {
    v.get(ELEMENT_KEY).and_then(|x| x.as_str()).map(|s| s.to_string())
}

pub fn element_ref(id: &str) -> Json {
    Json::obj().with(ELEMENT_KEY, id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_framing() {
        let mut buf = Vec::new();
        write_message(&mut buf, b"{\"a\":1}").unwrap();
        assert_eq!(buf, b"7:{\"a\":1}");
        let mut r = &buf[..];
        assert_eq!(read_message(&mut r).unwrap(), b"{\"a\":1}");
        let mut bad = &b"x:{}"[..];
        assert!(read_message(&mut bad).is_err());
        let mut bad = &b"99999999999:{}"[..];
        assert!(read_message(&mut bad).is_err());
        let mut short = &b"10:{}"[..];
        assert!(read_message(&mut short).is_err());
    }

    #[test]
    fn element_refs() {
        let r = element_ref("abc");
        assert_eq!(element_id(&r).as_deref(), Some("abc"));
        assert!(element_id(&Json::obj()).is_none());
    }
}
