//! The web engine behind the Browser app: loading (HTTP/HTTPS, direct or through Tor, cookies,
//! redirects, gzip), HTML parsing, CSS, layout. No JavaScript.

pub mod blocker;
pub mod css;
pub mod html;
pub mod layout;

use crate::net::http::{self, Request, Response, Route};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

pub const HOME: &str = "about:home";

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
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('\'', "&#39;");
    alloc::format!(
        "<html><head><title>Not secure</title></head><body style='font-family:sans-serif;margin:48px auto;max-width:640px'>\
<h2>This site doesn't offer a secure connection</h2>\
<p>HTTPS-only mode tried <b>{}</b> over HTTPS and couldn't connect ({}).</p>\
<p>Over plain HTTP, anyone on the way (including a Tor exit relay) could read or change what you send and see.</p>\
<p><a href='about:allow-http?{}'>Continue to the HTTP site</a> &nbsp; (allowed for this site until GH.OS.T restarts)</p></body></html>",
        esc(&host_of(url)),
        esc(why),
        esc(url)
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

/// Whether a request to `url` from a page of site `party` is third-party (no cookies then).
fn third_party(url: &str, party: &str) -> bool {
    !party.is_empty() && site_of(&host_of(url)) != party
}

fn store_cookies(url: &str, party: &str, r: &Response) {
    if third_party(url, party) {
        return;
    }
    let host = host_of(url);
    let mut jar = COOKIES.lock();
    for sc in r.headers_all("set-cookie") {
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

pub fn clear_cookies() {
    COOKIES.lock().clear();
}

// ---------------------------------------------------------------- fetching

pub struct Fetched {
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub headers: Vec<(String, String)>,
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

fn decode_body(r: &Response) -> Vec<u8> {
    match r.header("content-encoding").map(|v| v.to_ascii_lowercase()) {
        Some(e) if e.contains("gzip") => crate::formats::gzip::decompress(&r.body, 32 << 20).map(|(d, _)| d).unwrap_or_else(|_| r.body.clone()),
        Some(e) if e.contains("deflate") => miniz_oxide::inflate::decompress_to_vec_zlib(&r.body).or_else(|_| miniz_oxide::inflate::decompress_to_vec(&r.body)).unwrap_or_else(|_| r.body.clone()),
        _ => r.body.clone(),
    }
}

/// Fetch a URL (following redirects, keeping cookies). `post` = (content type, body).
/// `party` is the site of the page asking (the tab's site): cookies live in that site's jar,
/// third-party requests get none, and through Tor its requests share that site's circuits.
pub fn fetch(url: &str, route: Route, party: &str, post: Option<(&str, &[u8])>, referer: Option<&str>, accept: &str, max: usize) -> Result<Fetched, String> {
    if let Some(data) = url.strip_prefix("data:") {
        let (meta, payload) = data.split_once(',').ok_or("malformed data: URL")?;
        let body = if meta.ends_with(";base64") { base64(payload) } else { percent_decode(payload) };
        return Ok(Fetched { url: url.into(), status: 200, content_type: meta.split(';').next().unwrap_or("text/plain").into(), body, headers: Vec::new() });
    }
    let mut url = upgrade_url(url).unwrap_or_else(|| url.to_string());
    let mut post = post;
    for _ in 0..8 {
        let mut headers = alloc::vec![
            ("Accept".to_string(), accept.to_string()),
            ("Accept-Encoding".to_string(), "gzip, deflate".to_string()),
            ("Accept-Language".to_string(), "en-US,en;q=0.8".to_string()),
            // An honest, identical-for-everyone browser identity (sites such as Wikipedia block
            // clients that claim to be a mainstream browser but don't behave like one).
            ("User-Agent".to_string(), alloc::format!("Mozilla/5.0 (compatible; GHOST-Browser/{}; +https://ghost-os-two.vercel.app)", crate::VERSION.split('.').take(2).collect::<Vec<_>>().join("."))),
        ];
        if let Some(c) = cookie_header(&url, party) {
            headers.push(("Cookie".into(), c));
        }
        if let Some(r) = referer {
            if r.starts_with("https://") == url.starts_with("https://") {
                headers.push(("Referer".into(), r.split('#').next().unwrap_or(r).into()));
            }
        }
        if let Some((ct, _)) = post {
            headers.push(("Content-Type".into(), ct.into()));
        }
        let method = if post.is_some() { "POST" } else { "GET" };
        let r = http::request(&Request { method, url: &url, headers, body: post.map(|p| p.1), route, isolation: party, max }, &mut |_, _| {})?;
        store_cookies(&url, party, &r);
        if matches!(r.status, 301 | 302 | 303 | 307 | 308) {
            let loc = r.header("location").ok_or("redirect without a location")?;
            url = resolve(&url, loc);
            url = upgrade_url(&url).unwrap_or(url);
            if r.status != 307 && r.status != 308 {
                post = None;
            }
            continue;
        }
        let body = decode_body(&r);
        let content_type = r.header("content-type").unwrap_or("").to_ascii_lowercase();
        return Ok(Fetched { url, status: r.status, content_type, body, headers: r.headers });
    }
    Err("the site redirected too many times".into())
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
    pub secure: bool,
    pub via_tor: bool,
    /// Ads and trackers the content blocker kept off this page.
    pub blocked: u32,
}

impl Document {
    /// Parse HTML and fetch its stylesheets and images. `status` is told what's happening.
    pub fn build(url: &str, html_src: &str, route: Route, width: i32, status: &mut dyn FnMut(&str)) -> Document {
        let dom = html::parse(html_src);
        let party = site_of(&host_of(url));
        // in a background load, let the desktop run between the heavy steps
        crate::task::maybe_yield();
        let base = dom.find("base").and_then(|b| dom.attr(b, "href")).map(|h| resolve(url, h)).unwrap_or_else(|| url.to_string());
        let title = dom.find("title").map(|t| dom.text(t).split_whitespace().collect::<Vec<_>>().join(" ")).filter(|t| !t.is_empty()).unwrap_or_else(|| host_of(url));
        let mut sheets = alloc::vec![css::Sheet::parse(css::UA, width, 0)];
        let mut order = 100_000;
        // stylesheets in document order
        let mut fetched_css = 0;
        let mut blocked = 0u32;
        for n in 0..dom.nodes.len() {
            let tag = dom.tag(n);
            let src = if tag == "style" {
                Some(dom.text(n))
            } else if tag == "link" && dom.attr(n, "rel").is_some_and(|r| r.to_ascii_lowercase().split_whitespace().any(|x| x == "stylesheet")) && fetched_css < 8 {
                let media = dom.attr(n, "media").unwrap_or("all").to_ascii_lowercase();
                if media.contains("print") && !media.contains("screen") {
                    None
                } else {
                    fetched_css += 1;
                    let href = resolve(&base, dom.attr(n, "href").unwrap_or(""));
                    if blocker::should_block(&href, url, blocker::Kind::Stylesheet) {
                        blocked += 1;
                        None
                    } else {
                        status(&alloc::format!("Loading style sheet {}", host_of(&href)));
                        fetch(&href, route, &party, None, Some(url), "text/css,*/*;q=0.1", 4 << 20).ok().filter(|f| f.status == 200).map(|f| to_text(&f.body))
                    }
                }
            } else {
                None
            };
            if let Some(src) = src {
                sheets.push(css::Sheet::parse(&src, width, order));
                order += 100_000;
                crate::task::maybe_yield();
            }
        }
        // the content blocker's element hiding comes last, so it wins
        let hide = blocker::hiding_css(url, &dom);
        if !hide.is_empty() {
            sheets.push(css::Sheet::parse(&hide, width, order));
        }
        let styles = css::compute(&dom, &sheets, width);
        crate::task::maybe_yield();
        let background = layout::page_background(&dom, &styles).unwrap_or(0xFFFFFF);
        let mut doc = Document { url: url.into(), title, dom, sheets, styles, images: Vec::new(), page: layout::Page { items: Vec::new(), height: 0, width, links: Vec::new(), fields: Vec::new(), anchors: Vec::new() }, background, width, secure: url.starts_with("https://") || url.starts_with("about:"), via_tor: route == Route::Tor, blocked };
        // first layout discovers the images; load them, then lay out again with real sizes
        doc.page = layout::layout(&doc.dom, &doc.styles, &mut doc.images, width);
        crate::task::maybe_yield();
        let mut loaded = 0;
        for i in 0..doc.images.len() {
            if loaded >= 40 {
                break;
            }
            let src = doc.images[i].src.clone();
            if src.is_empty() || src.ends_with(".svg") || src.starts_with("data:image/svg") {
                continue;
            }
            let full = resolve(&base, &src);
            if blocker::should_block(&full, url, blocker::Kind::Image) {
                doc.images[i].blocked = true;
                doc.blocked += 1;
                continue;
            }
            status(&alloc::format!("Loading image {} of {}", i + 1, doc.images.len().min(40)));
            loaded += 1;
            if let Ok(f) = fetch(&full, route, &party, None, Some(url), "image/webp,image/png,image/jpeg,image/gif,image/*;q=0.8", 6 << 20) {
                if let Ok(mut a) = crate::formats::image::decode_anim(&f.body) {
                    let slot = &mut doc.images[i];
                    slot.w = a.w as i32;
                    slot.h = a.h as i32;
                    slot.px = Some(a.frames[0].0.clone());
                    // animations play when small enough to keep every frame around
                    if a.frames.len() > 1 && (a.w as u64 * a.h as u64 * a.frames.len() as u64) <= 8_000_000 {
                        slot.next_at = crate::time::uptime_ms() + a.frames[0].1 as u64;
                        slot.anim = core::mem::take(&mut a.frames);
                    }
                }
            }
            crate::task::maybe_yield();
        }
        if loaded > 0 {
            doc.page = layout::layout(&doc.dom, &doc.styles, &mut doc.images, width);
        }
        doc
    }

    /// Re-run layout for a new width (window resized).
    pub fn relayout(&mut self, width: i32) {
        if width == self.width {
            return;
        }
        self.width = width;
        self.styles = css::compute(&self.dom, &self.sheets, width);
        self.page = layout::layout(&self.dom, &self.styles, &mut self.images, width);
    }
}

/// The built-in start page.
pub fn home_page(tor: bool) -> String {
    let tor_line = if tor {
        "<p class=t>Pages load through <b>Tor</b>: sites see a Tor exit relay, not your IP address. Turn this off with the onion button in the toolbar.</p>"
    } else {
        "<p class=t>Tor is <b>off</b>: sites see your real IP address. Turn it on with the onion button in the toolbar.</p>"
    };
    let accent = crate::settings::ACCENTS[crate::settings::get("accent") as usize % crate::settings::ACCENTS.len()].1 & 0xFF_FFFF;
    alloc::format!(
        "<html><head><title>New tab</title><style>
body{{background:#0b1118;color:#cfefff;margin:0;font-family:sans-serif}}
.wrap{{max-width:640px;margin:0 auto;padding:70px 20px}}
h1{{font-size:44px;color:#{accent:06x};margin:0 0 6px}}
.sub{{color:#86a3b4;margin:0 0 28px}}
input{{width:440px}}
.t{{color:#86a3b4;font-size:14px;margin-top:22px}}
a{{color:#{accent:06x}}}
ul{{padding-left:22px}} li{{margin:6px 0}}
</style></head><body><div class=wrap>
<h1>GH.OS.T</h1><p class=sub>Search privately with DuckDuckGo, or type an address.</p>
<form action='https://html.duckduckgo.com/html/' method=get><input name=q placeholder='Search the web'> <input type=submit value='Search'></form>
{tor_line}
<ul>
<li><a href='https://en.wikipedia.org/wiki/Special:Random'>A random Wikipedia article</a></li>
<li><a href='https://lite.cnn.com/'>CNN Lite (text news)</a></li>
<li><a href='https://text.npr.org/'>NPR text-only news</a></li>
<li><a href='https://check.torproject.org/'>Am I using Tor?</a></li>
<li><a href='https://ghost-os-two.vercel.app/'>GH.OS.T website</a></li>
</ul>
<p class=t>This browser doesn't run JavaScript, so some sites won't work. It shows simple and text-based sites best.</p>
</div></body></html>"
    )
}

pub fn error_page(url: &str, why: &str) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    alloc::format!(
        "<html><head><title>Can't open this page</title><style>body{{background:#0b1118;color:#cfefff;font-family:sans-serif;margin:0}}.w{{max-width:620px;margin:0 auto;padding:80px 20px}}h1{{font-size:28px}}.u{{color:#86a3b4}}</style></head><body><div class=w><h1>Can't open this page</h1><p class=u>{}</p><p>{}</p></div></body></html>",
        esc(url),
        esc(why)
    )
}
