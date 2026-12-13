//! Browser: tabs, an address bar that also searches, back/forward, and pages loaded through Tor
//! by default (the onion button switches it per browser; Settings > Network has the default).

use super::{App, AppId, Level, Mouse, Sys};
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect, blend};
use crate::input::{Key, KeyEvent};
use crate::net::http::Route;
use crate::settings;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use crate::web::layout::{FieldKind, Item};
use crate::web::{self, Document};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

const T_BACK: u32 = 1;
const T_FWD: u32 = 2;
const T_RELOAD: u32 = 3;
const T_ADDR: u32 = 4;
const T_TOR: u32 = 5;
const T_NEWTAB: u32 = 6;
const T_PAGE: u32 = 7;
const T_TAB: u32 = 100;
const T_TABX: u32 = 200;

const TABS_H: i32 = 36;
const BAR_H: i32 = 44;
const SCROLLBAR: i32 = 10;

enum Pending {
    Go { url: String, post: Option<(String, Vec<u8>)>, push: bool },
}

/// What a background load ends with.
enum Outcome {
    Page { doc: Box<Document>, final_url: String },
    /// Not a page: a file to save.
    Download { name: String, body: Vec<u8> },
}

/// Shared between a tab and the task loading its page.
#[derive(Default)]
struct LoadSlot {
    status: String,
    outcome: Option<Outcome>,
}

/// A page load running as a background task (crate::task), so the desktop never waits on
/// the network.
struct Loading {
    /// None for built-in pages (made at once, no task).
    task: Option<crate::task::Handle>,
    slot: Arc<Mutex<LoadSlot>>,
    push: bool,
    prev: Option<String>,
}

struct Tab {
    doc: Option<Box<Document>>,
    title: String,
    url: String,
    back: Vec<String>,
    fwd: Vec<String>,
    scroll: i32,
    pending: Option<Pending>,
    loading: Option<Loading>,
    status: String,
    focus_field: Option<usize>,
    /// Edited values of form fields (by field index).
    values: BTreeMap<usize, String>,
    checks: BTreeMap<usize, bool>,
    scaled: BTreeMap<(usize, i32, i32), Vec<u32>>,
}

impl Tab {
    /// Loading or about to load.
    fn busy(&self) -> bool {
        self.pending.is_some() || self.loading.is_some()
    }

    fn new(url: &str) -> Tab {
        Tab {
            doc: None,
            title: "New tab".into(),
            url: url.into(),
            back: Vec::new(),
            fwd: Vec::new(),
            scroll: 0,
            pending: Some(Pending::Go { url: url.into(), post: None, push: false }),
            loading: None,
            status: String::new(),
            focus_field: None,
            values: BTreeMap::new(),
            checks: BTreeMap::new(),
            scaled: BTreeMap::new(),
        }
    }
}

pub struct Browser {
    tabs: Vec<Tab>,
    cur: usize,
    addr: String,
    addr_focus: bool,
    /// The whole address is selected: typing replaces it.
    addr_selected: bool,
    tor: bool,
    hits: Hits,
    hover: Option<u32>,
    hover_link: Option<String>,
    view: Rect,
    width: i32,
    loading_shown: bool,
}

impl Browser {
    pub fn new(arg: Option<String>) -> Self {
        let url = arg.map(|a| web::address_to_url(&a)).unwrap_or_else(|| web::HOME.into());
        Browser {
            tabs: alloc::vec![Tab::new(&url)],
            cur: 0,
            addr: url,
            addr_focus: false,
            addr_selected: false,
            tor: settings::on("browser_tor"),
            hits: Hits::default(),
            hover: None,
            hover_link: None,
            view: Rect::default(),
            width: 1000,
            loading_shown: false,
        }
    }

    fn tab(&mut self) -> &mut Tab {
        &mut self.tabs[self.cur]
    }

    fn route(&self) -> Route {
        if self.tor { Route::Tor } else { Route::Direct }
    }

    fn navigate(&mut self, url: String, post: Option<(String, Vec<u8>)>) {
        let t = self.tab();
        t.pending = Some(Pending::Go { url: url.clone(), post, push: true });
        t.status = format!("Loading {}", web::host_of(&url));
        self.addr = url;
        self.addr_focus = false;
        self.loading_shown = false;
    }

