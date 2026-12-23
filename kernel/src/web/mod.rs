//! The web engine behind the Browser app: loading (HTTP/HTTPS, direct or through Tor, cookies,
//! redirects, gzip, a cache), HTML parsing, CSS, layout. No JavaScript.
//!
//! Everything a page causes (cookies, cached files, connections, Tor circuits) is filed under
//! its *party*: the site in the address bar, so sites can't follow a visitor from one to the
//! next. Private tabs add [`PRIVATE`] to it, which keeps their traces apart until they're wiped.

pub mod blocker;
pub mod css;
pub mod downloads;
pub mod html;
pub mod layout;
pub mod paint;
pub mod store;

use crate::net::http::{self, Request, Route};
use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use spin::Mutex;

pub const HOME: &str = "about:home";
/// Ends the party of private tabs.
pub const PRIVATE: &str = "|private";

// ---------------------------------------------------------------- URLs

/// Split "scheme://host/path?query#frag" into (origin, path-with-query, fragment).
fn split_url(u: &str) -> (&str, &str, &str) {
    let (u, frag) = u.split_once('#').unwrap_or((u, ""));
    match u.find("://") {
        Some(i) => match u[i + 3..].find(['/', '?']) {
            Some(j) => (&u[..i + 3 + j], &u[i + 3 + j..], frag),
            None => (u, "/", frag),
        },
        None => ("", u, frag),
    }
}

/// Resolve `href` against the document URL `base`.
pub fn resolve(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.is_empty() {
        return base.split('#').next().unwrap_or(base).to_string();
    }
    if href.contains("://") || href.starts_with("data:") || href.starts_with("about:") || href.starts_with("mailto:") || href.starts_with("javascript:") {
        return href.to_string();
    }
    let (origin, path, _) = split_url(base);
    if let Some(rest) = href.strip_prefix("//") {
        let scheme = base.split("://").next().unwrap_or("https");
        return alloc::format!("{scheme}://{rest}");
    }
    if href.starts_with('#') {
        return alloc::format!("{}{}{}", origin, path, href);
    }
    if href.starts_with('?') {
        return alloc::format!("{}{}{}", origin, path.split('?').next().unwrap_or("/"), href);
    }
    let joined = if href.starts_with('/') {
        href.to_string()
    } else {
        let dir = path.split('?').next().unwrap_or("/");
        let dir = &dir[..dir.rfind('/').map(|i| i + 1).unwrap_or(0)];
        alloc::format!("{dir}{href}")
    };
    // normalize . and ..
    let (p, q) = match joined.find('?') {
        Some(i) => (&joined[..i], &joined[i..]),
        None => (joined.as_str(), ""),
    };
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "." => {}
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
            }
            s => out.push(s),
        }
    }
    let mut path = out.join("/");
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    if (p.ends_with("/.") || p.ends_with("/..")) && !path.ends_with('/') {
        path.push('/');
    }
    alloc::format!("{origin}{path}{q}")
}

pub fn host_of(url: &str) -> String {
    url.split("://").nth(1).unwrap_or("").split(['/', '?', '#', ':']).next().unwrap_or("").to_ascii_lowercase()
}

pub fn url_encode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => o.push(b as char),
            b' ' => o.push('+'),
            _ => o.push_str(&alloc::format!("%{b:02X}")),
        }
    }
    o
}

/// Turn what someone typed in the address bar into a URL (or a search).
pub fn address_to_url(input: &str) -> String {
    let t = input.trim();
    if t.contains("://") || t.starts_with("about:") || t.starts_with("data:") {
        return t.to_string();
    }
    let looks_like_host = !t.contains(' ') && (t.contains('.') || t.starts_with("localhost")) && !t.ends_with('.');
    if looks_like_host {
        return alloc::format!("https://{t}");
    }
    alloc::format!("https://html.duckduckgo.com/html/?q={}", url_encode(t))
}

