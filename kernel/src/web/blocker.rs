//! Content blocking: EasyList (ads) and EasyPrivacy (trackers), built into GH.OS.T (fetched at
//! build time by tools/filters), in Adblock Plus filter syntax.
//!
//! * Network filters decide whether a page may load a resource: `||host^` domain anchors,
//!   `|` start and end anchors, `*` wildcards, `^` separators, `@@` exceptions and the options
//!   that matter without JavaScript (third-party / first-party, resource types, `domain=`,
//!   `important`). Rules whose options GH.OS.T can't honour (csp=, redirect=, popup, ...) are
//!   left out rather than applied wrongly.
//! * Element hiding (`##selector`) becomes a stylesheet of `display: none` rules for the page:
//!   site-specific selectors, plus generic ones whose class or id occurs on the page. Only
//!   selectors GH.OS.T's CSS engine matches exactly are used (no :not(), no prefix/suffix
//!   attribute tests yet), so nothing is hidden by mistake.
//!
//! Rules are indexed by domain (for `||host` filters) and by a token of their text (for the
//! rest), so each request checks a handful of candidates, like uBlock Origin. The lists are
//! parsed the first time a page needs them, in that page's background task.

use super::html::Dom;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

static EASYLIST: &[u8] = include_bytes!("../../data/easylist.txt.deflate");
static EASYPRIVACY: &[u8] = include_bytes!("../../data/easyprivacy.txt.deflate");

/// What a page is loading (the filter options' resource types).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Document,
    Stylesheet,
    Image,
    Script,
    Xhr,
    Subdocument,
    Font,
    Media,
    Other,
}

impl Kind {
    fn bit(self) -> u16 {
        1 << self as u16
    }
}

/// Which list a rule came from (each can be switched off in Settings).
const ADS: u8 = 0;
const TRACKERS: u8 = 1;

struct NetRule {
    /// Lowercase pattern: '*' wildcard, '^' separator.
    pattern: Vec<u8>,
    host_anchor: bool,
    start_anchor: bool,
    end_anchor: bool,
    exception: bool,
    important: bool,
    /// 0 any, 1 third-party only, 2 first-party only.
    party: u8,
    /// Resource types it applies to (0 = all but documents).
    types: u16,
    /// (domain, included) for `domain=` (the page's domain).
    domains: Vec<(String, bool)>,
    list: u8,
    /// Exception modifiers for element hiding on the pages it matches.
    elemhide: bool,
    generichide: bool,
}

struct Engine {
    rules: Vec<NetRule>,
    /// (hash of a `||` rule's domain, rule)
    by_domain: Vec<(u64, u32)>,
    /// (hash of a token in the rule, rule)
    by_token: Vec<(u64, u32)>,
    /// Rules with no usable token: checked for every request.
    always: Vec<u32>,
    /// Element hiding: (hash of the class or id it needs, selector index)
    generic: Vec<(u64, u32)>,
    /// (hash of a domain, selector index) for site-specific hiding
    specific: Vec<(u64, u32)>,
    /// Selectors, their excluded domains, and their list.
    selectors: Vec<(String, Vec<String>, u8)>,
    /// `#@#` exceptions: (selector, domains it's unhidden on; empty = everywhere)
    unhide: Vec<(String, Vec<String>)>,
}

static ENGINE: Mutex<Option<Arc<Engine>>> = Mutex::new(None);
static BUILDING: AtomicBool = AtomicBool::new(false);
/// Requests blocked since boot.
static BLOCKED: AtomicU32 = AtomicU32::new(0);

fn hash(s: &[u8]) -> u64 {
    // FNV-1a
    let mut h: u64 = 0xCBF2_9CE4_8422_2325;
    for &b in s {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01B3);
    }
    h
}

fn is_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'%'
}

/// '^' matches anything but a letter, digit, '_', '-', '.' or '%' (and the end of the URL).
fn is_sep(b: u8) -> bool {
    !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'%'))
}