    /// Start tab `i`'s pending navigation: in-page jumps and built-in pages right away, web
    /// pages as a background task (see [`fetch_page`]).
    fn start_load(&mut self, i: usize) {
        let Some(Pending::Go { url, post, push }) = self.tabs[i].pending.take() else { return };
        // a load still running in this tab is replaced
        if let Some(t) = self.tabs[i].loading.take().and_then(|l| l.task) {
            t.cancel();
        }
        // in-page anchors
        if let (Some(doc), Some((base, frag))) = (&self.tabs[i].doc, url.split_once('#')) {
            if post.is_none() && doc.url.split('#').next() == Some(base) {
                let y = doc.page.anchors.iter().find(|(id, _)| id == frag).map(|a| a.1).unwrap_or(0);
                self.tabs[i].scroll = y;
                return;
            }
        }
        if url.starts_with("javascript:") || url.starts_with("mailto:") {
            self.tabs[i].status = "This browser doesn't run JavaScript or open mail links.".into();
            return;
        }
        if let Some(target) = url.strip_prefix("about:allow-http?") {
            web::allow_http(&web::host_of(target));
            self.tabs[i].pending = Some(Pending::Go { url: target.into(), post: None, push: false });
            return self.start_load(i);
        }
        let route = self.route();
        let width = self.width;
        let referer = self.tabs[i].doc.as_ref().map(|d| d.url.clone());
        let prev = referer.clone();
        let slot = Arc::new(Mutex::new(LoadSlot::default()));
        if url == web::HOME || url.starts_with("about:") {
            // built-in pages: nothing to wait for
            let src = if url == "about:blank" { String::new() } else { web::home_page(self.tor) };
            let doc = Document::build(&url, &src, route, width, &mut |_| {});
            slot.lock().outcome = Some(Outcome::Page { doc: Box::new(doc), final_url: url });
            self.tabs[i].loading = Some(Loading { task: None, slot, push, prev });
            return;
        }
        let shared = slot.clone();
        let tor = self.tor;
        let task = crate::task::spawn(&format!("browser: {}", web::host_of(&url)), move || {
            let mut status = |m: &str| shared.lock().status = m.into();
            let outcome = fetch_page(&url, route, tor, post, referer, width, &mut status);
            shared.lock().outcome = Some(outcome);
        });
        self.tabs[i].loading = Some(Loading { task: Some(task), slot, push, prev });
    }

    /// Put finished loads on screen (any tab). True if something changed.
    fn finish_loads(&mut self, sys: &mut Sys) -> bool {
        let mut changed = false;
        for i in 0..self.tabs.len() {
            let Some(l) = &self.tabs[i].loading else { continue };
            let Some(outcome) = l.slot.lock().outcome.take() else {
                // still loading: the status line follows it
                let st = l.slot.lock().status.clone();
                if st != self.tabs[i].status {
                    self.tabs[i].status = st;
                    changed = true;
                }
                continue;
            };
            let l = self.tabs[i].loading.take().unwrap();
            changed = true;
            match outcome {
                Outcome::Download { name, body } => {
                    let path = format!("/home/ghost/Downloads/{name}");
                    let msg = match sys.vfs.write(&path, &body) {
                        Ok(()) => {
                            sys.notify("Download complete", &format!("{name} ({}) saved to Downloads", crate::fs::human_size(body.len() as u64)), Level::Success);
                            format!("Downloaded {name}")
                        }
                        Err(e) => format!("Couldn't save {name}: {}", e.msg()),
                    };
                    self.tabs[i].status = msg;
                    if i == self.cur && !self.addr_focus {
                        self.addr = l.prev.clone().unwrap_or_default();
                    }
                }
                Outcome::Page { doc, final_url } => {
                    let t = &mut self.tabs[i];
                    if l.push {
                        if let Some(p) = l.prev {
                            t.back.push(p);
                            t.fwd.clear();
                        }
                    }
                    t.title = doc.title.clone();
                    t.url = final_url.clone();
                    t.scroll = 0;
                    if let Some(frag) = final_url.split_once('#').map(|f| f.1) {
                        t.scroll = doc.page.anchors.iter().find(|(id, _)| id == frag).map(|a| a.1).unwrap_or(0);
                    }
                    t.focus_field = None;
                    t.values.clear();
                    t.checks.clear();
                    t.scaled.clear();
                    t.status.clear();
                    t.doc = Some(doc);
                    if i == self.cur && !self.addr_focus {
                        self.addr = final_url;
                    }
                }
            }
        }
        changed
    }

    fn field_value(&self, i: usize) -> String {
        let t = &self.tabs[self.cur];
        t.values.get(&i).cloned().unwrap_or_else(|| t.doc.as_ref().map(|d| d.page.fields[i].value.clone()).unwrap_or_default())
    }

    fn field_checked(&self, i: usize) -> bool {
        let t = &self.tabs[self.cur];
        t.checks.get(&i).copied().unwrap_or_else(|| t.doc.as_ref().is_some_and(|d| d.page.fields[i].checked))
    }