// ---------------------------------------------------------------- sites

/// Second-level labels under which registrations happen (example.co.uk is one site).
const SECOND_LEVEL: &[&str] = &["co", "com", "net", "org", "ac", "gov", "edu", "or", "ne", "go", "gob", "nic", "ltd", "plc"];

/// The site (registrable domain) a host belongs to: "en.wikipedia.org" -> "wikipedia.org",
/// "news.bbc.co.uk" -> "bbc.co.uk". Cookies and Tor circuits are kept apart per site.
pub fn site_of(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.parse::<smoltcp::wire::Ipv4Address>().is_ok() || !host.contains('.') {
        return host;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let n = labels.len();
    let keep = if n >= 3 && labels[n - 1].len() == 2 && SECOND_LEVEL.contains(&labels[n - 2]) { 3 } else { 2 };
    labels[n.saturating_sub(keep)..].join(".")
}

/// Hosts HTTPS-only mode leaves alone: this computer, the local network, onion services.
fn https_exempt(host: &str) -> bool {
    host == "localhost" || host.ends_with(".local") || host.ends_with(".onion") || host.parse::<smoltcp::wire::Ipv4Address>().is_ok()
}

/// Sites the user chose to visit over plain HTTP (this session).
static HTTP_ALLOWED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Let `host` load over plain HTTP despite HTTPS-only mode (until GH.OS.T restarts).
pub fn allow_http(host: &str) {
    let mut a = HTTP_ALLOWED.lock();
    if !a.iter().any(|h| h == host) {
        a.push(host.into());
    }
}

/// HTTPS-only mode: the https:// form of a plain http:// URL (None if it should stay).
pub fn upgrade_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("http://")?;
    let host = rest.split(['/', '?', '#', ':']).next().unwrap_or("");
    if https_exempt(host) || !crate::settings::on("browser_https_only") || HTTP_ALLOWED.lock().iter().any(|h| h == host) {
        return None;
    }
    Some(alloc::format!("https://{rest}"))
}

/// The page shown when HTTPS-only mode couldn't reach a site securely.
pub fn https_only_page(url: &str, why: &str) -> String {
    notice(
        "This site doesn't offer a secure connection",
        &alloc::format!(
            "<p>HTTPS-only mode tried <b>{}</b> over HTTPS and couldn't connect ({}).</p>\
<p>Over plain HTTP, anyone on the way (including a Tor exit relay) could read or change what you send and see.</p>\
<p><a href='about:allow-http?{}'>Continue to the HTTP site</a> &nbsp; (allowed for this site until GH.OS.T restarts)</p>",
            escape(&host_of(url)),
            escape(why),
            escape(url)
        ),
    )
}

// ---------------------------------------------------------------- cookies

struct Cookie {
    /// The site of the page the cookie was set under (each site has its own jar).
    party: String,
    host: String,
    domain_match: bool,
    path: String,
    name: String,
    value: String,
    secure: bool,
}

static COOKIES: Mutex<Vec<Cookie>> = Mutex::new(Vec::new());

/// The party a page belongs to: its site, kept apart for private tabs.
pub fn party_of(url: &str, private: bool) -> String {
    let mut p = site_of(&host_of(url));
    if private {
        p.push_str(PRIVATE);
    }
    p
}

/// Whether a request to `url` from a page of `party` is third-party (no cookies then).
fn third_party(url: &str, party: &str) -> bool {
    !party.is_empty() && Some(site_of(&host_of(url)).as_str()) != party.split('|').next()
}

