//! Minimal HTTP/1.1 client: GET over plain TCP or TLS 1.3, following redirects, handling
//! Content-Length, chunked and read-to-close bodies.
//!
//! TLS certificates are NOT checked (there's no certificate store yet). Anything security
//! relevant fetched with this (system updates) must be verified separately - updates carry an
//! Ed25519 signature checked against a key built into the kernel.

use super::tcp::TcpStream;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use embedded_io::{Read, Write};
use embedded_tls::blocking::{Aes128GcmSha256, TlsConfig, TlsConnection, TlsContext, UnsecureProvider};

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    #[allow(dead_code)]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

struct Url<'a> {
    tls: bool,
    host: &'a str,
    port: u16,
    path: &'a str,
}

fn parse_url(url: &str) -> Result<Url<'_>, String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("unsupported URL".into());
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| String::from("bad port"))?),
        None => (hostport, if tls { 443 } else { 80 }),
    };
    Ok(Url { tls, host, port, path })
}

/// Progress callback: (bytes received, total if known).
pub type Progress<'a> = &'a mut dyn FnMut(usize, Option<usize>);

/// GET `url`, following up to 5 redirects. Bodies larger than `max` bytes are refused.
pub fn get(url: &str, max: usize, progress: Progress) -> Result<Response, String> {
    let mut url = String::from(url);
    for _ in 0..6 {
        let r = get_once(&url, max, progress)?;
        if matches!(r.status, 301 | 302 | 303 | 307 | 308) {
            let loc = r.header("location").ok_or("redirect without location")?;
            url = if loc.starts_with("http") {
                loc.to_string()
            } else {
                let u = parse_url(&url)?;
                alloc::format!("{}://{}{}", if u.tls { "https" } else { "http" }, u.host, loc)
            };
            continue;
        }
        return Ok(r);
    }
    Err("too many redirects".into())
}

fn get_once(url: &str, max: usize, progress: Progress) -> Result<Response, String> {
    let u = parse_url(url)?;
    let ip = super::resolve(u.host, 8000)?;
    crate::klog!("http: GET {url} ({ip})");
    let tcp = TcpStream::connect(ip, u.port, 10_000).map_err(|e| alloc::format!("{e}"))?;
    let req = alloc::format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: GH.OS.T/{}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        u.path,
        u.host,
        crate::VERSION
    );
    if u.tls {
        let mut rbuf = vec![0u8; 16640];
        let mut wbuf = vec![0u8; 8192];
        let config = TlsConfig::new().with_server_name(u.host);
        let mut tls: TlsConnection<'_, TcpStream, Aes128GcmSha256> = TlsConnection::new(tcp, &mut rbuf, &mut wbuf);
        tls.open(TlsContext::new(&config, UnsecureProvider::new::<Aes128GcmSha256>(super::rng::Rng)))
            .map_err(|e| alloc::format!("TLS handshake failed: {e:?}"))?;
        tls.write_all(req.as_bytes()).map_err(|e| alloc::format!("TLS write: {e:?}"))?;
        tls.flush().map_err(|e| alloc::format!("TLS flush: {e:?}"))?;
        read_response(&mut tls, max, progress)
    } else {
        let mut tcp = tcp;
        tcp.write_all(req.as_bytes()).map_err(|e| alloc::format!("{e}"))?;
        tcp.flush().map_err(|e| alloc::format!("{e}"))?;
        read_response(&mut tcp, max, progress)
    }
}

/// Buffered reader over any embedded-io stream.
struct Reader<'a, S: Read> {
    s: &'a mut S,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl<S: Read> Reader<'_, S> {
    fn fill(&mut self) -> Result<bool, String> {
        if self.eof {
            return Ok(false);
        }
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut tmp = [0u8; 4096];
        match self.s.read(&mut tmp) {
            Ok(0) => {
                self.eof = true;
                Ok(false)
            }
            Ok(n) => {
                self.buf.extend_from_slice(&tmp[..n]);
                Ok(true)
            }
            // A TLS close_notify or reset after the body is complete reads as an error here.
            Err(e) => {
                self.eof = true;
                let kind = embedded_io::Error::kind(&e);
                if matches!(kind, embedded_io::ErrorKind::ConnectionReset) {
                    Ok(false)
                } else {
                    Err(alloc::format!("read failed: {e:?}"))
                }
            }
        }
    }

    fn line(&mut self) -> Result<String, String> {
        loop {
            if let Some(i) = self.buf[self.pos..].windows(2).position(|w| w == b"\r\n") {
                let l = String::from_utf8_lossy(&self.buf[self.pos..self.pos + i]).into_owned();
                self.pos += i + 2;
                return Ok(l);
            }
            if !self.fill()? {
                return Err("connection closed early".into());
            }
        }
    }

    fn take(&mut self, n: usize, out: &mut Vec<u8>) -> Result<(), String> {
        let mut left = n;
        while left > 0 {
            if self.pos == self.buf.len() && !self.fill()? {
                return Err("connection closed early".into());
            }
            let k = left.min(self.buf.len() - self.pos);
            out.extend_from_slice(&self.buf[self.pos..self.pos + k]);
            self.pos += k;
            left -= k;
        }
        Ok(())
    }
}

fn read_response<S: Read>(s: &mut S, max: usize, progress: Progress) -> Result<Response, String> {
    let mut r = Reader { s, buf: Vec::new(), pos: 0, eof: false };
    let status_line = r.line()?;
    let status: u16 = status_line.split(' ').nth(1).and_then(|c| c.parse().ok()).ok_or("bad HTTP response")?;
    let mut headers = Vec::new();
    loop {
        let l = r.line()?;
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let find = |n: &str| headers.iter().find(|(k, _): &&(String, String)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.clone());
    let mut body = Vec::new();
    if matches!(status, 301 | 302 | 303 | 307 | 308) || status == 204 || status == 304 {
        return Ok(Response { status, headers, body });
    }
    if find("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        loop {
            let l = r.line()?;
            let size = usize::from_str_radix(l.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "bad chunk")?;
            if size == 0 {
                break;
            }
            if body.len() + size > max {
                return Err("download too large".into());
            }
            r.take(size, &mut body)?;
            r.line()?;
            progress(body.len(), None);
        }
    } else if let Some(len) = find("content-length").and_then(|v| v.parse::<usize>().ok()) {
        if len > max {
            return Err("download too large".into());
        }
        body.reserve(len);
        while body.len() < len {
            let k = (len - body.len()).min(32 * 1024);
            r.take(k, &mut body)?;
            progress(body.len(), Some(len));
        }
    } else {
        body.extend_from_slice(&r.buf[r.pos..]);
        r.pos = r.buf.len();
        while r.fill()? {
            body.extend_from_slice(&r.buf[r.pos..]);
            r.pos = r.buf.len();
            if body.len() > max {
                return Err("download too large".into());
            }
            progress(body.len(), None);
        }
    }
    Ok(Response { status, headers, body })
}
