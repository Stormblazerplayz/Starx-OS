//! The HTTP side of the web proxy: parsing what a browser sends to a proxy and
//! rewriting the little that has to change. The byte pumping and the Orbit
//! link channels live in `link.rs`; everything here is pure and tested.
//!
//! Two request forms are handled, which is what browsers and command-line
//! tools use with an HTTP proxy:
//!
//! * `CONNECT host:port HTTP/1.1` -- a tunnel (https, wss). After the host side
//!   says OPENED the client gets `200 Connection Established` and bytes flow
//!   both ways untouched.
//! * `GET http://host[:port]/path HTTP/1.1` (any method) -- plain http. The
//!   request line is rewritten to origin form, hop-by-hop headers are dropped
//!   and `Connection: close` is forced on both legs, so every proxied request
//!   gets its own connection. That costs a little speed on plain-http sites
//!   (almost everything is https and goes through CONNECT) and buys
//!   correctness: one browser connection can never be reused for a different
//!   host than the channel it was opened for.

pub const MAX_HEAD: usize = 16 * 1024;

#[derive(Debug, PartialEq)]
pub enum Request {
    /// CONNECT: open `target` ("host:port") and tunnel.
    Connect { target: String },
    /// Plain http: open `target` and send `head` (already rewritten) first.
    Http { target: String, head: Vec<u8> },
    /// Something addressed to the proxy itself (origin-form request).
    Local { path: String },
}

/// Index just past the blank line that ends a header block.
pub fn head_end(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < buf.len() {
        if buf[i] == b'\n' {
            if buf.get(i + 1) == Some(&b'\n') {
                return Some(i + 2);
            }
            if buf.get(i + 1) == Some(&b'\r') && buf.get(i + 2) == Some(&b'\n') {
                return Some(i + 3);
            }
        }
        i += 1;
    }
    None
}

fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

fn valid_v6(h: &str) -> bool {
    !h.is_empty() && h.len() <= 64 && h.bytes().all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
}

/// `host[:port]` or `[v6][:port]` -> the channel target string, contract form.
pub fn authority(auth: &str, default_port: u16) -> Result<String, String> {
    let auth = auth.rsplit('@').next().unwrap_or(auth); // drop userinfo
    let (host, port) = if let Some(rest) = auth.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return Err("bad IPv6 address".into());
        };
        let host = &rest[..close];
        let after = &rest[close + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => p,
            None if after.is_empty() => "",
            None => return Err("bad authority".into()),
        };
        if !valid_v6(host) {
            return Err("bad IPv6 address".into());
        }
        (format!("[{host}]"), port)
    } else {
        let (h, p) = match auth.rsplit_once(':') {
            Some((h, p)) => (h, p),
            None => (auth, ""),
        };
        if !valid_host(h) {
            return Err(format!("bad host name {h:?}"));
        }
        (h.to_ascii_lowercase(), p)
    };
    let port: u16 = if port.is_empty() {
        default_port
    } else {
        match port.parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => return Err(format!("bad port {port:?}")),
        }
    };
    Ok(format!("{host}:{port}"))
}

fn is_hop_header(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    matches!(
        n.as_str(),
        "connection" | "proxy-connection" | "keep-alive" | "proxy-authorization" | "proxy-authenticate" | "te" | "trailer" | "upgrade"
    )
}