fn store_cookies(url: &str, party: &str, headers: &[(String, String)]) {
    if third_party(url, party) {
        return;
    }
    let host = host_of(url);
    let mut jar = COOKIES.lock();
    for sc in headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie")).map(|(_, v)| v.as_str()) {
        let mut parts = sc.split(';');
        let Some((name, value)) = parts.next().and_then(|kv| kv.split_once('=')) else { continue };
        let mut c = Cookie { party: party.into(), host: host.clone(), domain_match: false, path: "/".into(), name: name.trim().into(), value: value.trim().into(), secure: false };
        let mut expired = false;
        for a in parts {
            let (k, v) = a.split_once('=').unwrap_or((a, ""));
            match k.trim().to_ascii_lowercase().as_str() {
                "domain" => {
                    let d = v.trim().trim_start_matches('.').to_ascii_lowercase();
                    // only accept the host itself or a parent domain of it
                    if host == d || host.ends_with(&alloc::format!(".{d}")) {
                        c.host = d;
                        c.domain_match = true;
                    }
                }
                "path" => c.path = v.trim().into(),
                "secure" => c.secure = true,
                "max-age" => expired = v.trim().starts_with('-') || v.trim() == "0",
                _ => {}
            }
        }
        jar.retain(|x| !(x.party == c.party && x.host == c.host && x.name == c.name && x.path == c.path));
        if !expired {
            jar.push(c);
        }
        if jar.len() > 600 {
            jar.remove(0);
        }
    }
}

fn cookie_header(url: &str, party: &str) -> Option<String> {
    if third_party(url, party) {
        return None;
    }
    let host = host_of(url);
    let https = url.starts_with("https://");
    let path = split_url(url).1;
    let jar = COOKIES.lock();
    let v: Vec<String> = jar
        .iter()
        .filter(|c| c.party == party && (c.host == host || c.domain_match && host.ends_with(&alloc::format!(".{}", c.host))) && path.starts_with(&c.path) && (!c.secure || https))
        .map(|c| alloc::format!("{}={}", c.name, c.value))
        .collect();
    (!v.is_empty()).then(|| v.join("; "))
}

/// How many cookies a party has set.
pub fn cookie_count(party: &str) -> usize {
    COOKIES.lock().iter().filter(|c| c.party == party).count()
}

/// Forget cookies, cached files and connections: one party's, or everything.
pub fn forget(party: Option<&str>) {
    let gone = |p: &str| party.is_none_or(|x| x == p);
    COOKIES.lock().retain(|c| !gone(&c.party));
    CACHE.lock().retain(|c| !gone(&c.party));
    if let Some(p) = party {
        new_path(p);
    } else {
        http::close_idle();
        crate::net::clear_names();
    }
}

/// A new way through Tor for a party (connections it has open would keep the old one).
pub fn new_path(party: &str) {
    http::close_idle();
    crate::tor::new_circuit(party);
}

/// Forget a party's cached files (reloading a page fetches everything again).
pub fn forget_files(party: &str) {
    CACHE.lock().retain(|c| c.party != party);
}

/// Keep a file that was fetched as a page of its own, for the page showing it.
pub fn keep_file(party: &str, url: &str, content_type: &str, body: Vec<u8>) {
    keep_cached(party, url, content_type, &Arc::new(body), 60_000);
}

/// The last private tab was closed: nothing of what they did is kept.
pub fn forget_private() {
    let gone = |p: &str| p.ends_with(PRIVATE);
    COOKIES.lock().retain(|c| !gone(&c.party));
    CACHE.lock().retain(|c| !gone(&c.party));
    http::close_idle();
    crate::tor::retire(gone);
}

/// Look like a new visitor everywhere: no cookies, no cached files, fresh Tor circuits.
pub fn new_identity() {
    forget(None);
    crate::tor::new_identity();
}

// ---------------------------------------------------------------- cache

struct Cached {
    party: String,
    url: String,
    content_type: String,
    body: Arc<Vec<u8>>,
    /// Good until then (uptime, ms).
    until: u64,
    used: u64,
}

static CACHE: Mutex<Vec<Cached>> = Mutex::new(Vec::new());
const CACHE_BYTES: usize = 24 << 20;