/// Match pattern `p` at the start of `s` ('*' any run, '^' a separator or the end).
fn glob(p: &[u8], s: &[u8], end_anchor: bool) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pi < p.len() {
            let c = p[pi];
            if c == b'*' {
                star = Some((pi, si));
                pi += 1;
                continue;
            }
            if si < s.len() && (c == s[si] || c == b'^' && is_sep(s[si])) {
                pi += 1;
                si += 1;
                continue;
            }
            if c == b'^' && si == s.len() {
                pi += 1;
                continue;
            }
        } else if !end_anchor || si == s.len() {
            return true;
        }
        match star {
            Some((sp, ss)) if ss < s.len() => {
                pi = sp + 1;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            _ => return false,
        }
    }
}

fn host_of(url: &[u8]) -> (usize, usize) {
    let start = url.windows(3).position(|w| w == b"://").map(|i| i + 3).unwrap_or(0);
    let mut end = start;
    while end < url.len() && !matches!(url[end], b'/' | b'?' | b'#' | b':') {
        end += 1;
    }
    (start, end)
}

/// The domain and its parents: "a.b.example.com" -> that, "b.example.com", "example.com", "com".
fn suffixes(host: &str) -> impl Iterator<Item = &str> {
    core::iter::once(host).chain(host.match_indices('.').map(move |(i, _)| &host[i + 1..]))
}

fn domain_matches(page_host: &str, d: &str) -> bool {
    page_host == d || page_host.len() > d.len() && page_host.ends_with(d) && page_host.as_bytes()[page_host.len() - d.len() - 1] == b'.'
}

impl NetRule {
    fn matches_url(&self, url: &[u8]) -> bool {
        if self.start_anchor {
            return glob(&self.pattern, url, self.end_anchor);
        }
        if self.host_anchor {
            let (hs, he) = host_of(url);
            let mut i = hs;
            while i < he {
                if (i == hs || url[i - 1] == b'.') && glob(&self.pattern, &url[i..], self.end_anchor) {
                    return true;
                }
                i += 1;
            }
            return false;
        }
        // unanchored: anywhere (start where the first literal character occurs)
        let first = self.pattern.iter().copied().find(|&c| c != b'*');
        (0..url.len()).any(|i| first.is_none_or(|c| c == b'^' || url[i] == c) && glob(&self.pattern, &url[i..], self.end_anchor))
    }

    fn applies(&self, kind: Kind, third: bool, page_host: &str) -> bool {
        if self.types != 0 && self.types & kind.bit() == 0 {
            return false;
        }
        if self.types == 0 && kind == Kind::Document {
            return false;
        }
        if self.party == 1 && !third || self.party == 2 && third {
            return false;
        }
        if !self.domains.is_empty() {
            let mut included = !self.domains.iter().any(|d| d.1);
            for (d, inc) in &self.domains {
                if domain_matches(page_host, d) {
                    included = *inc;
                    if !inc {
                        break;
                    }
                }
            }
            if !included {
                return false;
            }
        }
        true
    }
}