    /// Submit the form that field `i` belongs to.
    fn submit(&mut self, i: usize) {
        let Some(doc) = self.tabs[self.cur].doc.as_ref() else { return };
        let form = doc.page.fields[i].form;
        let (action, method) = match form {
            Some(f) => (doc.dom.attr(f, "action").unwrap_or("").to_string(), doc.dom.attr(f, "method").unwrap_or("get").to_ascii_lowercase()),
            None => (String::new(), "get".into()),
        };
        let base = doc.url.clone();
        let mut pairs = Vec::new();
        for (k, f) in doc.page.fields.iter().enumerate() {
            if f.form != form || f.name.is_empty() {
                continue;
            }
            match f.kind {
                FieldKind::Submit | FieldKind::Button => {
                    if k == i {
                        pairs.push((f.name.clone(), f.value.clone()));
                    }
                }
                FieldKind::Checkbox | FieldKind::Radio => {
                    if self.field_checked(k) {
                        pairs.push((f.name.clone(), if f.value.is_empty() { "on".into() } else { f.value.clone() }));
                    }
                }
                _ => pairs.push((f.name.clone(), self.field_value(k))),
            }
        }
        let query = pairs.iter().map(|(k, v)| format!("{}={}", web::url_encode(k), web::url_encode(v))).collect::<Vec<_>>().join("&");
        let target = web::resolve(&base, &action);
        if method == "post" {
            self.navigate(target, Some(("application/x-www-form-urlencoded".into(), query.into_bytes())));
        } else {
            let t = target.split(['?', '#']).next().unwrap_or(&target).to_string();
            self.navigate(format!("{t}?{query}"), None);
        }
    }

    fn go_back(&mut self) {
        let t = self.tab();
        if let Some(u) = t.back.pop() {
            if let Some(d) = &t.doc {
                t.fwd.push(d.url.clone());
            }
            t.pending = Some(Pending::Go { url: u.clone(), post: None, push: false });
            self.addr = u;
        }
    }

    fn go_forward(&mut self) {
        let t = self.tab();
        if let Some(u) = t.fwd.pop() {
            if let Some(d) = &t.doc {
                t.back.push(d.url.clone());
            }
            t.pending = Some(Pending::Go { url: u.clone(), post: None, push: false });
            self.addr = u;
        }
    }

    fn new_tab(&mut self) {
        self.tabs.push(Tab::new(web::HOME));
        self.cur = self.tabs.len() - 1;
        self.addr = web::HOME.into();
        self.addr_focus = true;
        self.addr.clear();
    }

    fn close_tab(&mut self, i: usize) -> bool {
        if let Some(t) = self.tabs[i].loading.take().and_then(|l| l.task) {
            t.cancel();
        }
        if self.tabs.len() == 1 {
            self.tabs[0] = Tab::new(web::HOME);
            self.cur = 0;
            self.addr = web::HOME.into();
            return true;
        }
        self.tabs.remove(i);
        self.cur = self.cur.min(self.tabs.len() - 1);
        self.addr = self.tabs[self.cur].url.clone();
        true
    }

    fn max_scroll(&self) -> i32 {
        let t = &self.tabs[self.cur];
        t.doc.as_ref().map(|d| (d.page.height - self.view.h + 20).max(0)).unwrap_or(0)
    }

    fn scroll_by(&mut self, dy: i32) {
        let m = self.max_scroll();
        let t = self.tab();
        t.scroll = (t.scroll + dy).clamp(0, m);
    }

    // ------------------------------------------------------------ drawing