/// Parse a complete request head (`head` ends with the blank line).
pub fn parse_request(head: &[u8]) -> Result<Request, (u16, String)> {
    let text = std::str::from_utf8(head).map_err(|_| (400, "request head is not UTF-8".to_string()))?;
    let mut lines = text.split('\n').map(|l| l.trim_end_matches('\r'));
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ').filter(|s| !s.is_empty());
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next()) else {
        return Err((400, "bad request line".into()));
    };
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err((400, "bad request line".into()));
    }
    if !method.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err((400, "bad method".into()));
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let t = authority(target, 443).map_err(|e| (400, e))?;
        // CONNECT must name a port explicitly.
        if !target.contains(':') || target.ends_with(']') {
            return Err((400, "CONNECT needs host:port".into()));
        }
        return Ok(Request::Connect { target: t });
    }
    let lower = target.to_ascii_lowercase();
    if target.starts_with('/') {
        return Ok(Request::Local { path: target.to_string() });
    }
    if lower.starts_with("https://") {
        return Err((501, "send https through CONNECT (this is an http proxy)".into()));
    }
    let Some(rest) = target.get(7..).filter(|_| lower.starts_with("http://")) else {
        return Err((501, format!("only http:// and CONNECT are proxied, not {target}")));
    };
    let (auth, path) = match rest.find(['/', '?', '#']) {
        Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], &rest[i..]),
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    // A fragment never goes on the wire.
    let path = path.split('#').next().unwrap_or("/").to_string();
    let t = authority(auth, 80).map_err(|e| (400, e))?;
    let host_header = {
        let a = auth.rsplit('@').next().unwrap_or(auth);
        a.to_string()
    };

    let mut out = Vec::with_capacity(head.len() + 32);
    out.extend_from_slice(format!("{method} {path} {version}\r\n").as_bytes());
    let mut saw_host = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, _)) = line.split_once(':') else {
            // Obsolete line folding or junk: drop it rather than forward
            // something the server may read differently than we did.
            continue;
        };
        if is_hop_header(name) {
            continue;
        }
        if name.trim().eq_ignore_ascii_case("host") {
            saw_host = true;
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !saw_host {
        out.extend_from_slice(format!("Host: {host_header}\r\n").as_bytes());
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    Ok(Request::Http { target: t, head: out })
}

/// The status code of a response head, if it parses.
pub fn status_code(head: &[u8]) -> Option<u16> {
    let line_end = head.iter().position(|&b| b == b'\n')?;
    let line = std::str::from_utf8(&head[..line_end]).ok()?;
    let mut it = line.split(' ');
    let v = it.next()?;
    if !v.starts_with("HTTP/") {
        return None;
    }
    it.next()?.trim().parse().ok()
}

/// Make a response head say `Connection: close` (and nothing contradicting
/// it), so the browser never reuses this proxy connection.
pub fn rewrite_response_head(head: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(head);
    let mut out = Vec::with_capacity(head.len() + 40);
    let mut first = true;
    for line in text.split('\n').map(|l| l.trim_end_matches('\r')) {
        if line.is_empty() {
            continue;
        }
        if !first {
            if let Some((name, _)) = line.split_once(':') {
                let n = name.trim().to_ascii_lowercase();
                if n == "connection" || n == "keep-alive" || n == "proxy-connection" {
                    continue;
                }
            }
        }
        first = false;
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\nProxy-Connection: close\r\n\r\n");
    out
}

pub fn error_response(code: u16, reason: &str, body: &str) -> Vec<u8> {
    let body = format!("starx-agent proxy: {body}\n");
    format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nProxy-Connection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

pub fn reason_for(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_requests() {
        let r = parse_request(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n").unwrap();
        assert_eq!(r, Request::Connect { target: "example.com:443".into() });
        let r = parse_request(b"CONNECT [2001:db8::1]:8443 HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(r, Request::Connect { target: "[2001:db8::1]:8443".into() });
        assert!(parse_request(b"CONNECT example.com HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_request(b"CONNECT exa mple.com:443 HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_request(b"CONNECT example.com:99999 HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_request(b"CONNECT ev\x01il:443 HTTP/1.1\r\n\r\n").is_err());
    }

    #[test]
    fn absolute_http_is_rewritten() {
        let req = b"GET http://Example.com:8080/a/b?q=1#frag HTTP/1.1\r\nHost: example.com:8080\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nUser-Agent: t\r\n\r\n";
        let Request::Http { target, head } = parse_request(req).unwrap() else { panic!() };
        assert_eq!(target, "example.com:8080");
        let h = String::from_utf8(head).unwrap();
        assert_eq!(h, "GET /a/b?q=1 HTTP/1.1\r\nHost: example.com:8080\r\nUser-Agent: t\r\nConnection: close\r\n\r\n");
    }

    #[test]
    fn missing_host_and_path_are_filled_in() {
        let Request::Http { target, head } = parse_request(b"POST http://a.b HTTP/1.0\r\nContent-Length: 0\r\n\r\n").unwrap() else {
            panic!()
        };
        assert_eq!(target, "a.b:80");
        let h = String::from_utf8(head).unwrap();
        assert!(h.starts_with("POST / HTTP/1.0\r\n"));
        assert!(h.contains("Host: a.b\r\n"));
        let Request::Http { head, .. } = parse_request(b"GET http://a.b?x=1 HTTP/1.1\r\n\r\n").unwrap() else { panic!() };
        assert!(String::from_utf8(head).unwrap().starts_with("GET /?x=1 HTTP/1.1"));
    }

    #[test]
    fn other_forms_are_refused_or_local() {
        assert_eq!(parse_request(b"GET / HTTP/1.1\r\n\r\n").unwrap(), Request::Local { path: "/".into() });
        assert_eq!(parse_request(b"GET https://x.com/ HTTP/1.1\r\n\r\n").unwrap_err().0, 501);
        assert_eq!(parse_request(b"GET ftp://x.com/ HTTP/1.1\r\n\r\n").unwrap_err().0, 501);
        assert_eq!(parse_request(b"garbage\r\n\r\n").unwrap_err().0, 400);
        assert_eq!(parse_request(b"GET http://x.com/ SPDY/3\r\n\r\n").unwrap_err().0, 400);
        assert_eq!(parse_request(&[0xff, 0xfe, b'\r', b'\n', b'\r', b'\n']).unwrap_err().0, 400);
    }

    #[test]
    fn head_end_finds_crlf_and_lf() {
        assert_eq!(head_end(b"GET / HTTP/1.1\r\nA: b\r\n\r\nbody"), Some(24));
        assert_eq!(head_end(b"GET / HTTP/1.1\nA: b\n\nbody"), Some(21));
        assert_eq!(head_end(b"GET / HTTP/1.1\r\nA: b\r\n"), None);
    }

    #[test]
    fn response_heads_force_close() {
        let h = rewrite_response_head(b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nContent-Length: 3\r\n\r\n");
        assert_eq!(
            String::from_utf8(h).unwrap(),
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\nProxy-Connection: close\r\n\r\n"
        );
        assert_eq!(status_code(b"HTTP/1.1 100 Continue\r\n\r\n"), Some(100));
        assert_eq!(status_code(b"junk\r\n"), None);
    }

    #[test]
    fn authorities() {
        assert_eq!(authority("user:pw@host.example", 80).unwrap(), "host.example:80");
        assert_eq!(authority("[::1]", 80).unwrap(), "[::1]:80");
        assert!(authority("[::1", 80).is_err());
        assert!(authority("host:0", 80).is_err());
        assert!(authority("", 80).is_err());
    }
}
