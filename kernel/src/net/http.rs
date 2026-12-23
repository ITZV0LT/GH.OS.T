//! Minimal HTTP/1.1 client over plain TCP or TLS (certificates checked, see `net::tls`):
//! GET/POST with custom headers, Content-Length, chunked and read-to-close bodies.
//! [`get`] follows redirects; [`request`] does a single exchange (the browser handles
//! redirects itself so it can keep cookies); [`open`] hands over the body piece by piece.
//! Connections go direct or through Tor, and are kept for a while for the next request to the
//! same server from the same site.

use super::tcp::TcpStream;
use super::tls::{TlsStream, Transport, Verify};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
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
    /// Extra headers (Host and Content-Length are added automatically).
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

// ---------------------------------------------------------------- connections

/// What a connection may be used again for. Sites never share connections, so a server can't
/// tell that two of them have the same visitor.
#[derive(Clone, PartialEq)]
struct Key {
    route: Route,
    isolation: String,
    host: String,
    port: u16,
    tls: bool,
}

struct Idle {
    key: Key,
    io: Box<dyn Transport>,
    since: u64,
}

struct Pool(Vec<Idle>);
/// The kernel runs on one CPU: connections never cross threads.
unsafe impl Send for Pool {}
static POOL: Mutex<Pool> = Mutex::new(Pool(Vec::new()));
/// Idle connections kept, and for how long (servers close them after a similar time).
const POOL_MAX: usize = 16;
const POOL_MS: u64 = 25_000;

fn take_idle(key: &Key) -> Option<Box<dyn Transport>> {
    let now = crate::time::uptime_ms();
    loop {
        let mut i = {
            let mut p = POOL.lock();
            // the most recently used one is the likeliest to be open still
            let at = p.0.iter().rposition(|i| i.key == *key)?;
            p.0.remove(at)
        };
        if now < i.since + POOL_MS && i.io.quiet() {
            return Some(i.io);
        }
    }
}

fn keep_idle(key: Key, io: Box<dyn Transport>) {
    let now = crate::time::uptime_ms();
    let mut old = Vec::new();
    {
        let mut p = POOL.lock();
        let mut i = 0;
        while i < p.0.len() {
            if now >= p.0[i].since + POOL_MS {
                old.push(p.0.remove(i));
            } else {
                i += 1;
            }
        }
        if p.0.len() >= POOL_MAX {
            old.push(p.0.remove(0));
        }
        p.0.push(Idle { key, io, since: now });
    }
    // (closing them takes the network's lock, so not while holding ours)
    drop(old);
}

/// Close every idle connection (new identity, clearing data).
pub fn close_idle() {
    let old = core::mem::take(&mut POOL.lock().0);
    drop(old);
}

fn dial(key: &Key) -> Result<Box<dyn Transport>, String> {
    fn finish<T: Transport + 'static>(io: T, key: &Key) -> Result<Box<dyn Transport>, String> {
        if key.tls { Ok(Box::new(TlsStream::connect_over(io, &key.host, Verify::WebPki)?)) } else { Ok(Box::new(io)) }
    }
    match key.route {
        Route::Direct => {
            let ip = super::resolve(&key.host, 8000)?;
            let mut tcp = TcpStream::connect(ip, key.port, 10_000).map_err(|e| alloc::format!("{e}"))?;
            tcp.timeout_ms = 30_000;
            finish(tcp, key)
        }
        Route::Tor => finish(crate::tor::connect(&key.host, key.port, &key.isolation)?, key),
    }
}

// ---------------------------------------------------------------- exchanges

/// How the body's end is marked.
enum Body {
    Length(usize),
    /// Bytes left in the current chunk.
    Chunks(usize),
    UntilClosed,
    Done,
}

/// A response whose body is still coming in.
pub struct Incoming {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// The body's size, if the server said.
    pub total: Option<usize>,
    /// Body bytes read so far.
    pub got: usize,
    io: Option<Box<dyn Transport>>,
    key: Key,
    keep: bool,
    body: Body,
    buf: Vec<u8>,
    pos: usize,
}

impl Incoming {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// More bytes into the buffer; false at the end of the stream.
    fn fill(&mut self) -> Result<bool, String> {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos > 64 * 1024 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let Some(io) = self.io.as_mut() else { return Ok(false) };
        let old = self.buf.len();
        self.buf.resize(old + 16 * 1024, 0);
        let r = io.read_some(&mut self.buf[old..]);
        self.buf.truncate(old + *r.as_ref().unwrap_or(&0));
        Ok(r? > 0)
    }

    fn line(&mut self) -> Result<String, String> {
        loop {
            if let Some(i) = self.buf[self.pos..].iter().position(|&b| b == b'\n') {
                let l = &self.buf[self.pos..self.pos + i];
                let l = String::from_utf8_lossy(l.strip_suffix(b"\r").unwrap_or(l)).into_owned();
                self.pos += i + 1;
                return Ok(l);
            }
            if self.buf.len() - self.pos > 256 * 1024 {
                return Err("the server sent an endless header".into());
            }
            if !self.fill()? {
                return Err("connection closed early".into());
            }
        }
    }