    fn draw_page(&mut self, cv: &mut Canvas, view: Rect) {
        let cur = self.cur;
        let focus = self.tabs[cur].focus_field;
        let values: Vec<(usize, String)> = self.tabs[cur].values.iter().map(|(k, v)| (*k, v.clone())).collect();
        let checks: Vec<(usize, bool)> = self.tabs[cur].checks.iter().map(|(k, v)| (*k, *v)).collect();
        let t = &mut self.tabs[cur];
        let Some(doc) = t.doc.as_ref() else {
            cv.fill(view, 0xFFFFFF);
            return;
        };
        cv.fill(view, doc.background);
        let old = cv.set_clip(view.intersect(&cv.clip()));
        let ox = view.x;
        let oy = view.y - t.scroll;
        let visible = |r: &Rect| r.y + oy < view.bottom() && r.bottom() + oy > view.y;
        for it in &doc.page.items {
            match it {
                Item::Fill { r, color, radius } => {
                    if visible(r) {
                        let rr = Rect::new(r.x + ox, r.y + oy, r.w, r.h);
                        if *radius > 0 { cv.round_rect(rr, *radius, *color, 255) } else { cv.fill(rr, *color) }
                    }
                }
                Item::Border { r, w, color } => {
                    if visible(r) {
                        let rr = Rect::new(r.x + ox, r.y + oy, r.w, r.h);
                        cv.fill(Rect::new(rr.x, rr.y, rr.w, w[0]), *color);
                        cv.fill(Rect::new(rr.x, rr.bottom() - w[2], rr.w, w[2]), *color);
                        cv.fill(Rect::new(rr.x, rr.y, w[3], rr.h), *color);
                        cv.fill(Rect::new(rr.right() - w[1], rr.y, w[1], rr.h), *color);
                    }
                }
                Item::Text { x, y, text, color, font: f, underline, strike } => {
                    let r = Rect::new(*x, *y, 1, f.line_height());
                    if visible(&r) {
                        let w = font::draw(cv, x + ox, y + oy, text, *color, *f);
                        if *underline {
                            cv.fill(Rect::new(x + ox, y + oy + f.height() + 1, w, 1), *color);
                        }
                        if *strike {
                            cv.fill(Rect::new(x + ox, y + oy + f.height() / 2 + 1, w, 1), *color);
                        }
                    }
                }
                Item::Image { r, img } => {
                    if !visible(r) {
                        continue;
                    }
                    let rr = Rect::new(r.x + ox, r.y + oy, r.w, r.h);
                    let slot = &doc.images[*img];
                    match &slot.px {
                        Some(px) if slot.w > 0 && slot.h > 0 => {
                            let key = (*img, r.w, r.h);
                            if !t.scaled.contains_key(&key) {
                                let out = crate::formats::image::resize_px(px, slot.w as usize, slot.h as usize, r.w.max(0) as u32, r.h.max(0) as u32);
                                t.scaled.insert(key, out);
                            }
                            let buf = &t.scaled[&key];
                            let clip = rr.intersect(&cv.clip());
                            for yy in clip.y..clip.bottom() {
                                let srow = ((yy - rr.y) * r.w) as usize;
                                for xx in clip.x..clip.right() {
                                    let p = buf[srow + (xx - rr.x) as usize];
                                    let a = p >> 24;
                                    if a >= 250 {
                                        cv.put_a(xx, yy, p & 0xFFFFFF, 255);
                                    } else if a > 0 {
                                        cv.put_a(xx, yy, p & 0xFFFFFF, a);
                                    }
                                }
                            }
                        }
                        _ if slot.blocked => {}
                        _ => {
                            cv.fill(rr, 0xEDEDED);
                            if !slot.alt.is_empty() {
                                font::draw_fit(cv, rr.x + 4, rr.y + 4, &slot.alt, 0x777777, Style::Small, rr.w - 8);
                            }
                        }
                    }
                }
                Item::Field { r, field } => {
                    if !visible(r) {
                        continue;
                    }
                    let rr = Rect::new(r.x + ox, r.y + oy, r.w, r.h);
                    let f = &doc.page.fields[*field];
                    let value = values.iter().find(|v| v.0 == *field).map(|v| v.1.clone()).unwrap_or_else(|| f.value.clone());
                    let checked = checks.iter().find(|v| v.0 == *field).map(|v| v.1).unwrap_or(f.checked);
                    let focused = focus == Some(*field);
                    match f.kind {
                        FieldKind::Submit | FieldKind::Button => {
                            cv.round_rect(rr, 6, 0xE9EEF3, 255);
                            cv.round_stroke(rr, 6, 0xB8C2CC, 255);
                            let label = if value.is_empty() { "Submit" } else { value.as_str() };
                            font::draw_center(cv, rr.x, rr.w, rr.y + (rr.h - 15) / 2, label, 0x1A1A1A, Style::Body);
                        }
                        FieldKind::Checkbox | FieldKind::Radio => {
                            let rad = if f.kind == FieldKind::Radio { 9 } else { 3 };
                            cv.round_rect(rr, rad, 0xFFFFFF, 255);
                            cv.round_stroke(rr, rad, 0x8A96A3, 255);
                            if checked {
                                cv.round_rect(Rect::new(rr.x + 4, rr.y + 4, rr.w - 8, rr.h - 8), rad.min(5), 0x0B57D0, 255);
                            }
                        }
                        _ => {
                            cv.round_rect(rr, 5, 0xFFFFFF, 255);
                            cv.round_stroke(rr, 5, if focused { 0x0B57D0 } else { 0x9AA5B1 }, 255);
                            let shown = match f.kind {
                                FieldKind::Password => "\u{2022}".repeat(value.chars().count()),
                                FieldKind::Select => f.options.iter().find(|o| o.0 == value).map(|o| o.1.clone()).unwrap_or(value.clone()),
                                _ => value.clone(),
                            };
                            let ty = rr.y + if f.kind == FieldKind::TextArea { 8 } else { (rr.h - 15) / 2 };
                            if shown.is_empty() && !focused {
                                font::draw_fit(cv, rr.x + 8, ty, &f.placeholder, 0x9A9A9A, Style::Body, rr.w - 16);
                            } else {
                                // show the end of long text
                                let mut s = shown.as_str();
                                while font::width(s, Style::Body) > rr.w - 20 && !s.is_empty() {
                                    let c = s.chars().next().unwrap();
                                    s = &s[c.len_utf8()..];
                                }
                                let w = font::draw(cv, rr.x + 8, ty, s, 0x1A1A1A, Style::Body);
                                if focused {
                                    cv.fill(Rect::new(rr.x + 9 + w, ty, 2, 16), 0x0B57D0);
                                }
                            }
                            if f.kind == FieldKind::Select {
                                font::draw(cv, rr.right() - 16, ty, "\u{25BE}", 0x555555, Style::Body);
                            }
                        }
                    }
                }
            }
        }
        cv.set_clip(old);
        // scrollbar
        let total = doc.page.height.max(1);
        if total > view.h {
            let track = Rect::new(view.right() - SCROLLBAR, view.y, SCROLLBAR, view.h);
            let th = (view.h * view.h / total).max(30);
            let ty = view.y + (view.h - th) * t.scroll / (total - view.h).max(1);
            cv.round_rect(Rect::new(track.x + 2, ty, SCROLLBAR - 4, th), 3, 0x9AA5B1, 180);
        }
    }
}