/// How long a response may be used again, in milliseconds.
fn fresh_for(headers: &[(String, String)]) -> u64 {
    let h = |n: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.to_ascii_lowercase());
    match h("cache-control") {
        Some(c) if c.contains("no-store") || c.contains("no-cache") => 0,
        Some(c) => match c.split("max-age=").nth(1) {
            Some(n) => n.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u64>().unwrap_or(0).min(86_400) * 1000,
            None => 5 * 60_000,
        },
        None => 5 * 60_000,
    }
}

fn cached(party: &str, url: &str) -> Option<(String, Arc<Vec<u8>>)> {
    let now = crate::time::uptime_ms();
    let mut c = CACHE.lock();
    c.retain(|e| now < e.until);
    let e = c.iter_mut().find(|e| e.party == party && e.url == url)?;
    e.used = now;
    Some((e.content_type.clone(), e.body.clone()))
}

fn keep_cached(party: &str, url: &str, content_type: &str, body: &Arc<Vec<u8>>, ms: u64) {
    if ms == 0 || body.len() > CACHE_BYTES / 4 {
        return;
    }
    let now = crate::time::uptime_ms();
    let mut c = CACHE.lock();
    c.retain(|e| !(e.party == party && e.url == url));
    let mut size: usize = body.len() + c.iter().map(|e| e.body.len()).sum::<usize>();
    while size > CACHE_BYTES {
        let Some(i) = (0..c.len()).min_by_key(|&i| c[i].used) else { break };
        size -= c.remove(i).body.len();
    }
    c.push(Cached { party: party.into(), url: url.into(), content_type: content_type.into(), body: body.clone(), until: now + ms, used: now });
}

// ---------------------------------------------------------------- fetching

pub struct Fetched {
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub body: Arc<Vec<u8>>,
}