    fn head(&mut self) -> Result<(), String> {
        loop {
            let first = self.line()?;
            self.status = first.split(' ').nth(1).and_then(|c| c.parse().ok()).ok_or("bad HTTP response")?;
            self.keep = first.starts_with("HTTP/1.1");
            self.headers.clear();
            loop {
                let l = self.line()?;
                if l.is_empty() {
                    break;
                }
                if let Some((k, v)) = l.split_once(':') {
                    self.headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            // 100 Continue, 103 Early Hints: the real answer follows
            if !(100..200).contains(&self.status) {
                break;
            }
        }
        if self.header("connection").is_some_and(|v| v.to_ascii_lowercase().contains("close")) {
            self.keep = false;
        }
        let len = self.header("content-length").and_then(|v| v.parse::<usize>().ok());
        self.body = if matches!(self.status, 204 | 304) {
            Body::Done
        } else if self.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
            Body::Chunks(0)
        } else if let Some(n) = len {
            self.total = Some(n);
            if n == 0 { Body::Done } else { Body::Length(n) }
        } else {
            self.keep = false;
            Body::UntilClosed
        };
        self.finished();
        Ok(())
    }

    /// Once the body is complete, the connection is free for the next request.
    fn finished(&mut self) {
        if !matches!(self.body, Body::Done) {
            return;
        }
        if let Some(io) = self.io.take() {
            if self.keep && self.pos == self.buf.len() {
                keep_idle(self.key.clone(), io);
            }
        }
    }

    /// Read past a short body nobody looks at (a redirect's), so the connection can be reused.
    pub fn skip(&mut self) {
        if matches!(self.body, Body::UntilClosed) || self.total.is_some_and(|n| n > 16 * 1024) {
            return;
        }
        let mut body = Vec::new();
        while body.len() < 64 * 1024 && matches!(self.read(&mut body), Ok(true)) {}
    }

    /// Append the next piece of the body to `out`. False: it's complete.
    pub fn read(&mut self, out: &mut Vec<u8>) -> Result<bool, String> {
        loop {
            let left = match self.body {
                Body::Done => {
                    self.finished();
                    return Ok(false);
                }
                Body::Chunks(0) => {
                    let l = self.line()?;
                    let size = usize::from_str_radix(l.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "bad chunk")?;
                    if size == 0 {
                        // trailers, up to an empty line
                        while !self.line()?.is_empty() {}
                        self.body = Body::Done;
                    } else {
                        self.body = Body::Chunks(size);
                    }
                    continue;
                }
                Body::Chunks(n) | Body::Length(n) => n,
                Body::UntilClosed => usize::MAX,
            };
            if self.pos == self.buf.len() && !self.fill()? {
                if matches!(self.body, Body::UntilClosed) {
                    self.body = Body::Done;
                    continue;
                }
                return Err("connection closed early".into());
            }
            let k = left.min(self.buf.len() - self.pos);
            out.extend_from_slice(&self.buf[self.pos..self.pos + k]);
            self.pos += k;
            self.got += k;
            self.body = match self.body {
                Body::Length(n) if n == k => Body::Done,
                Body::Length(n) => Body::Length(n - k),
                Body::Chunks(n) if n == k => {
                    self.line()?;
                    Body::Chunks(0)
                }
                Body::Chunks(n) => Body::Chunks(n - k),
                _ => Body::UntilClosed,
            };
            self.finished();
            return Ok(true);
        }
    }
}

/// Send a request and read the response's status and headers.
pub fn open(req: &Request) -> Result<Incoming, String> {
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
    let usual = u.port == if u.tls { 443 } else { 80 };
    let host = if usual { u.host.to_string() } else { alloc::format!("{}:{}", u.host, u.port) };
    let mut head = alloc::format!("{} {} HTTP/1.1\r\nHost: {}\r\n", req.method, path, host);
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
    head.push_str("\r\n");
    let mut wire = head.into_bytes();
    if let Some(b) = req.body {
        wire.extend_from_slice(b);
    }
    let key = Key { route: req.route, isolation: req.isolation.into(), host: u.host.to_ascii_lowercase(), port: u.port, tls: u.tls };
    // (a request that changes something never risks being sent twice)
    let mut idle = if req.body.is_none() { take_idle(&key) } else { None };
    let t0 = crate::time::uptime_ms();
    loop {
        let reused = idle.is_some();
        let mut io = match idle.take() {
            Some(io) => io,
            None => dial(&key)?,
        };
        let t1 = crate::time::uptime_ms();
        let sent = io.write_all(&wire);
        let mut r = Incoming { status: 0, headers: Vec::new(), total: None, got: 0, io: Some(io), key: key.clone(), keep: false, body: Body::UntilClosed, buf: Vec::new(), pos: 0 };
        match sent.and_then(|_| r.head()) {
            Ok(()) => {
                crate::private_log!("http: {} {}{}{}: {} after {} + {} ms", req.method, req.url.chars().take(120).collect::<String>(), if req.route == Route::Tor { " (Tor)" } else { "" }, if reused { " (same connection)" } else { "" }, r.status, t1 - t0, crate::time::uptime_ms() - t1);
                return Ok(r);
            }
            // the server had closed the kept connection: use a new one
            Err(_) if reused && r.buf.is_empty() && !crate::task::cancelled() => continue,
            Err(e) => {
                crate::private_log!("http: {} {}: {e}", req.method, req.url.chars().take(120).collect::<String>());
                return Err(e);
            }
        }
    }
}

/// One HTTP exchange, with the whole body.
pub fn request(req: &Request, progress: Progress) -> Result<Response, String> {
    let mut r = open(req)?;
    let redirect = matches!(r.status, 301 | 302 | 303 | 307 | 308);
    let mut body = Vec::new();
    if redirect {
        r.skip();
    } else {
        if r.total.is_some_and(|n| n > req.max) {
            return Err("download too large".into());
        }
        body.reserve(r.total.unwrap_or(0));
        while r.read(&mut body)? {
            if body.len() > req.max {
                return Err("download too large".into());
            }
            progress(r.got, r.total);
        }
    }
    Ok(Response { status: r.status, headers: core::mem::take(&mut r.headers), body })
}