/// Parse a network filter (after any `@@`). None: a comment, a regex or unsupported options.
fn parse_net(line: &str, list: u8) -> Option<NetRule> {
    let (exception, body) = match line.strip_prefix("@@") {
        Some(b) => (true, b),
        None => (false, line),
    };
    if body.starts_with('/') && body.len() > 2 && body.ends_with('/') {
        return None; // regular expressions: not supported
    }
    let (pat, opts) = match body.rfind('$') {
        Some(i) if !body[i + 1..].contains('/') => (&body[..i], Some(&body[i + 1..])),
        _ => (body, None),
    };
    let mut r = NetRule { pattern: Vec::new(), host_anchor: false, start_anchor: false, end_anchor: false, exception, important: false, party: 0, types: 0, domains: Vec::new(), list, elemhide: false, generichide: false };
    let (mut neg_types, mut pos_types) = (0u16, 0u16);
    for o in opts.unwrap_or("").split(',').filter(|o| !o.is_empty()) {
        let o = o.trim().to_ascii_lowercase();
        let (neg, name) = match o.strip_prefix('~') {
            Some(n) => (true, n),
            None => (false, o.as_str()),
        };
        let ty = match name {
            "script" => Some(Kind::Script),
            "image" => Some(Kind::Image),
            "stylesheet" | "css" => Some(Kind::Stylesheet),
            "xmlhttprequest" | "xhr" => Some(Kind::Xhr),
            "subdocument" | "frame" => Some(Kind::Subdocument),
            "font" => Some(Kind::Font),
            "media" => Some(Kind::Media),
            "document" | "doc" => Some(Kind::Document),
            "other" | "object" | "ping" | "websocket" | "webrtc" => Some(Kind::Other),
            _ => None,
        };
        if let Some(t) = ty {
            if neg {
                neg_types |= t.bit();
            } else {
                pos_types |= t.bit();
            }
            continue;
        }
        match name {
            "third-party" | "3p" => r.party = if neg { 2 } else { 1 },
            "first-party" | "1p" => r.party = if neg { 1 } else { 2 },
            "important" => r.important = true,
            "match-case" => {}
            "elemhide" | "ehide" if exception => r.elemhide = true,
            "generichide" | "ghide" if exception => r.generichide = true,
            _ => {
                if let Some(list) = name.strip_prefix("domain=").or_else(|| name.strip_prefix("from=")) {
                    for d in list.split('|').filter(|d| !d.is_empty()) {
                        match d.strip_prefix('~') {
                            Some(x) => r.domains.push((x.into(), false)),
                            None => r.domains.push((d.into(), true)),
                        }
                    }
                } else {
                    return None; // popup, csp=, redirect=, removeparam=, ...: not for GH.OS.T
                }
            }
        }
    }
    r.types = if pos_types != 0 { pos_types & !neg_types } else if neg_types != 0 { 0x1FF & !neg_types & !Kind::Document.bit() } else { 0 };
    let mut p = pat.to_ascii_lowercase();
    if let Some(rest) = p.strip_prefix("||") {
        r.host_anchor = true;
        p = rest.into();
    } else if let Some(rest) = p.strip_prefix('|') {
        r.start_anchor = true;
        p = rest.into();
    }
    if let Some(rest) = p.strip_suffix('|') {
        r.end_anchor = true;
        p = rest.into();
    }
    if p.is_empty() && r.domains.is_empty() && !r.elemhide && !r.generichide {
        return None;
    }
    r.pattern = p.into_bytes();
    Some(r)
}

/// A selector GH.OS.T's CSS engine matches exactly (no pseudo-classes, only `=` attribute tests).
fn simple_selector(sel: &str) -> bool {
    !sel.is_empty() && !sel.contains(':') && !sel.contains('(') && !["^=", "$=", "*=", "~=", "|=", "\\"].iter().any(|op| sel.contains(op)) && sel.len() < 200
}

/// The class or id a generic selector needs on the page (its first one).
fn selector_key(sel: &str) -> Option<&str> {
    let b = sel.as_bytes();
    let i = b.iter().position(|&c| c == b'.' || c == b'#')?;
    let st = i + 1;
    let mut e = st;
    while e < b.len() && (b[e].is_ascii_alphanumeric() || b[e] == b'-' || b[e] == b'_') {
        e += 1;
    }
    (e > st).then(|| &sel[st..e])
}