fn base64(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// Undo the compression a body was sent with.
fn decode_body(encoding: Option<&str>, body: Vec<u8>) -> Vec<u8> {
    let unpacked = match encoding.map(|v| v.to_ascii_lowercase()) {
        Some(e) if e.contains("gzip") => crate::formats::gzip::decompress(&body, 32 << 20).map(|(d, _)| d).ok(),
        Some(e) if e.contains("deflate") => miniz_oxide::inflate::decompress_to_vec_zlib(&body).or_else(|_| miniz_oxide::inflate::decompress_to_vec(&body)).ok(),
        _ => None,
    };
    unpacked.unwrap_or(body)
}

/// A request on behalf of a page.
#[derive(Clone)]
pub struct Ask {
    pub url: String,
    pub route: Route,
    /// Whose cookies, cache and circuits it uses (see [`party_of`]).
    pub party: String,
    /// (content type, body) of a form sent with POST.
    pub post: Option<(String, Vec<u8>)>,
    pub referer: Option<String>,
    pub accept: &'static str,
    /// More headers (Range...).
    pub extra: Vec<(String, String)>,
}

impl Ask {
    pub fn new(url: &str, route: Route, party: &str, accept: &'static str) -> Ask {
        Ask { url: url.into(), route, party: party.into(), post: None, referer: None, accept, extra: Vec::new() }
    }
}

/// A response with its body still to come, and the address it came from after redirects.
pub struct Opened {
    pub url: String,
    pub r: http::Incoming,
}
/// The kernel runs on one CPU: a connection handed to another task is never used by two.
unsafe impl Send for Opened {}

/// Ask for a page or file, following redirects and keeping cookies.
pub fn open(ask: &Ask) -> Result<Opened, String> {
    let mut url = upgrade_url(&ask.url).unwrap_or_else(|| ask.url.clone());
    let mut post = ask.post.as_ref();
    for _ in 0..8 {
        let mut headers = alloc::vec![
            ("Accept".to_string(), ask.accept.to_string()),
            ("Accept-Encoding".to_string(), "gzip, deflate".to_string()),
            ("Accept-Language".to_string(), "en-US,en;q=0.8".to_string()),
            // An honest, identical-for-everyone browser identity (sites such as Wikipedia block
            // clients that claim to be a mainstream browser but don't behave like one).
            ("User-Agent".to_string(), alloc::format!("Mozilla/5.0 (compatible; GHOST-Browser/{}; +https://ghost-os-two.vercel.app)", crate::VERSION.split('.').take(2).collect::<Vec<_>>().join("."))),
        ];
        if let Some(c) = cookie_header(&url, &ask.party) {
            headers.push(("Cookie".into(), c));
        }
        if let Some(r) = &ask.referer {
            if r.starts_with("https://") == url.starts_with("https://") {
                headers.push(("Referer".into(), r.split('#').next().unwrap_or(r).into()));
            }
        }
        if let Some((ct, _)) = post {
            headers.push(("Content-Type".into(), ct.clone()));
        }
        headers.extend(ask.extra.iter().filter(|x| !x.0.is_empty()).cloned());
        let method = if post.is_some() { "POST" } else { "GET" };
        let mut r = http::open(&Request { method, url: &url, headers, body: post.map(|p| p.1.as_slice()), route: ask.route, isolation: &ask.party, max: usize::MAX })?;
        store_cookies(&url, &ask.party, &r.headers);
        if matches!(r.status, 301 | 302 | 303 | 307 | 308) {
            let loc = r.header("location").ok_or("redirect without a location")?;
            url = resolve(&url, loc);
            url = upgrade_url(&url).unwrap_or(url);
            if r.status != 307 && r.status != 308 {
                post = None;
            }
            r.skip();
            continue;
        }
        return Ok(Opened { url, r });
    }
    Err("the site redirected too many times".into())
}

/// Read a whole body (at most `max` bytes), decompressed.
pub fn read_all(o: &mut Opened, max: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::with_capacity(o.r.total.unwrap_or(0).min(max));
    while o.r.read(&mut body)? {
        if body.len() > max {
            return Err("the file is too large".into());
        }
        crate::task::maybe_yield();
    }
    Ok(decode_body(o.r.header("content-encoding"), body))
}

/// Fetch a style sheet or picture (from the cache if it's still good).
fn fetch(ask: &Ask, max: usize) -> Result<Fetched, String> {
    if let Some(data) = ask.url.strip_prefix("data:") {
        let (meta, payload) = data.split_once(',').ok_or("malformed data: URL")?;
        let body = if meta.ends_with(";base64") { base64(payload) } else { percent_decode(payload) };
        return Ok(Fetched { url: ask.url.clone(), status: 200, content_type: meta.split(';').next().unwrap_or("text/plain").into(), body: Arc::new(body) });
    }
    if let Some((content_type, body)) = cached(&ask.party, &ask.url) {
        return Ok(Fetched { url: ask.url.clone(), status: 200, content_type, body });
    }
    let mut o = open(ask)?;
    let body = Arc::new(read_all(&mut o, max)?);
    let content_type = o.r.header("content-type").unwrap_or("").to_ascii_lowercase();
    if o.r.status == 200 {
        keep_cached(&ask.party, &ask.url, &content_type, &body, fresh_for(&o.r.headers));
    }
    Ok(Fetched { url: o.url, status: o.r.status, content_type, body })
}

/// The same work on many things, a few at a time, each as a background task. Dropping the crew
/// stops it.
pub struct Crew<T> {
    tasks: Vec<crate::task::Handle>,
    done: Arc<Mutex<Vec<(usize, T)>>>,
    left: Arc<AtomicUsize>,
}

impl<T: Send + 'static> Crew<T> {
    pub fn start<J: Send + 'static>(name: &str, hands: usize, jobs: Vec<J>, work: impl Fn(J) -> T + Send + Sync + 'static) -> Crew<T> {
        let left = Arc::new(AtomicUsize::new(jobs.len()));
        let done = Arc::new(Mutex::new(Vec::new()));
        let hands = hands.min(jobs.len());
        let jobs: Arc<Mutex<VecDeque<(usize, J)>>> = Arc::new(Mutex::new(jobs.into_iter().enumerate().collect()));
        let work = Arc::new(work);
        let tasks = (0..hands)
            .map(|_| {
                let (jobs, done, left, work) = (jobs.clone(), done.clone(), left.clone(), work.clone());
                crate::task::spawn(name, move || {
                    while !crate::task::cancelled() {
                        let Some((i, j)) = jobs.lock().pop_front() else { break };
                        let r = work(j);
                        done.lock().push((i, r));
                        left.fetch_sub(1, Ordering::Relaxed);
                    }
                })
            })
            .collect();
        Crew { tasks, done, left }
    }

    /// Finished results since the last call, with each job's place in the list.
    pub fn take(&self) -> Vec<(usize, T)> {
        core::mem::take(&mut *self.done.lock())
    }

    /// Jobs not finished yet.
    pub fn left(&self) -> usize {
        self.left.load(Ordering::Relaxed)
    }
}