fn icon_button(cv: &mut Canvas, th: &Theme, hits: &mut Hits, r: Rect, tag: u32, icon: Option<Icon>, label: &str, hover: bool, enabled: bool) {
    hits.add(r, tag);
    if hover && enabled {
        cv.round_rect(r, 6, th.hover, 255);
    }
    let c = if enabled { th.text } else { th.faint };
    match icon {
        Some(i) => icons::draw(cv, i, Rect::new(r.x + (r.w - 18) / 2, r.y + (r.h - 18) / 2, 18, 18), c),
        None => font::draw_center(cv, r.x, r.w, r.y + (r.h - 18) / 2, label, c, Style::Title),
    }
}

/// Load a web page (runs as a background task): fetch it, then parse it and lay it out with
/// its stylesheets and pictures. What isn't a page becomes a download; errors an error page.
fn fetch_page(url: &str, route: Route, tor: bool, post: Option<(String, Vec<u8>)>, referer: Option<String>, width: i32, status: &mut dyn FnMut(&str)) -> Outcome {
    let party = web::site_of(&web::host_of(url));
    status(&format!("Loading {}", web::host_of(url)));
    let post_ref = post.as_ref().map(|(ct, b)| (ct.as_str(), b.as_slice()));
    let mut tries = 0;
    let result = loop {
        let r = web::fetch(url, route, &party, post_ref, referer.as_deref(), "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.8", 16 << 20);
        // DuckDuckGo shows some Tor exit relays a bot check; another exit usually isn't asked
        let bot_check = route == Route::Tor && r.as_ref().is_ok_and(|f| web::host_of(&f.url).ends_with("duckduckgo.com") && f.body.windows(19).any(|w| w == b"bots use DuckDuckGo"));
        if bot_check && tries < 3 {
            tries += 1;
            status("DuckDuckGo asked this Tor exit relay for a bot check; trying another exit");
            crate::tor::new_circuit(&party);
            continue;
        }
        break r;
    };
    match result {
        Ok(f) => {
            let ct = f.content_type.clone();
            let doc = if ct.contains("html") || ct.is_empty() && f.body.starts_with(b"<") {
                let text = web::to_text(&f.body);
                Document::build(&f.url, &text, route, width, status)
            } else if ct.starts_with("text/") || ct.contains("json") || ct.contains("xml") {
                let text = web::to_text(&f.body).replace('&', "&amp;").replace('<', "&lt;");
                Document::build(&f.url, &format!("<html><head><title>{}</title></head><body><pre>{}</pre></body></html>", web::host_of(&f.url), text), route, width, status)
            } else if ct.starts_with("image/") && crate::formats::image::can_decode(&f.body) {
                let src = format!("<html><head><title>Image</title></head><body style='background:#222;text-align:center'><img src='{}'></body></html>", f.url);
                Document::build(&f.url, &src, route, width, status)
            } else {
                let name = f.url.split(['?', '#']).next().unwrap_or("").rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("download").to_string();
                return Outcome::Download { name, body: f.body };
            };
            Outcome::Page { doc: Box::new(doc), final_url: f.url }
        }
        Err(e) if web::upgrade_url(url).is_some() => {
            // HTTPS-only mode upgraded a plain-HTTP address and HTTPS didn't work
            let doc = Document::build(url, &web::https_only_page(url, &e), Route::Direct, width, status);
            Outcome::Page { doc: Box::new(doc), final_url: url.to_string() }
        }
        Err(e) => {
            let why = if tor && e.contains("Tor") { format!("{e}. You can turn Tor off with the Tor switch to browse directly.") } else { e };
            let doc = Document::build(url, &web::error_page(url, &why), Route::Direct, width, status);
            Outcome::Page { doc: Box::new(doc), final_url: url.to_string() }
        }
    }
}