fn build() -> Engine {
    let mut e = Engine { rules: Vec::new(), by_domain: Vec::new(), by_token: Vec::new(), always: Vec::new(), generic: Vec::new(), specific: Vec::new(), selectors: Vec::new(), unhide: Vec::new() };
    for (data, list) in [(EASYLIST, ADS), (EASYPRIVACY, TRACKERS)] {
        let Ok(raw) = miniz_oxide::inflate::decompress_to_vec(data) else { continue };
        crate::task::maybe_yield();
        let text = String::from_utf8_lossy(&raw);
        for (n, line) in text.lines().enumerate() {
            if n % 2000 == 0 {
                crate::task::maybe_yield();
            }
            let line = line.trim();
            if line.is_empty() || line.starts_with('!') || line.starts_with('[') {
                continue;
            }
            // element hiding: `domains##selector`, `domains#@#selector` (unhide)
            if let Some(h) = line.find('#') {
                let rest = &line[h..];
                if ["#?#", "#$#", "#%#", "#@?#", "#@$#"].iter().any(|x| rest.starts_with(x)) {
                    continue; // extended syntax: not supported
                }
                let cosmetic = match (rest.strip_prefix("##"), rest.strip_prefix("#@#")) {
                    (Some(sel), _) => Some((false, sel)),
                    (_, Some(sel)) => Some((true, sel)),
                    _ => None,
                };
                if let Some((unhide, sel)) = cosmetic {
                    let domains: Vec<&str> = line[..h].split(',').map(str::trim).filter(|d| !d.is_empty()).collect();
                    if unhide {
                        e.unhide.push((sel.into(), domains.iter().map(|d| String::from(*d)).collect()));
                        continue;
                    }
                    if !simple_selector(sel) {
                        continue;
                    }
                    let idx = e.selectors.len() as u32;
                    let excluded: Vec<String> = domains.iter().filter_map(|d| d.strip_prefix('~')).map(String::from).collect();
                    let included: Vec<&str> = domains.iter().copied().filter(|d| !d.starts_with('~')).collect();
                    if included.is_empty() {
                        match selector_key(sel) {
                            Some(k) => e.generic.push((hash(k.as_bytes()), idx)),
                            None => continue, // a generic selector with no class or id: too costly
                        }
                    } else {
                        for d in included {
                            e.specific.push((hash(d.as_bytes()), idx));
                        }
                    }
                    e.selectors.push((sel.into(), excluded, list));
                    continue;
                }
            }
            let Some(r) = parse_net(line, list) else { continue };
            let idx = e.rules.len() as u32;
            // index: a `||` rule by its domain, others by a token bounded on both sides
            let p = &r.pattern;
            let dom_end = p.iter().position(|&c| matches!(c, b'^' | b'/' | b'*' | b'?' | b'|' | b':')).unwrap_or(p.len());
            if r.host_anchor && dom_end > 0 && !p[..dom_end].contains(&b'*') && (dom_end == p.len() || p[dom_end] != b'*') {
                e.by_domain.push((hash(&p[..dom_end]), idx));
            } else {
                let mut best: Option<&[u8]> = None;
                let mut i = 0;
                while i < p.len() {
                    if is_token(p[i]) {
                        let st = i;
                        while i < p.len() && is_token(p[i]) {
                            i += 1;
                        }
                        let bounded_left = st > 0 && p[st - 1] != b'*' || st == 0 && (r.start_anchor || r.host_anchor);
                        let bounded_right = i < p.len() && p[i] != b'*' || i == p.len() && r.end_anchor;
                        if bounded_left && bounded_right && i - st >= 3 && best.is_none_or(|b| i - st > b.len()) {
                            best = Some(&p[st..i]);
                        }
                    } else {
                        i += 1;
                    }
                }
                match best {
                    Some(t) => e.by_token.push((hash(t), idx)),
                    None => e.always.push(idx),
                }
            }
            e.rules.push(r);
        }
    }
    e.by_domain.sort_unstable();
    e.by_token.sort_unstable();
    e.generic.sort_unstable();
    e.specific.sort_unstable();
    crate::klog!("blocker: {} network rules, {} hiding rules", e.rules.len(), e.selectors.len());
    e
}

/// The engine, parsing the lists the first time. None while another task is still parsing
/// (the main loop doesn't wait) or if both lists are switched off.
fn engine() -> Option<Arc<Engine>> {
    if !crate::settings::on("browser_block_ads") && !crate::settings::on("browser_block_trackers") {
        return None;
    }
    loop {
        if let Some(e) = ENGINE.lock().clone() {
            return Some(e);
        }
        if !BUILDING.swap(true, Ordering::AcqRel) {
            let e = Arc::new(build());
            *ENGINE.lock() = Some(e.clone());
            return Some(e);
        }
        if !crate::task::in_task() {
            return None;
        }
        crate::task::yield_now();
    }
}

/// Read the lists in the background, so the first page doesn't wait for them.
pub fn warm_up() {
    if ENGINE.lock().is_none() && !BUILDING.load(Ordering::Acquire) {
        crate::task::spawn("filter lists", || {
            engine();
        });
    }
}

fn hits(index: &[(u64, u32)], key: u64) -> impl Iterator<Item = u32> + '_ {
    let start = index.partition_point(|x| x.0 < key);
    index[start..].iter().take_while(move |x| x.0 == key).map(|x| x.1)
}

fn list_on(list: u8) -> bool {
    crate::settings::on(if list == ADS { "browser_block_ads" } else { "browser_block_trackers" })
}

