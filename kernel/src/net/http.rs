//! Minimal HTTP/1.1 client over plain TCP or TLS (certificates checked, see `net::tls`):
//! GET/POST with custom headers, Content-Length, chunked and read-to-close bodies.
//! [`get`] follows redirects; [`request`] does a single exchange (the browser handles
//! redirects itself so it can keep cookies). Connections go direct or through Tor.

use super::tcp::TcpStream;
use super::tls::{TlsStream, Verify};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use embedded_io::Write;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn headers_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers.iter().filter(move |(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

pub struct Url<'a> {
    pub tls: bool,
    pub host: &'a str,
    pub port: u16,
    pub path: &'a str,
}

pub fn parse_url(url: &str) -> Result<Url<'_>, String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("unsupported URL".into());
    };
    let (hostport, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = if path.starts_with('/') { path } else { "/" };
    let hostport = hostport.rsplit_once('@').map(|(_, h)| h).unwrap_or(hostport);
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => (h, p.parse().map_err(|_| String::from("bad port"))?),
        _ => (hostport, if tls { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err("the address has no host name".into());
    }
    Ok(Url { tls, host, port, path })
}

/// How to reach the server.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    Direct,
    Tor,
}

/// Progress callback: (bytes received, total if known).
pub type Progress<'a> = &'a mut dyn FnMut(usize, Option<usize>);

pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    /// Extra headers (Host, Connection and Content-Length are added automatically).
    pub headers: Vec<(String, String)>,
    pub body: Option<&'a [u8]>,
    pub route: Route,
    /// Through Tor: requests with different keys (sites) use different circuits.
    pub isolation: &'a str,
    pub max: usize,
}

/// GET `url`, following up to 5 redirects. Bodies larger than `max` bytes are refused.
pub fn get(url: &str, max: usize, progress: Progress) -> Result<Response, String> {
    let mut url = String::from(url);
    for _ in 0..6 {
        let r = request(&Request { method: "GET", url: &url, headers: Vec::new(), body: None, route: Route::Direct, isolation: "", max }, progress)?;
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

/// One HTTP exchange.
pub fn request(req: &Request, progress: Progress) -> Result<Response, String> {
    let u = parse_url(req.url)?;
    // spaces, quotes and non-ASCII bytes must be percent-encoded on the request line
    let mut path = String::with_capacity(u.path.len());
    for b in u.path.split('#').next().unwrap_or("/").bytes() {
        if b <= b' ' || b >= 0x7F || b"\"<>`{}|\\^".contains(&b) {
            path.push_str(&alloc::format!("%{b:02X}"));
        } else {
            path.push(b as char);
        }
    }
    let mut head = alloc::format!("{} {} HTTP/1.1\r\nHost: {}\r\n", req.method, path, u.host);
    let has = |n: &str| req.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(n));
    if !has("user-agent") {
        head.push_str(&alloc::format!("User-Agent: GH.OS.T/{}\r\n", crate::VERSION));
    }
    if !has("accept") {
        head.push_str("Accept: */*\r\n");
    }
    if !has("accept-encoding") {
        head.push_str("Accept-Encoding: identity\r\n");
    }
    for (k, v) in &req.headers {
        head.push_str(&alloc::format!("{k}: {v}\r\n"));
    }
    if let Some(b) = req.body {
        head.push_str(&alloc::format!("Content-Length: {}\r\n", b.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    let mut wire = head.into_bytes();
    if let Some(b) = req.body {
        wire.extend_from_slice(b);
    }
    crate::klog!("http: {} {}{}", req.method, req.url, if req.route == Route::Tor { " (via Tor)" } else { "" });
    match req.route {
        Route::Direct => {
            let ip = super::resolve(u.host, 8000)?;
            let tcp = TcpStream::connect(ip, u.port, 10_000).map_err(|e| alloc::format!("{e}"))?;
            exchange_tcp(tcp, u.tls, u.host, &wire, req.max, progress)
        }
        Route::Tor => {
            let stream = crate::tor::connect(u.host, u.port, req.isolation)?;
            if u.tls {
                let mut tls = TlsStream::connect_over(stream, u.host, Verify::WebPki)?;
                tls.write_all(&wire)?;
                read_response(&mut tls, req.max, progress)
            } else {
                let mut s = stream;
                super::tls::Transport::write_all(&mut s, &wire)?;
                read_response(&mut s, req.max, progress)
            }
        }
    }
}

fn exchange_tcp(tcp: TcpStream, tls: bool, host: &str, wire: &[u8], max: usize, progress: Progress) -> Result<Response, String> {
    if tls {
        let mut tls = TlsStream::connect(tcp, host, Verify::WebPki)?;
        tls.write_all(wire)?;
        read_response(&mut tls, max, progress)
    } else {
        let mut tcp = tcp;
        tcp.write_all(wire).map_err(|e| alloc::format!("{e}"))?;
        tcp.flush().map_err(|e| alloc::format!("{e}"))?;
        read_response(&mut tcp, max, progress)
    }
}

/// Something bytes can be read from (plain TCP or TLS). `Ok(0)` = end of stream.
pub trait Source {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String>;
}

impl<T: super::tls::Transport> Source for T {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        super::tls::Transport::read_some(self, buf)
    }
}

impl super::tls::Transport for TlsStream {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        self.read(buf)
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        TlsStream::write_all(self, data)
    }
}

/// Buffered reader over a byte source.
struct Reader<'a, S: Source> {
    s: &'a mut S,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl<S: Source> Reader<'_, S> {
    fn fill(&mut self) -> Result<bool, String> {
        if self.eof {
            return Ok(false);
        }
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut tmp = [0u8; 4096];
        let n = self.s.read_some(&mut tmp)?;
        if n == 0 {
            self.eof = true;
            return Ok(false);
        }
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(true)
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

fn read_response<S: Source>(s: &mut S, max: usize, progress: Progress) -> Result<Response, String> {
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