impl<T> Drop for Crew<T> {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.cancel();
        }
    }
}

/// Bytes to text: UTF-8, falling back to Latin-1.
pub fn to_text(b: &[u8]) -> String {
    match core::str::from_utf8(b) {
        Ok(s) => s.into(),
        Err(_) => {
            let lossy = String::from_utf8_lossy(b);
            if lossy.matches('\u{FFFD}').count() > b.len() / 50 {
                b.iter().map(|&c| c as char).collect()
            } else {
                lossy.into_owned()
            }
        }
    }
}

// ---------------------------------------------------------------- documents

pub struct Document {
    pub url: String,
    pub title: String,
    pub dom: html::Dom,
    pub sheets: Vec<css::Sheet>,
    pub styles: Vec<css::Style>,
    pub images: Vec<layout::ImageSlot>,
    pub page: layout::Page,
    pub background: u32,
    pub width: i32,
    pub via_tor: bool,
    /// The exit relay it came through.
    pub exit: String,
    /// Ads and trackers the content blocker kept off this page.
    pub blocked: u32,
    /// Pictures still to fetch: (place in `images`, address). See [`Document::fetch_images`].
    pub wanted: Vec<(usize, String)>,
    /// The page itself, not a message that it couldn't be opened.
    pub ok: bool,
    /// Pictures came in that change the layout.
    stale: bool,
}

/// Style sheets fetched for one page, side by side with this many others; and pictures.
const MAX_SHEETS: usize = 24;
const MAX_IMAGES: usize = 80;
const HANDS: usize = 6;
/// Style sheets read at most (a few sites send megabytes of them).
const MAX_CSS: usize = 3 << 20;

/// A decoded picture on its way into a page.
pub struct Picture {
    w: i32,
    h: i32,
    frames: Vec<(Vec<u32>, u32)>,
}

