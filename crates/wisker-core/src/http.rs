//! A deliberately tiny HTTP/1.1 client for talking to *local* model servers
//! (Ollama, llama.cpp, LM Studio, vLLM). Plain HTTP only: wisker is local-first, and a
//! TLS stack would triple build time for a feature we do not want by default.

use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const MAX_BODY: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

struct Url<'a> {
    host: &'a str,
    port: u16,
    path: &'a str,
}

fn parse_url(url: &str) -> Result<Url<'_>> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("only http:// URLs are supported for local model servers: {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        // [::1]:8080
        let end = stripped.find(']').ok_or_else(|| anyhow!("bad IPv6 host in {url}"))?;
        let host = &authority[..end + 2];
        let port = authority[end + 2..].strip_prefix(':').map(str::parse).transpose()?.unwrap_or(80);
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().with_context(|| format!("bad port in {url}"))?),
            None => (authority, 80),
        }
    };
    if host.is_empty() {
        bail!("missing host in {url}");
    }
    Ok(Url { host, port, path })
}

pub fn request(method: &str, url: &str, body: Option<(&str, &[u8])>, timeout: Duration) -> Result<Response> {
    let deadline = Instant::now() + timeout;
    let u = parse_url(url)?;
    let host_for_dns = u.host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<_> = (host_for_dns, u.port).to_socket_addrs()?.collect();
    let mut last_err = None;
    let mut stream = None;
    for addr in addrs {
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        match TcpStream::connect_timeout(&addr, left) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = match stream {
        Some(s) => s,
        None => return Err(anyhow!("cannot connect to {url}: {}", last_err.map(|e| e.to_string()).unwrap_or_default())),
    };
    stream.set_nodelay(true).ok();

    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: wisker\r\nAccept: application/json\r\nConnection: close\r\n",
        u.path, u.host, u.port
    );
    if let Some((ctype, data)) = body {
        head.push_str(&format!("Content-Type: {ctype}\r\nContent-Length: {}\r\n", data.len()));
    }
    head.push_str("\r\n");
    let mut out = Vec::with_capacity(head.len() + body.map_or(0, |b| b.1.len()));
    out.extend_from_slice(head.as_bytes());
    if let Some((_, data)) = body {
        out.extend_from_slice(data);
    }
    stream.set_write_timeout(Some(deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1))))?;
    stream.write_all(&out)?;

    let mut raw = Vec::with_capacity(8192);
    let mut buf = [0u8; 16 * 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("timed out after {:?} waiting for {url}", timeout);
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MAX_BODY {
                    bail!("response from {url} exceeds {MAX_BODY} bytes");
                }
                // Stop early once a Content-Length body is complete (some servers linger).
                if let Some(done) = complete_len(&raw)
                    && raw.len() >= done
                {
                    raw.truncate(done);
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                bail!("timed out after {:?} waiting for {url}", timeout)
            }
            Err(e) => return Err(e.into()),
        }
    }
    parse_response(&raw)
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Total message length if headers are complete and a Content-Length is present.
fn complete_len(raw: &[u8]) -> Option<usize> {
    let end = find_header_end(raw)?;
    let head = std::str::from_utf8(&raw[..end]).ok()?;
    let mut len = None;
    for line in head.split("\r\n").skip(1) {
        let (k, v) = line.split_once(':')?;
        if k.eq_ignore_ascii_case("transfer-encoding") && v.trim().eq_ignore_ascii_case("chunked") {
            return None;
        }
        if k.eq_ignore_ascii_case("content-length") {
            len = v.trim().parse::<usize>().ok();
        }
    }
    len.map(|l| end + l)
}

fn parse_response(raw: &[u8]) -> Result<Response> {
    let end = find_header_end(raw).ok_or_else(|| anyhow!("malformed HTTP response (no header terminator)"))?;
    let head = std::str::from_utf8(&raw[..end]).context("non-UTF-8 HTTP headers")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("malformed status line: {status_line}"))?;
    let mut chunked = false;
    let mut content_len = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("transfer-encoding") && v.trim().eq_ignore_ascii_case("chunked") {
                chunked = true;
            } else if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            }
        }
    }
    let rest = &raw[end..];
    let body = if chunked {
        decode_chunked(rest)?
    } else if let Some(n) = content_len {
        rest[..n.min(rest.len())].to_vec()
    } else {
        rest.to_vec()
    };
    Ok(Response { status, body })
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    loop {
        let line_end = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| anyhow!("truncated chunked body"))?;
        let size_str = std::str::from_utf8(&data[..line_end])?;
        let size_str = size_str.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16).with_context(|| format!("bad chunk size {size_str:?}"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if data.len() < size {
            bail!("truncated chunk");
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        data = data.strip_prefix(b"\r\n").unwrap_or(data);
    }
}

/// POST a JSON document and return the response body; non-2xx statuses become errors.
pub fn post_json(url: &str, json: &str, timeout: Duration) -> Result<String> {
    let resp = request("POST", url, Some(("application/json", json.as_bytes())), timeout)?;
    if !(200..300).contains(&resp.status) {
        bail!("{url} returned HTTP {}: {}", resp.status, crate::text::one_line(&resp.text(), 300));
    }
    Ok(resp.text())
}

pub fn get(url: &str, timeout: Duration) -> Result<Response> {
    request("GET", url, None, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn url_parsing() {
        let u = parse_url("http://127.0.0.1:11434/api/generate").unwrap();
        assert_eq!((u.host, u.port, u.path), ("127.0.0.1", 11434, "/api/generate"));
        let u = parse_url("http://localhost").unwrap();
        assert_eq!((u.host, u.port, u.path), ("localhost", 80, "/"));
        let u = parse_url("http://[::1]:8080/v1").unwrap();
        assert_eq!((u.host, u.port, u.path), ("[::1]", 8080, "/v1"));
        assert!(parse_url("https://x").is_err());
    }

    #[test]
    fn chunked_decoding() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n";
        let r = parse_response(raw).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello world");
    }

    #[test]
    fn roundtrip_against_local_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut req = Vec::new();
            while !req.windows(4).any(|w| w == b"\r\n\r\n") || !req.ends_with(b"{\"q\":1}") {
                let n = s.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\n{\"a\":2}").unwrap();
            String::from_utf8(req).unwrap()
        });
        let body = post_json(&format!("http://{addr}/x"), "{\"q\":1}", Duration::from_secs(5)).unwrap();
        assert_eq!(body, "{\"a\":2}");
        let req = server.join().unwrap();
        assert!(req.starts_with("POST /x HTTP/1.1\r\n"));
        assert!(req.contains("Content-Length: 7"));
    }
}