impl App for Browser {
    fn id(&self) -> AppId {
        AppId::Browser
    }
    fn title(&self) -> String {
        format!("{} - Browser", self.tabs[self.cur].title)
    }
    fn default_size(&self) -> (i32, i32) {
        (1240, 800)
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        // animated GIF / WebP pictures on the page
        let now = crate::time::uptime_ms();
        let mut changed = false;
        let t = &mut self.tabs[self.cur];
        if let Some(doc) = t.doc.as_mut() {
            for (i, slot) in doc.images.iter_mut().enumerate() {
                if slot.anim.len() > 1 && now >= slot.next_at {
                    slot.frame = (slot.frame + 1) % slot.anim.len();
                    slot.px = Some(slot.anim[slot.frame].0.clone());
                    slot.next_at = now + slot.anim[slot.frame].1.max(20) as u64;
                    t.scaled.retain(|k, _| k.0 != i);
                    changed = true;
                }
            }
        }
        for i in 0..self.tabs.len() {
            if self.tabs[i].pending.is_some() {
                self.start_load(i);
                changed = true;
            }
        }
        if self.finish_loads(sys) {
            changed = true;
        }
        changed
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, _sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        // ---- tab strip
        let strip = Rect::new(r.x, r.y, r.w, TABS_H);
        cv.fill(strip, th.bg);
        let tw = ((r.w - 60) / self.tabs.len().max(1) as i32).clamp(80, 240);
        for (i, t) in self.tabs.iter().enumerate() {
            let tr = Rect::new(r.x + 6 + i as i32 * tw, r.y + 5, tw - 4, TABS_H - 5);
            if tr.right() > r.right() - 40 {
                break;
            }
            let active = i == self.cur;
            self.hits.add(tr, T_TAB + i as u32);
            if active {
                cv.round_rect(Rect::new(tr.x, tr.y, tr.w, tr.h + 6), 8, th.surface, 255);
            } else if self.hover == Some(T_TAB + i as u32) {
                cv.round_rect(tr, 8, th.hover, 255);
            }
            let icon = if t.busy() { Icon::Restart } else if t.doc.as_ref().is_some_and(|d| d.via_tor) { Icon::Onion } else { Icon::Globe };
            icons::draw(cv, icon, Rect::new(tr.x + 10, tr.y + 8, 15, 15), if active { th.accent } else { th.dim });
            font::draw_fit(cv, tr.x + 32, tr.y + 7, &t.title, if active { th.text } else { th.dim }, Style::Small, tr.w - 62);
            let xb = Rect::new(tr.right() - 26, tr.y + 4, 22, 22);
            self.hits.add(xb, T_TABX + i as u32);
            if self.hover == Some(T_TABX + i as u32) {
                cv.round_rect(xb, 5, th.hover, 255);
            }
            font::draw_center(cv, xb.x, xb.w, xb.y + 3, "\u{00D7}", th.dim, Style::Body);
        }
        let nb = Rect::new((r.x + 6 + self.tabs.len() as i32 * tw).min(r.right() - 36), r.y + 6, 28, 26);
        icon_button(cv, th, &mut self.hits, nb, T_NEWTAB, None, "+", self.hover == Some(T_NEWTAB), true);
        // ---- toolbar
        let bar = Rect::new(r.x, r.y + TABS_H, r.w, BAR_H);
        cv.fill(bar, th.surface);
        cv.hline(bar.x, bar.bottom() - 1, bar.w, th.border);
        let (can_back, can_fwd) = (!self.tabs[self.cur].back.is_empty(), !self.tabs[self.cur].fwd.is_empty());
        let by = bar.y + 6;
        icon_button(cv, th, &mut self.hits, Rect::new(bar.x + 8, by, 32, 32), T_BACK, Some(Icon::Back), "", self.hover == Some(T_BACK), can_back);
        icon_button(cv, th, &mut self.hits, Rect::new(bar.x + 42, by, 32, 32), T_FWD, None, "\u{2192}", self.hover == Some(T_FWD), can_fwd);
        icon_button(cv, th, &mut self.hits, Rect::new(bar.x + 76, by, 32, 32), T_RELOAD, Some(Icon::Restart), "", self.hover == Some(T_RELOAD), true);
        // Tor switch
        let tor_r = Rect::new(bar.right() - 98, by + 1, 88, 30);
        self.hits.add(tor_r, T_TOR);
        let (bg, fg) = if self.tor { (blend(th.surface, 0x7D4698, 90), 0xE6C9FF) } else { (th.surface2, th.dim) };
        cv.round_rect(tor_r, 15, bg, 255);
        if self.hover == Some(T_TOR) {
            cv.round_stroke(tor_r, 15, th.accent, 255);
        }
        icons::draw(cv, Icon::Onion, Rect::new(tor_r.x + 10, tor_r.y + 6, 18, 18), fg);
        font::draw(cv, tor_r.x + 34, tor_r.y + 7, if self.tor { "Tor on" } else { "Tor off" }, fg, Style::Small);
        // address field
        let ar = Rect::new(bar.x + 116, by, tor_r.x - bar.x - 126, 32);
        self.hits.add(ar, T_ADDR);
        let shown = if self.addr == web::HOME && !self.addr_focus { String::new() } else { self.addr.clone() };
        widgets::text_field(cv, th, ar, &shown, if self.tor { "Search privately or type an address" } else { "Search or type an address" }, self.addr_focus, true);
        if !self.addr_focus {
            if let Some(d) = &self.tabs[self.cur].doc {
                if d.url.starts_with("https://") {
                    icons::draw(cv, Icon::Lock, Rect::new(ar.right() - 26, ar.y + 8, 16, 16), th.ok);
                } else if d.url.starts_with("http://") {
                    font::draw(cv, ar.right() - 94, ar.y + 8, "Not secure", th.warn, Style::Small);
                }
            }
        }
        // ---- page
        let view = Rect::new(r.x, bar.bottom(), r.w - SCROLLBAR, r.bottom() - bar.bottom());
        self.view = view;
        let width = view.w;
        if width != self.width {
            self.width = width;
            if let Some(d) = self.tabs[self.cur].doc.as_mut() {
                d.relayout(width);
                self.tabs[self.cur].scaled.clear();
            }
        }
        self.hits.add(view, T_PAGE);
        self.draw_page(cv, Rect::new(view.x, view.y, view.w + SCROLLBAR, view.h));
        // status bubble
        let t = &self.tabs[self.cur];
        let status = if t.busy() {
            let tor = if self.tor { crate::tor::status() } else { String::new() };
            if !t.status.is_empty() {
                format!("{}{}", t.status, if self.tor { " through Tor..." } else { "..." })
            } else if !tor.is_empty() {
                format!("Tor: {tor}")
            } else {
                "Loading...".to_string()
            }
        } else if let Some(l) = &self.hover_link {
            l.clone()
        } else {
            t.status.clone()
        };
        if !status.is_empty() {
            let w = (font::width(&status, Style::Small) + 20).min(view.w - 20);
            let sr = Rect::new(view.x + 8, view.bottom() - 30, w, 24);
            cv.round_rect(sr, 6, th.surface2, 240);
            cv.round_stroke(sr, 6, th.border, 255);
            font::draw_fit(cv, sr.x + 10, sr.y + 5, &status, th.text, Style::Small, sr.w - 20);
        }
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let mut changed = h != self.hover;
                self.hover = h;
                let link = if h == Some(T_PAGE) {
                    let t = &self.tabs[self.cur];
                    t.doc.as_ref().and_then(|d| {
                        let (px, py) = (x - self.view.x, y - self.view.y + t.scroll);
                        d.page.links.iter().find(|(lr, _)| lr.contains(px, py)).map(|(_, l)| web::resolve(&d.url, l))
                    })
                } else {
                    None
                };
                if link != self.hover_link {
                    self.hover_link = link;
                    changed = true;
                }
                changed
            }
            Mouse::Wheel { lines, .. } => {
                self.scroll_by(-lines * 60);
                true
            }
            Mouse::Up { .. } => false,
            Mouse::Down { x, y, right, .. } => {
                let Some((tag, _)) = self.hits.at(x, y) else { return false };
                self.addr_focus = tag == T_ADDR;
                if tag != T_PAGE {
                    self.tab().focus_field = None;
                }
                match tag {
                    T_BACK => self.go_back(),
                    T_FWD => self.go_forward(),
                    T_RELOAD => {
                        let u = self.tabs[self.cur].url.clone();
                        self.tab().pending = Some(Pending::Go { url: u, post: None, push: false });
                    }
                    T_NEWTAB => self.new_tab(),
                    T_TOR => {
                        self.tor = !self.tor;
                        let msg = if self.tor { "Pages now load through Tor." } else { "Tor is off: sites see your real IP address." };
                        self.tab().status = msg.into();
                    }
                    T_ADDR => {
                        if self.addr == web::HOME {
                            self.addr.clear();
                        }
                        self.addr_selected = !self.addr.is_empty();
                    }
                    t if (T_TABX..T_TABX + 100).contains(&t) => return self.close_tab((t - T_TABX) as usize),
                    t if (T_TAB..T_TAB + 100).contains(&t) => {
                        self.cur = (t - T_TAB) as usize;
                        self.addr = self.tabs[self.cur].url.clone();
                    }
                    T_PAGE => {
                        let cur = self.cur;
                        let scroll = self.tabs[cur].scroll;
                        let Some(doc) = self.tabs[cur].doc.as_ref() else { return true };
                        let (px, py) = (x - self.view.x, y - self.view.y + scroll);
                        // form fields first
                        let hit_field = doc.page.items.iter().find_map(|it| match it {
                            Item::Field { r, field } if r.contains(px, py) => Some(*field),
                            _ => None,
                        });
                        if let Some(f) = hit_field {
                            let kind = doc.page.fields[f].kind.clone();
                            let name = doc.page.fields[f].name.clone();
                            let form = doc.page.fields[f].form;
                            let options = doc.page.fields[f].options.clone();
                            match kind {
                                FieldKind::Submit => self.submit(f),
                                FieldKind::Checkbox => {
                                    let v = !self.field_checked(f);
                                    self.tab().checks.insert(f, v);
                                }
                                FieldKind::Radio => {
                                    let same: Vec<usize> = doc.page.fields.iter().enumerate().filter(|(_, x)| x.kind == FieldKind::Radio && x.name == name && x.form == form).map(|(k, _)| k).collect();
                                    for k in same {
                                        self.tab().checks.insert(k, k == f);
                                    }
                                }
                                FieldKind::Select => {
                                    // cycle through the options (right click goes backwards)
                                    let cur_v = self.field_value(f);
                                    let pos = options.iter().position(|o| o.0 == cur_v).unwrap_or(0);
                                    if !options.is_empty() {
                                        let next = if right { (pos + options.len() - 1) % options.len() } else { (pos + 1) % options.len() };
                                        self.tab().values.insert(f, options[next].0.clone());
                                    }
                                }
                                FieldKind::Button => {}
                                _ => self.tab().focus_field = Some(f),
                            }
                            return true;
                        }
                        let link = doc.page.links.iter().find(|(lr, _)| lr.contains(px, py)).map(|(_, l)| web::resolve(&doc.url, l));
                        self.tab().focus_field = None;
                        if let Some(l) = link {
                            if right {
                                self.tabs.push(Tab::new(&l));
                                return true;
                            }
                            self.navigate(l, None);
                        }
                    }
                    _ => {}
                }
                let _ = sys;
                true
            }
        }
    }

    fn key(&mut self, k: KeyEvent, _sys: &mut Sys) -> bool {
        let ctrl = k.mods.ctrl;
        match k.key {
            Key::Char('l') | Key::Char('L') if ctrl => {
                self.addr_focus = true;
                if self.addr == web::HOME {
                    self.addr.clear();
                }
                self.addr_selected = !self.addr.is_empty();
                return true;
            }
            Key::Char('t') | Key::Char('T') if ctrl => {
                self.new_tab();
                return true;
            }
            Key::Char('w') | Key::Char('W') if ctrl => {
                let c = self.cur;
                return self.close_tab(c);
            }
            Key::Char('r') | Key::Char('R') if ctrl => {
                let u = self.tabs[self.cur].url.clone();
                self.tab().pending = Some(Pending::Go { url: u, post: None, push: false });
                return true;
            }
            Key::Left if k.mods.alt => {
                self.go_back();
                return true;
            }
            Key::Right if k.mods.alt => {
                self.go_forward();
                return true;
            }
            Key::Tab if ctrl => {
                self.cur = (self.cur + 1) % self.tabs.len();
                self.addr = self.tabs[self.cur].url.clone();
                return true;
            }
            _ => {}
        }
        if self.addr_focus {
            match k.key {
                Key::Enter => {
                    let url = web::address_to_url(&self.addr);
                    self.navigate(url, None);
                }
                Key::Escape => {
                    self.addr_focus = false;
                    self.addr = self.tabs[self.cur].url.clone();
                }
                key => {
                    if self.addr_selected {
                        // typing or deleting replaces the selected address
                        self.addr_selected = false;
                        if matches!(key, Key::Char(_) | Key::Backspace | Key::Delete) {
                            self.addr.clear();
                        }
                        if matches!(key, Key::Backspace | Key::Delete) {
                            return true;
                        }
                    }
                    widgets::edit_line(&mut self.addr, key);
                }
            }
            return true;
        }
        if let Some(f) = self.tabs[self.cur].focus_field {
            let kind = self.tabs[self.cur].doc.as_ref().map(|d| d.page.fields[f].kind.clone());
            match k.key {
                Key::Enter if kind != Some(FieldKind::TextArea) => self.submit(f),
                Key::Escape => self.tab().focus_field = None,
                key => {
                    let mut v = self.field_value(f);
                    if key == Key::Enter {
                        v.push('\n');
                    } else {
                        widgets::edit_line(&mut v, key);
                    }
                    self.tab().values.insert(f, v);
                }
            }
            return true;
        }
        let page = self.view.h - 40;
        match k.key {
            Key::Down => self.scroll_by(60),
            Key::Up => self.scroll_by(-60),
            Key::PageDown | Key::Char(' ') => self.scroll_by(page),
            Key::PageUp => self.scroll_by(-page),
            Key::Home => self.tab().scroll = 0,
            Key::End => {
                let m = self.max_scroll();
                self.tab().scroll = m;
            }
            Key::Backspace => self.go_back(),
            _ => return false,
        }
        true
    }
}