impl Document {
    /// Parse HTML, fetch its style sheets and lay the page out. Its pictures come after
    /// ([`Document::fetch_images`]), so the text can be read already.
    pub fn build(url: &str, html_src: &str, route: Route, party: &str, width: i32, status: &mut dyn FnMut(&str)) -> Document {
        let t0 = crate::time::uptime_ms();
        let dom = html::parse(html_src);
        // in a background load, let the desktop run between the heavy steps
        crate::task::maybe_yield();
        let base = dom.find("base").and_then(|b| dom.attr(b, "href")).map(|h| resolve(url, h)).unwrap_or_else(|| url.to_string());
        let title = dom.find("title").map(|t| dom.text(t).split_whitespace().collect::<Vec<_>>().join(" ")).filter(|t| !t.is_empty()).unwrap_or_else(|| host_of(url));
        let mut blocked = 0u32;
        // style sheets in document order: their text, or a place for one being fetched
        let mut texts: Vec<Option<String>> = Vec::new();
        let mut jobs: Vec<(usize, Ask)> = Vec::new();
        for n in 0..dom.nodes.len() {
            let tag = dom.tag(n);
            if tag == "style" {
                texts.push(Some(dom.text(n)));
            } else if tag == "link" && dom.attr(n, "rel").is_some_and(|r| r.to_ascii_lowercase().split_whitespace().any(|x| x == "stylesheet")) && jobs.len() < MAX_SHEETS {
                let media = dom.attr(n, "media").unwrap_or("all").to_ascii_lowercase();
                if media.contains("print") && !media.contains("screen") {
                    continue;
                }
                let href = resolve(&base, dom.attr(n, "href").unwrap_or(""));
                if blocker::should_block(&href, url, blocker::Kind::Stylesheet) {
                    blocked += 1;
                    continue;
                }
                let mut ask = Ask::new(&href, route, party, "text/css,*/*;q=0.1");
                ask.referer = Some(url.into());
                jobs.push((texts.len(), ask));
                texts.push(None);
            }
        }
        if !jobs.is_empty() {
            let n = jobs.len();
            status(&alloc::format!("Loading {n} style sheet{}", if n == 1 { "" } else { "s" }));
            let crew = Crew::start("style sheet", HANDS, jobs, |(at, ask)| (at, fetch(&ask, 4 << 20).ok().filter(|f| f.status == 200).map(|f| to_text(&f.body))));
            // (a style sheet that takes forever isn't worth the wait)
            let patience = if route == Route::Tor { 20_000 } else { 8_000 };
            crate::net::wait_until(patience, || {
                for (_, (at, text)) in crew.take() {
                    texts[at] = text;
                }
                (crew.left() == 0).then_some(())
            });
            for (_, (at, text)) in crew.take() {
                texts[at] = text;
            }
        }
        let t1 = crate::time::uptime_ms();
        let mut sheets = alloc::vec![css::Sheet::parse(css::UA, width, 0)];
        let mut order = 100_000;
        let mut size = 0;
        for src in texts.into_iter().flatten() {
            size += src.len();
            if size > MAX_CSS {
                break;
            }
            sheets.push(css::Sheet::parse(&src, width, order));
            order += 100_000;
            crate::task::maybe_yield();
        }
        // the content blocker's element hiding comes last, so it wins
        let hide = blocker::hiding_css(url, &dom);
        if !hide.is_empty() {
            sheets.push(css::Sheet::parse(&hide, width, order));
        }
        let styles = css::compute(&dom, &sheets, width);
        crate::task::maybe_yield();
        let background = layout::page_background(&dom, &styles).unwrap_or(0xFFFFFF);
        let mut images = Vec::new();
        let page = layout::layout(&dom, &styles, &mut images, width);
        let mut wanted = Vec::new();
        for (i, slot) in images.iter_mut().enumerate() {
            if slot.src.is_empty() || slot.src.ends_with(".svg") || slot.src.starts_with("data:image/svg") {
                continue;
            }
            let full = resolve(&base, &slot.src);
            if blocker::should_block(&full, url, blocker::Kind::Image) {
                slot.blocked = true;
                blocked += 1;
            } else if wanted.len() < MAX_IMAGES {
                wanted.push((i, full));
            }
        }
        crate::private_log!("browser: {} laid out: {} nodes, {} KB of styles; styles {} ms, layout {} ms, {} pictures to come", host_of(url), dom.nodes.len(), size / 1024, t1 - t0, crate::time::uptime_ms() - t1, wanted.len());
        Document { url: url.into(), title, dom, sheets, styles, images, page, background, width, via_tor: route == Route::Tor, exit: String::new(), blocked, wanted, ok: true, stale: false }
    }