impl Engine {
    /// Rules that might match `url` (by its host's domains and its tokens).
    fn candidates(&self, url: &[u8], host: &str) -> Vec<u32> {
        let mut c: Vec<u32> = Vec::new();
        for s in suffixes(host) {
            c.extend(hits(&self.by_domain, hash(s.as_bytes())));
        }
        let mut i = 0;
        while i < url.len() {
            if is_token(url[i]) {
                let st = i;
                while i < url.len() && is_token(url[i]) {
                    i += 1;
                }
                c.extend(hits(&self.by_token, hash(&url[st..i])));
            } else {
                i += 1;
            }
        }
        c.extend_from_slice(&self.always);
        c.sort_unstable();
        c.dedup();
        c
    }
}

/// Whether a page at `page_url` may not load `url` (a resource of `kind`).
pub fn should_block(url: &str, page_url: &str, kind: Kind) -> bool {
    let Some(e) = engine() else { return false };
    let lower = url.to_ascii_lowercase();
    let u = lower.as_bytes();
    let (hs, he) = host_of(u);
    let host = &lower[hs..he];
    let page_host = super::host_of(page_url).to_ascii_lowercase();
    let third = super::site_of(host) != super::site_of(&page_host);
    let mut block = false;
    let mut important = false;
    let mut allowed = false;
    for i in e.candidates(u, host) {
        let r = &e.rules[i as usize];
        if r.elemhide || r.generichide || !list_on(r.list) || !r.applies(kind, third, &page_host) || !r.matches_url(u) {
            continue;
        }
        if r.exception {
            allowed = true;
        } else {
            block = true;
            important |= r.important;
        }
    }
    let blocked = block && (important || !allowed);
    if blocked {
        BLOCKED.fetch_add(1, Ordering::Relaxed);
    }
    blocked
}

/// A stylesheet hiding the page's ads (element hiding rules for this site and generic ones
/// whose class or id occurs on the page). Empty if there's nothing to hide.
pub fn hiding_css(page_url: &str, dom: &Dom) -> String {
    let Some(e) = engine() else { return String::new() };
    let page_host = super::host_of(page_url).to_ascii_lowercase();
    let lower = page_url.to_ascii_lowercase();
    let u = lower.as_bytes();
    // `@@...$elemhide` / `$generichide` for this page
    let (mut no_hiding, mut no_generic) = (false, false);
    for i in e.candidates(u, &page_host) {
        let r = &e.rules[i as usize];
        if r.exception && (r.elemhide || r.generichide) && r.applies(Kind::Document, false, &page_host) && r.matches_url(u) {
            no_hiding |= r.elemhide;
            no_generic |= r.generichide;
        }
    }
    if no_hiding {
        return String::new();
    }
    let mut picked: Vec<u32> = Vec::new();
    for s in suffixes(&page_host) {
        picked.extend(hits(&e.specific, hash(s.as_bytes())));
    }
    if !no_generic {
        let mut keys: Vec<u64> = Vec::new();
        for n in 0..dom.nodes.len() {
            if let Some(id) = dom.attr(n, "id") {
                keys.push(hash(id.trim().as_bytes()));
            }
            if let Some(cl) = dom.attr(n, "class") {
                keys.extend(cl.split_whitespace().map(|c| hash(c.as_bytes())));
            }
        }
        keys.sort_unstable();
        keys.dedup();
        for k in keys {
            picked.extend(hits(&e.generic, k));
        }
    }
    picked.sort_unstable();
    picked.dedup();
    let mut css = String::new();
    for i in picked {
        let (sel, excluded, list) = &e.selectors[i as usize];
        if !list_on(*list) || excluded.iter().any(|d| domain_matches(&page_host, d)) {
            continue;
        }
        let unhidden = e.unhide.iter().any(|(s, ds)| s == sel && (ds.is_empty() || ds.iter().any(|d| domain_matches(&page_host, d))));
        if !unhidden {
            css.push_str(sel);
            css.push_str(" { display: none !important }\n");
        }
    }
    css
}

/// Resources blocked since GH.OS.T started.
pub fn blocked_total() -> u32 {
    BLOCKED.load(Ordering::Relaxed)
}