    /// Start fetching the page's pictures; hand what arrives to [`Document::add_images`].
    pub fn fetch_images(&mut self, party: &str) -> Option<Crew<(usize, Option<Picture>)>> {
        if self.wanted.is_empty() {
            return None;
        }
        let route = if self.via_tor { Route::Tor } else { Route::Direct };
        let jobs = core::mem::take(&mut self.wanted)
            .into_iter()
            .map(|(i, u)| {
                let mut ask = Ask::new(&u, route, party, "image/webp,image/png,image/jpeg,image/gif,image/*;q=0.8");
                ask.referer = Some(self.url.clone());
                (i, ask)
            })
            .collect();
        Some(Crew::start("picture", HANDS, jobs, |(i, ask)| (i, picture(&ask))))
    }

    /// Put pictures into the page. True if something on it changed.
    pub fn add_images(&mut self, got: Vec<(usize, (usize, Option<Picture>))>) -> bool {
        let mut changed = false;
        for (_, (i, p)) in got {
            let (Some(mut p), Some(slot)) = (p, self.images.get_mut(i)) else { continue };
            changed = true;
            self.stale |= slot.w == 0;
            (slot.w, slot.h) = (p.w, p.h);
            slot.px = Some(p.frames[0].0.clone());
            if p.frames.len() > 1 {
                slot.next_at = crate::time::uptime_ms() + p.frames[0].1 as u64;
                slot.anim = core::mem::take(&mut p.frames);
            }
        }
        changed
    }

    /// Lay the page out again if pictures changed what goes where. Returns whether it did.
    pub fn settle(&mut self) -> bool {
        if !core::mem::take(&mut self.stale) {
            return false;
        }
        self.page = layout::layout(&self.dom, &self.styles, &mut self.images, self.width);
        true
    }

    /// Re-run layout for a new width (window resized).
    pub fn relayout(&mut self, width: i32) {
        if width == self.width {
            return;
        }
        self.width = width;
        self.stale = false;
        self.styles = css::compute(&self.dom, &self.sheets, width);
        self.page = layout::layout(&self.dom, &self.styles, &mut self.images, width);
    }
}

/// Fetch and decode one picture.
fn picture(ask: &Ask) -> Option<Picture> {
    let f = fetch(ask, 8 << 20).ok()?;
    // pictures are large once decoded: leave the rest of the system room
    let (used, total) = crate::heap::stats();
    if f.status != 200 || used > total / 4 * 3 {
        return None;
    }
    crate::task::maybe_yield();
    let mut a = crate::formats::image::decode_anim(&f.body).ok()?;
    crate::task::maybe_yield();
    let (w, h) = (a.w as i32, a.h as i32);
    // animations play when small enough to keep every frame around
    if a.frames.len() > 1 && w as u64 * h as u64 * a.frames.len() as u64 > 8_000_000 {
        a.frames.truncate(1);
    }
    Some(Picture { w, h, frames: a.frames })
}

/// A page of our own with a headline and a few lines of HTML.
fn notice(title: &str, body: &str) -> String {
    let (bg, fg, dim, accent) = colors();
    alloc::format!(
        "<html><head><title>{title}</title><style>body{{background:#{bg:06x};color:#{fg:06x};font-family:sans-serif;margin:0}}.w{{max-width:620px;margin:0 auto;padding:80px 20px}}h1{{font-size:28px}}p{{color:#{dim:06x}}}b{{color:#{fg:06x}}}a{{color:#{accent:06x}}}</style></head><body><div class=w><h1>{title}</h1>{body}</div></body></html>"
    )
}

/// Background, text, quiet text and accent of the desktop's theme.
fn colors() -> (u32, u32, u32, u32) {
    let t = crate::ui::theme::Theme::current();
    (t.surface & 0xFF_FFFF, t.text & 0xFF_FFFF, t.dim & 0xFF_FFFF, t.accent & 0xFF_FFFF)
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('\'', "&#39;")
}

pub fn error_page(url: &str, why: &str) -> String {
    notice("Can't open this page", &alloc::format!("<p><b>{}</b></p><p>{}</p><p><a href='{}'>Try again</a></p>", escape(url), escape(why), escape(url)))
}
