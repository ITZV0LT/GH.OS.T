//! Browser: tabs (pinned, private, reopened, listed on top or at the side), an address bar that
//! searches and suggests, bookmarks, history and downloads. Pages load through Tor by default
//! (the switch in the toolbar turns it off for the window).
//!
//! This file has the tabs and navigation; `chrome` draws everything around the page, `lists`
//! the browser's own pages (new tab, history, bookmarks, downloads).

mod chrome;
mod lists;

use super::{Action, App, AppCmd, AppId, AskThen, Mouse, Sys};
use crate::gfx::font::{self, Style};
use crate::gfx::icons::Icon;
use crate::gfx::{Canvas, Rect};
use crate::input::{Key, KeyEvent};
use crate::net::http::Route;
use crate::settings;
use crate::ui::menu::MenuItem;
use crate::ui::theme::Theme;
use crate::ui::widgets::LineEdit;
use crate::web::layout::{FOR, FieldKind, Item};
use crate::web::paint::{self, Scaled};
use crate::web::store::{STORE, SavedTab, Session};
use crate::web::{self, Ask, Crew, Document, Picture, downloads};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

/// Private tabs open in all windows (the last one to close wipes what they left).
static PRIVATE_TABS: AtomicUsize = AtomicUsize::new(0);
static NEXT_WINDOW: AtomicU64 = AtomicU64::new(1);

/// Menu commands ([`AppCmd::Browser`]).
mod cmd {
    pub const NEW_TAB: u32 = 1;
    pub const NEW_PRIVATE: u32 = 2;
    pub const REOPEN: u32 = 3;
    pub const PAGE: u32 = 4;
    pub const NEW_IDENTITY: u32 = 5;
    pub const CLEAR: u32 = 6;
    pub const PIN: u32 = 7;
    pub const CLOSE: u32 = 8;
    pub const CLOSE_OTHERS: u32 = 9;
    pub const CLOSE_RIGHT: u32 = 10;
    pub const DUPLICATE: u32 = 11;
    pub const RELOAD: u32 = 12;
    pub const OPEN_NEW: u32 = 13;
    pub const OPEN_PRIVATE: u32 = 14;
    pub const BACK: u32 = 15;
    pub const FORWARD: u32 = 16;
    pub const STAR: u32 = 17;
    pub const FIND: u32 = 18;
    pub const UNMARK: u32 = 19;
    pub const MARK_LEFT: u32 = 20;
    pub const MARK_RIGHT: u32 = 21;
    pub const SELECT: u32 = 22;
    pub const DROP_TILE: u32 = 23;
    pub const OVERVIEW: u32 = 24;
    pub const OPEN_HERE: u32 = 25;
}

struct Go {
    url: String,
    post: Option<(String, Vec<u8>)>,
    /// Goes into the tab's history (not when going back, forward or reloading).
    push: bool,
    /// Where to scroll to once it's there.
    scroll: i32,
}

/// What a background load ends with.
enum Outcome {
    Page { doc: Box<Document>, final_url: String },
    /// Not a page: a file (the number of the download it became).
    Download(u32),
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
    task: crate::task::Handle,
    slot: Arc<Mutex<LoadSlot>>,
    push: bool,
    scroll: i32,
    since: u64,
}

/// A page in a tab's history. The latest ones keep their document, so going back is instant.
struct Entry {
    url: String,
    title: String,
    scroll: i32,
    doc: Option<Box<Document>>,
}
const KEEP_DOCS: usize = 4;

struct Tab {
    url: String,
    title: String,
    pinned: bool,
    private: bool,
    /// None: one of the browser's own pages, or not loaded yet.
    doc: Option<Box<Document>>,
    back: Vec<Entry>,
    fwd: Vec<Entry>,
    scroll: i32,
    pending: Option<Go>,
    loading: Option<Loading>,
    /// Pictures still coming in, and when the page was last laid out for them.
    pictures: Option<Crew<(usize, Option<Picture>)>>,
    settled: u64,
    status: String,
    focus_field: Option<usize>,
    /// Edited values of form fields (by field index).
    values: BTreeMap<usize, String>,
    checks: BTreeMap<usize, bool>,
    scaled: Scaled,
    /// Small picture of the page for the overview: (width, height, pixels).
    thumb: Option<(i32, i32, Vec<u32>)>,
}

impl Tab {
    fn new(url: &str, private: bool) -> Tab {
        if private {
            PRIVATE_TABS.fetch_add(1, Ordering::Relaxed);
        }
        let mut t = Tab {
            url: web::HOME.into(),
            title: "New tab".into(),
            pinned: false,
            private,
            doc: None,
            back: Vec::new(),
            fwd: Vec::new(),
            scroll: 0,
            pending: None,
            loading: None,
            pictures: None,
            settled: 0,
            status: String::new(),
            focus_field: None,
            values: BTreeMap::new(),
            checks: BTreeMap::new(),
            scaled: BTreeMap::new(),
            thumb: None,
        };
        if url != web::HOME {
            t.pending = Some(Go { url: url.into(), post: None, push: true, scroll: 0 });
        }
        t
    }

    /// A tab from last time: it loads when it's looked at.
    fn saved(s: &SavedTab) -> Tab {
        let mut t = Tab::new(web::HOME, false);
        t.url = s.url.clone();
        t.title = s.title.clone();
        t.pinned = s.pinned;
        t
    }

    fn save(&self) -> SavedTab {
        SavedTab { url: self.pending.as_ref().map_or(&self.url, |p| &p.url).clone(), title: self.title.clone(), pinned: self.pinned }
    }

    /// Loading or about to load.
    fn busy(&self) -> bool {
        self.pending.is_some() || self.loading.is_some()
    }

    /// One of the browser's own pages.
    fn own(&self) -> bool {
        self.url.starts_with("about:") && self.doc.is_none()
    }

    /// Restored but not loaded.
    fn asleep(&self) -> bool {
        self.doc.is_none() && !self.own() && !self.busy()
    }

    /// Stop loading (and fetching pictures).
    fn stop(&mut self) {
        self.pending = None;
        self.pictures = None;
        if let Some(l) = self.loading.take() {
            l.task.cancel();
        }
        self.status.clear();
    }

    /// Put the page away, for going back to it.
    fn leave(&mut self) -> Entry {
        self.pictures = None;
        self.focus_field = None;
        self.values.clear();
        self.checks.clear();
        self.scaled.clear();
        self.thumb = None;
        Entry { url: core::mem::take(&mut self.url), title: core::mem::take(&mut self.title), scroll: self.scroll, doc: self.doc.take() }
    }

    fn show(&mut self, e: Entry) {
        self.url = e.url;
        self.title = e.title;
        self.scroll = e.scroll;
        self.doc = e.doc;
        if self.doc.is_none() && !self.own() {
            self.pending = Some(Go { url: self.url.clone(), post: None, push: false, scroll: e.scroll });
        }
    }

    fn party(&self) -> String {
        web::party_of(&self.url, self.private)
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.stop();
        if self.private && PRIVATE_TABS.fetch_sub(1, Ordering::Relaxed) == 1 {
            web::forget_private();
        }
    }
}

/// What the keyboard goes to.
#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Page,
    Address,
    /// The search field of a list, the overview or the new-tab page.
    Search,
    Find,
    SaveName,
    SaveDir,
}

/// What's open over the page.
#[derive(Clone, Copy, PartialEq)]
enum Panel {
    None,
    Downloads,
    Site,
    Overview,
    Clear,
}

/// A row under the address bar.
struct Suggestion {
    icon: Icon,
    title: String,
    url: String,
    /// Switch to this tab instead of opening the address.
    tab: Option<usize>,
}

/// Where to save a download.
struct SaveAs {
    id: u32,
    name: LineEdit,
    dir: LineEdit,
    places: Vec<(String, String)>,
}

struct Find {
    text: LineEdit,
    /// Page areas of each match.
    at: Vec<Vec<Rect>>,
    cur: usize,
}

pub struct Browser {
    window: u64,
    tabs: Vec<Tab>,
    cur: usize,
    tor: bool,
    addr: LineEdit,
    focus: Focus,
    suggestions: Vec<Suggestion>,
    /// The chosen suggestion.
    pick: usize,
    search: LineEdit,
    panel: Panel,
    save_as: Option<SaveAs>,
    last_dir: String,
    find: Option<Find>,
    /// What to clear: history, cookies and files, downloads list; and how far back.
    clear: [bool; 3],
    clear_range: usize,
    /// The tab being dragged.
    drag: Option<chrome::Drag>,
    /// The page's scrollbar is held; text in a field is being selected.
    bar_drag: bool,
    selecting: bool,
    list: lists::List,
    /// What was drawn where, for clicks (last is on top); and what the pointer is on.
    hits: Vec<(Rect, chrome::Do)>,
    hover: Option<chrome::Do>,
    pointer_at: (i32, i32),
    hover_link: Option<String>,
    /// Where tabs were drawn (for dragging).
    tab_rects: Vec<Rect>,
    side_scroll: i32,
    strip_scroll: i32,
    over_scroll: i32,
    address_at: Rect,
    view: Rect,
    width: i32,
    /// When the window's width last changed.
    width_at: u64,
    ticks: u32,
    downloads_seen: (usize, u64),
    /// The status note showing, and since when: it goes away after a while.
    noted: (String, u64),
}

impl Browser {
    pub fn new(arg: Option<String>, sys: &mut Sys) -> Self {
        let mut tabs = Vec::new();
        let mut cur = 0;
        let last = STORE.lock().last.take();
        if let Some(s) = last {
            if settings::on("browser_restore") {
                cur = s.cur;
                tabs = s.tabs.iter().filter(|t| t.pinned || t.url != web::HOME).map(Tab::saved).collect();
            } else {
                // pinned tabs always come back
                tabs = s.tabs.iter().filter(|t| t.pinned).map(Tab::saved).collect();
                STORE.lock().closed.extend(s.tabs.into_iter().filter(|t| !t.pinned && t.url.starts_with("http")));
            }
        }
        let url = arg.map(|a| if sys.vfs.exists(&a) { a } else { web::address_to_url(&a) });
        if tabs.iter().all(|t: &Tab| t.pinned) || url.is_some() {
            tabs.push(Tab::new(url.as_deref().unwrap_or(web::HOME), false));
            cur = tabs.len() - 1;
        }
        let mut b = Browser {
            window: NEXT_WINDOW.fetch_add(1, Ordering::Relaxed),
            cur: cur.min(tabs.len() - 1),
            tabs,
            tor: settings::on("browser_tor"),
            addr: LineEdit::default(),
            focus: Focus::Page,
            suggestions: Vec::new(),
            pick: 0,
            search: LineEdit::default(),
            panel: Panel::None,
            save_as: None,
            last_dir: "/home/ghost/Downloads".into(),
            find: None,
            clear: [true, true, false],
            clear_range: 0,
            drag: None,
            bar_drag: false,
            selecting: false,
            list: lists::List::default(),
            hits: Vec::new(),
            hover: None,
            pointer_at: (0, 0),
            hover_link: None,
            tab_rects: Vec::new(),
            side_scroll: 0,
            strip_scroll: 0,
            over_scroll: 0,
            address_at: Rect::default(),
            view: Rect::default(),
            width: 1000,
            width_at: 0,
            ticks: 0,
            downloads_seen: (0, 0),
            noted: (String::new(), 0),
        };
        if b.tor {
            crate::tor::warm_up();
        }
        web::blocker::warm_up();
        b.switch_to(b.cur);
        b
    }

    fn tab(&mut self) -> &mut Tab {
        &mut self.tabs[self.cur]
    }

    // ------------------------------------------------------------ tabs

    /// Bring tab `i` to the front (loading it if it was restored).
    fn switch_to(&mut self, i: usize) {
        self.cur = i.min(self.tabs.len() - 1);
        let t = &mut self.tabs[self.cur];
        if t.asleep() {
            t.pending = Some(Go { url: t.url.clone(), post: None, push: false, scroll: 0 });
        }
        self.panel = Panel::None;
        self.find = None;
        self.suggestions.clear();
        self.list.reset();
        self.search.set("");
        self.show_address();
        // a new tab is there to type into
        self.focus = if self.tabs[self.cur].own() && self.tabs[self.cur].url == web::HOME { Focus::Address } else { Focus::Page };
        let (width, t) = (self.width, &mut self.tabs[self.cur]);
        if let Some(d) = t.doc.as_mut().filter(|d| d.width != width) {
            d.relayout(width);
            t.scaled.clear();
        }
    }

    /// The address bar follows the front tab.
    fn show_address(&mut self) {
        let t = &self.tabs[self.cur];
        let u = t.pending.as_ref().map_or(&t.url, |p| &p.url);
        self.addr.set(if u == web::HOME { "" } else { u });
    }

    fn open_tab(&mut self, url: &str, private: bool, front: bool) {
        // next to the tab it came from, after the pinned ones
        let pinned = self.tabs.iter().filter(|t| t.pinned).count();
        let at = if url == web::HOME { self.tabs.len() } else { (self.cur + 1).max(pinned).min(self.tabs.len()) };
        self.tabs.insert(at, Tab::new(url, private));
        if front {
            self.switch_to(at);
        } else if at <= self.cur {
            self.cur += 1;
        }
    }

    fn close_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        let t = self.tabs.remove(i);
        if !t.private && t.url.starts_with("http") {
            STORE.lock().tab_closed(t.save());
        }
        drop(t);
        if self.tabs.is_empty() {
            self.tabs.push(Tab::new(web::HOME, false));
        }
        if i < self.cur || self.cur >= self.tabs.len() {
            self.cur = self.cur.saturating_sub(1);
        }
        let (panel, search) = (self.panel, self.search.clone());
        self.switch_to(self.cur);
        if panel == Panel::Overview {
            (self.panel, self.search, self.focus) = (panel, search, Focus::Search);
        }
    }

    fn reopen_closed(&mut self) {
        let Some(s) = STORE.lock().closed.pop() else {
            self.tab().status = "No closed tabs to reopen".into();
            return;
        };
        self.tabs.push(Tab::saved(&s));
        self.switch_to(self.tabs.len() - 1);
    }

    fn pin_tab(&mut self, i: usize) {
        let mut t = self.tabs.remove(i);
        t.pinned = !t.pinned;
        let at = self.tabs.iter().filter(|t| t.pinned).count();
        self.tabs.insert(at, t);
        self.follow(i, at);
    }

    fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || to >= self.tabs.len() || self.tabs[from].pinned != self.tabs[to].pinned {
            return;
        }
        let t = self.tabs.remove(from);
        self.tabs.insert(to, t);
        self.follow(from, to);
    }

    /// A tab moved: the one in front stays in front.
    fn follow(&mut self, from: usize, to: usize) {
        self.cur = if self.cur == from {
            to
        } else if from < self.cur && to >= self.cur {
            self.cur - 1
        } else if from > self.cur && to <= self.cur {
            self.cur + 1
        } else {
            self.cur
        };
    }

    // ------------------------------------------------------------ navigation

    fn navigate(&mut self, url: String, post: Option<(String, Vec<u8>)>) {
        let t = self.tab();
        t.status = if url.starts_with("about:") { String::new() } else { format!("Loading {}", web::host_of(&url)) };
        t.pending = Some(Go { url, post, push: true, scroll: 0 });
        self.focus = Focus::Page;
        self.panel = Panel::None;
        self.suggestions.clear();
        self.show_address();
    }

    /// Open one of the browser's own pages: here if this is an empty tab, else in a new one.
    fn own_page(&mut self, name: &str) {
        let url = format!("about:{name}");
        if let Some(i) = self.tabs.iter().position(|t| t.url == url && t.own()) {
            self.switch_to(i);
        } else if self.tabs[self.cur].own() && !self.tabs[self.cur].busy() {
            self.navigate(url, None);
        } else {
            self.tabs.push(Tab::new(&url, false));
            self.switch_to(self.tabs.len() - 1);
        }
    }

    /// Start tab `i`'s pending navigation: in-page jumps and the browser's own pages right
    /// away, web pages as a background task (see [`fetch_page`]).
    fn start_load(&mut self, i: usize) {
        let front = i == self.cur;
        let (tor, width) = (self.tor, self.width);
        let t = &mut self.tabs[i];
        let Some(go) = t.pending.take() else { return };
        let url = go.url;
        // a load still running in this tab is replaced
        if let Some(l) = t.loading.take() {
            l.task.cancel();
        }
        // in-page anchors
        if let (Some(doc), Some((base, frag))) = (&t.doc, url.split_once('#')) {
            if go.post.is_none() && doc.url.split('#').next() == Some(base) {
                t.scroll = doc.page.anchors.iter().find(|(id, _)| id == frag).map(|a| a.1).unwrap_or(0);
                t.status.clear();
                return;
            }
        }
        if url.starts_with("javascript:") || url.starts_with("mailto:") {
            t.status = "This browser doesn't run JavaScript or open mail links.".into();
            return;
        }
        if let Some(target) = url.strip_prefix("about:allow-http?") {
            web::allow_http(&web::host_of(target));
            t.pending = Some(Go { url: target.into(), post: None, push: false, scroll: 0 });
            return self.start_load(i);
        }
        if url.starts_with("about:") {
            // the browser's own pages are drawn, not loaded
            if go.push && t.url != url {
                let e = t.leave();
                if e.url != web::HOME {
                    t.back.push(e);
                }
                t.fwd.clear();
            }
            t.doc = None;
            t.pictures = None;
            t.scroll = 0;
            t.title = match url.as_str() {
                "about:history" => "History",
                "about:bookmarks" => "Bookmarks",
                "about:downloads" => "Downloads",
                "about:blank" => "Blank page",
                _ => "New tab",
            }
            .into();
            t.url = url;
            t.status.clear();
            if front {
                self.switch_to(i);
                if self.tabs[i].url != web::HOME {
                    self.focus = Focus::Search;
                }
            }
            return;
        }
        let route = if tor { Route::Tor } else { Route::Direct };
        let mut ask = Ask::new(&url, route, &web::party_of(&url, t.private), "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.8");
        ask.post = go.post;
        ask.referer = t.doc.as_ref().filter(|_| go.push).map(|d| d.url.clone());
        let slot = Arc::new(Mutex::new(LoadSlot { status: format!("Loading {}", web::host_of(&url)), outcome: None }));
        let shared = slot.clone();
        let private = t.private;
        let task = crate::task::spawn("browser page", move || {
            let mut status = |m: &str| shared.lock().status = m.into();
            let outcome = fetch_page(ask, private, width, &mut status);
            shared.lock().outcome = Some(outcome);
        });
        t.pictures = None;
        t.loading = Some(Loading { task, slot, push: go.push, scroll: go.scroll, since: crate::time::uptime_ms() });
    }

    /// Put finished loads on screen (any tab). True if something changed.
    fn finish_loads(&mut self) -> bool {
        let mut changed = false;
        for i in 0..self.tabs.len() {
            let front = i == self.cur;
            let t = &mut self.tabs[i];
            let Some(l) = &t.loading else { continue };
            let (status, outcome) = {
                let mut s = l.slot.lock();
                (s.status.clone(), s.outcome.take())
            };
            let Some(outcome) = outcome else {
                // still loading: the status line follows it
                if status != t.status {
                    t.status = status;
                    changed |= front;
                }
                continue;
            };
            let l = t.loading.take().unwrap();
            changed = true;
            t.status.clear();
            match outcome {
                Outcome::Download(_) => {
                    // the tab stays where it was
                    if front && self.focus != Focus::Address {
                        self.show_address();
                    }
                }
                Outcome::Page { mut doc, final_url } => {
                    crate::private_log!("browser: page shown after {} ms", crate::time::uptime_ms() - l.since);
                    if l.push && (t.url != web::HOME || t.doc.is_some()) && t.url != final_url {
                        let e = t.leave();
                        t.back.push(e);
                        t.fwd.clear();
                        let n = t.back.len();
                        for e in t.back.iter_mut().take(n.saturating_sub(KEEP_DOCS)) {
                            e.doc = None;
                        }
                    } else {
                        t.leave();
                    }
                    t.title = doc.title.clone();
                    t.scroll = l.scroll;
                    if let Some(frag) = final_url.split_once('#').map(|f| f.1) {
                        t.scroll = doc.page.anchors.iter().find(|(id, _)| id == frag).map(|a| a.1).unwrap_or(0);
                    }
                    t.url = final_url;
                    t.pictures = doc.fetch_images(&t.party());
                    t.settled = crate::time::uptime_ms();
                    if !t.private && doc.ok {
                        STORE.lock().visit(&t.url, &t.title);
                    }
                    t.doc = Some(doc);
                    if front {
                        self.find = None;
                        if self.focus != Focus::Address {
                            self.show_address();
                        }
                    }
                }
            }
        }
        changed
    }

    /// Put pictures that came in into their pages.
    fn finish_pictures(&mut self) -> bool {
        let now = crate::time::uptime_ms();
        let mut changed = false;
        for (i, t) in self.tabs.iter_mut().enumerate() {
            let (Some(crew), Some(doc)) = (&t.pictures, &mut t.doc) else { continue };
            let left = crew.left();
            changed |= doc.add_images(crew.take()) && i == self.cur;
            // laying out again moves text about, so not for every single picture
            if (left == 0 || now >= t.settled + 700) && doc.settle() {
                t.settled = crate::time::uptime_ms();
                // a big page gets it less often
                t.settled += (t.settled - now) * 10;
                t.scaled.clear();
                changed |= i == self.cur;
            }
            if left == 0 {
                t.pictures = None;
            }
        }
        changed
    }

    fn go_back(&mut self) {
        let t = self.tab();
        t.stop();
        if let Some(e) = t.back.pop() {
            let old = t.leave();
            t.fwd.push(old);
            t.show(e);
            self.arrived();
        }
    }

    fn go_forward(&mut self) {
        let t = self.tab();
        if let Some(e) = t.fwd.pop() {
            t.stop();
            let old = t.leave();
            t.back.push(old);
            t.show(e);
            self.arrived();
        }
    }

    /// The front tab shows another page.
    fn arrived(&mut self) {
        let cur = self.cur;
        self.switch_to(cur);
    }

    fn reload(&mut self) {
        let t = self.tab();
        if t.busy() {
            t.stop();
            self.show_address();
        } else if !t.own() {
            t.pending = Some(Go { url: t.url.clone(), post: None, push: false, scroll: t.scroll });
            let party = t.party();
            web::forget_files(&party);
        }
    }

    fn new_identity(&mut self) {
        for t in &mut self.tabs {
            t.stop();
        }
        web::new_identity();
        self.panel = Panel::None;
        self.tab().status = "New identity: cookies and cached files are gone, and Tor uses new paths from now on".into();
    }

    // ------------------------------------------------------------ forms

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
        // in the order they have in the page
        let mut order: Vec<usize> = (0..doc.page.fields.len()).filter(|&k| doc.page.fields[k].form == form && !doc.page.fields[k].name.is_empty()).collect();
        order.sort_by_key(|&k| doc.page.fields[k].node);
        for k in order {
            let f = &doc.page.fields[k];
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

    /// Start or stop typing in form field `f`.
    fn focus_field(&mut self, f: Option<usize>) {
        self.tab().focus_field = f;
        if let Some(f) = f {
            let v = self.field_value(f);
            // (the search line edits it: only one field is ever being typed in)
            self.search.set(&v);
            self.focus = Focus::Page;
        }
    }

    /// A click on the page itself.
    fn click_page(&mut self, x: i32, y: i32, right: bool, sys: &mut Sys) {
        let cur = self.cur;
        let Some(doc) = self.tabs[cur].doc.as_ref() else { return };
        let (px, py) = (x - self.view.x, y - self.view.y + self.tabs[cur].scroll);
        // form fields first
        let hit = doc.page.items.iter().find_map(|it| match it {
            Item::Field { r, field } if r.contains(px, py) => Some((*field, *r)),
            _ => None,
        });
        // or the label of one
        let named = |l: &str| l.strip_prefix(FOR).and_then(|n| n.parse().ok()).and_then(|n: usize| doc.page.fields.iter().position(|f| f.node == n));
        let hit = hit.or_else(|| doc.page.links.iter().find(|(r, _)| r.contains(px, py)).and_then(|(r, l)| Some((named(l)?, Rect { x: px - 8, ..*r }))));
        if let Some((f, r)) = hit.filter(|_| !right) {
            let field = &doc.page.fields[f];
            match field.kind {
                FieldKind::Submit => self.submit(f),
                FieldKind::Checkbox => {
                    let v = !self.field_checked(f);
                    self.tab().checks.insert(f, v);
                }
                FieldKind::Radio => {
                    let same: Vec<usize> = doc.page.fields.iter().enumerate().filter(|(_, x)| x.kind == FieldKind::Radio && x.name == field.name && x.form == field.form).map(|(k, _)| k).collect();
                    for k in same {
                        self.tab().checks.insert(k, k == f);
                    }
                }
                FieldKind::Select => {
                    let now = self.field_value(f);
                    let items = field.options.iter().map(|(v, label)| MenuItem::new(label.clone(), Action::App(AppCmd::Browser(cmd::SELECT, format!("{f}:{v}")))).checked(*v == now)).collect();
                    sys.actions.push(Action::ContextMenu(items));
                }
                FieldKind::Button | FieldKind::Hidden => {}
                _ => {
                    self.focus_field(Some(f));
                    self.search.click(px - r.x - 8, false);
                }
            }
            return;
        }
        let link = doc.page.links.iter().find(|(lr, l)| lr.contains(px, py) && !l.starts_with(FOR)).map(|(_, l)| web::resolve(&doc.url, l));
        self.focus_field(None);
        let app = |label: &str, c: u32, arg: &str| MenuItem::new(label, Action::App(AppCmd::Browser(c, arg.into())));
        match link {
            Some(l) if right => sys.actions.push(Action::ContextMenu(alloc::vec![
                app("Open in new tab", cmd::OPEN_NEW, &l).icon(Icon::Plus).hint("Ctrl+click"),
                app("Open in private tab", cmd::OPEN_PRIVATE, &l).icon(Icon::Shield),
                MenuItem::sep(),
                MenuItem::new("Copy link", Action::CopyText(l.clone())).icon(Icon::Copy),
            ])),
            Some(l) if crate::input::held().ctrl => {
                let private = self.tabs[cur].private;
                self.open_tab(&l, private, false);
            }
            Some(l) => self.navigate(l, None),
            None if right => {
                let t = &self.tabs[cur];
                let marked = STORE.lock().is_marked(&t.url);
                sys.actions.push(Action::ContextMenu(alloc::vec![
                    app("Back", cmd::BACK, "").icon(Icon::Back).hint("Alt+Left").enabled(!t.back.is_empty()),
                    app("Forward", cmd::FORWARD, "").icon(Icon::Forward).hint("Alt+Right").enabled(!t.fwd.is_empty()),
                    app("Reload", cmd::RELOAD, "").icon(Icon::Restart).hint("Ctrl+R"),
                    MenuItem::sep(),
                    app(if marked { "Remove bookmark" } else { "Bookmark this page" }, cmd::STAR, "").hint("Ctrl+D"),
                    app("Find on page", cmd::FIND, "").icon(Icon::Search).hint("Ctrl+F"),
                    MenuItem::new("Copy address", Action::CopyText(t.url.clone())).icon(Icon::Copy),
                ]));
            }
            None => {}
        }
    }

    // ------------------------------------------------------------ address bar

    /// Suggestions for what's typed: first what Enter does, then open tabs, bookmarks and
    /// history. All of it comes from this PC.
    fn suggest(&mut self) {
        self.suggestions.clear();
        self.pick = 0;
        let typed = self.addr.text();
        let t = typed.trim();
        if t.is_empty() {
            return;
        }
        let url = web::address_to_url(t);
        let search = url.contains("duckduckgo.com/html/?q=") && !t.contains("duckduckgo.com");
        self.suggestions.push(Suggestion { icon: if search { Icon::Search } else { Icon::Globe }, title: if search { format!("Search DuckDuckGo for \"{t}\"") } else { format!("Go to {t}") }, url, tab: None });
        let low = t.to_lowercase();
        for (i, tab) in self.tabs.iter().enumerate().filter(|(i, t)| *i != self.cur && t.url.starts_with("http")) {
            if (tab.title.to_lowercase().contains(&low) || web::host_of(&tab.url).contains(&low)) && self.suggestions.len() < 3 {
                self.suggestions.push(Suggestion { icon: Icon::Panes, title: format!("Switch to tab: {}", tab.title), url: tab.url.clone(), tab: Some(i) });
            }
        }
        for (url, title, marked) in STORE.lock().suggest(t, 6) {
            if !self.suggestions.iter().any(|s| s.url == url) {
                self.suggestions.push(Suggestion { icon: if marked { Icon::Star } else { Icon::Clock }, title, url, tab: None });
            }
        }
    }

    fn take_suggestion(&mut self, i: usize, new_tab: bool) {
        let Some(s) = self.suggestions.get(i) else {
            let url = web::address_to_url(&self.addr.text());
            return self.navigate(url, None);
        };
        match (s.tab, s.url.clone()) {
            (Some(t), _) => self.switch_to(t),
            (None, url) if new_tab => {
                let private = self.tabs[self.cur].private;
                self.open_tab(&url, private, true);
            }
            (None, url) => self.navigate(url, None),
        }
    }

    fn focus_address(&mut self) {
        self.focus = Focus::Address;
        self.focus_field(None);
        self.focus = Focus::Address;
        self.addr.select_all();
        self.panel = Panel::None;
    }

    fn star(&mut self) {
        let t = &self.tabs[self.cur];
        if t.url.starts_with("http") {
            let on = STORE.lock().toggle_mark(&t.url, &t.title);
            self.tab().status = if on { "Bookmarked" } else { "Bookmark removed" }.into();
        }
    }

    // ------------------------------------------------------------ find on page

    fn open_find(&mut self) {
        if self.tabs[self.cur].doc.is_some() {
            let f = self.find.get_or_insert_with(|| Find { text: LineEdit::default(), at: Vec::new(), cur: 0 });
            f.text.select_all();
            self.focus = Focus::Find;
        }
    }

    /// Look for the text all over the page; matches may run across words and links.
    fn search_page(&mut self) {
        let Some(find) = self.find.as_mut() else { return };
        find.at.clear();
        find.cur = 0;
        let low = |c: char| c.to_lowercase().next().unwrap_or(c);
        let needle: Vec<char> = find.text.text().chars().map(low).collect();
        let Some(doc) = self.tabs[self.cur].doc.as_ref().filter(|_| !needle.is_empty()) else { return };
        // the page's text, and which item and letter each character comes from
        let mut chars = Vec::new();
        let mut from = Vec::new();
        for (i, it) in doc.page.items.iter().enumerate() {
            if let Item::Text { text, .. } = it {
                for (k, c) in text.chars().enumerate() {
                    chars.push(low(c));
                    from.push((i, k));
                }
                chars.push(' ');
                from.push((i, usize::MAX));
            }
        }
        let mut k = 0;
        while k + needle.len() <= chars.len() && find.at.len() < 1000 {
            if chars[k..k + needle.len()] != needle[..] {
                k += 1;
                continue;
            }
            let mut areas: Vec<Rect> = Vec::new();
            let mut p = k;
            while p < k + needle.len() {
                let (item, first) = from[p];
                let mut last = first;
                while p < k + needle.len() && from[p].0 == item {
                    if from[p].1 != usize::MAX {
                        last = from[p].1;
                    }
                    p += 1;
                }
                if let (Item::Text { x, y, text, font: f, .. }, true) = (&doc.page.items[item], first != usize::MAX) {
                    let w = |n: usize| font::width(&text.chars().take(n).collect::<String>(), *f);
                    areas.push(Rect::new(x + w(first), *y, w(last + 1) - w(first), f.height() + 2));
                }
            }
            find.at.push(areas);
            k += needle.len();
        }
        // start at the first match that's on screen or below
        let top = self.tabs[self.cur].scroll;
        find.cur = find.at.iter().position(|a| a.first().is_some_and(|r| r.y >= top)).unwrap_or(0);
        self.show_match();
    }

    fn show_match(&mut self) {
        let Some(r) = self.find.as_ref().and_then(|f| f.at.get(f.cur)).and_then(|a| a.first()).copied() else { return };
        let h = self.view.h;
        let t = self.tab();
        if r.y < t.scroll + 20 || r.bottom() > t.scroll + h - 60 {
            t.scroll = r.y - h / 3;
        }
        self.scroll_by(0);
    }

    fn next_match(&mut self, back: bool) {
        if let Some(f) = self.find.as_mut().filter(|f| !f.at.is_empty()) {
            f.cur = if back { (f.cur + f.at.len() - 1) % f.at.len() } else { (f.cur + 1) % f.at.len() };
            self.show_match();
        }
    }

    // ------------------------------------------------------------ downloads

    /// Ask where to save a download that's waiting to be told.
    fn ask_where(&mut self, sys: &Sys) -> bool {
        if let Some(s) = &self.save_as {
            // (it may have been dealt with in another window)
            let waiting = downloads::with(|l| l.iter().any(|d| d.id == s.id && d.state == downloads::State::Asking));
            if waiting {
                return false;
            }
            self.save_as = None;
        }
        let Some((id, name)) = downloads::with(|l| l.iter().find(|d| d.state == downloads::State::Asking).map(|d| (d.id, d.name.clone()))) else { return false };
        let mut places: Vec<(String, String)> = ["Downloads", "Desktop", "Documents", "Pictures", "Music"].iter().map(|n| (n.to_string(), format!("/home/ghost/{n}"))).filter(|p| sys.vfs.is_dir(&p.1)).collect();
        for v in crate::storage::volumes::volumes() {
            let label = v.display_name();
            if let Some(m) = v.mount {
                places.push((label, m));
            }
        }
        places.truncate(9);
        self.save_as = Some(SaveAs { id, name: LineEdit::new(&name), dir: LineEdit::new(&self.last_dir), places });
        self.focus = Focus::SaveName;
        true
    }

    fn save_download(&mut self, sys: &mut Sys) {
        let Some(s) = self.save_as.take() else { return };
        let dir = crate::fs::normalize(s.dir.text().trim());
        let name: String = s.name.text().trim().chars().filter(|c| !"/\\<>:\"|?*".contains(*c)).collect();
        if name.is_empty() {
            self.save_as = Some(s);
            return;
        }
        if !sys.vfs.is_dir(&dir) {
            sys.vfs.mkdir_all(&dir);
        }
        // never over a file that's there already
        let (stem, ext) = match name.rsplit_once('.') {
            Some((a, b)) if !a.is_empty() && b.len() < 8 => (a.to_string(), format!(".{b}")),
            _ => (name.clone(), String::new()),
        };
        let mut path = crate::fs::join(&dir, &name);
        let mut n = 1;
        while sys.vfs.exists(&path) || downloads::with(|l| l.iter().any(|d| d.path == path)) {
            path = crate::fs::join(&dir, &format!("{stem} ({n}){ext}"));
            n += 1;
        }
        downloads::save_at(s.id, path);
        self.last_dir = dir;
        self.focus = Focus::Page;
        self.panel = Panel::Downloads;
    }

    fn cancel_save(&mut self, sys: &mut Sys) {
        if let Some(s) = self.save_as.take() {
            downloads::cancel(s.id, &mut sys.vfs);
            self.focus = Focus::Page;
        }
    }

    // ------------------------------------------------------------ scrolling

    fn max_scroll(&self) -> i32 {
        let t = &self.tabs[self.cur];
        match &t.doc {
            Some(d) => (d.page.height - self.view.h + 20).max(0),
            None => (self.list.height - self.view.h + 20).max(0),
        }
    }

    fn scroll_by(&mut self, dy: i32) {
        let m = self.max_scroll();
        let t = self.tab();
        t.scroll = (t.scroll + dy).clamp(0, m);
    }

    // ------------------------------------------------------------ menus

    fn main_menu(&self) -> Vec<MenuItem> {
        let app = |label: &str, c: u32, arg: &str| MenuItem::new(label, Action::App(AppCmd::Browser(c, arg.into())));
        let flip = |label: &str, key: &'static str| MenuItem::new(label, Action::SetSetting(key, !settings::on(key) as i32)).checked(settings::on(key));
        alloc::vec![
            app("New tab", cmd::NEW_TAB, "").icon(Icon::Plus).hint("Ctrl+T"),
            app("New private tab", cmd::NEW_PRIVATE, "").icon(Icon::Shield).hint("Ctrl+Shift+P"),
            app("Reopen closed tab", cmd::REOPEN, "").icon(Icon::Restart).hint("Ctrl+Shift+T").enabled(!STORE.lock().closed.is_empty()),
            app("All tabs", cmd::OVERVIEW, "").icon(Icon::Grid).hint("Ctrl+Shift+A"),
            MenuItem::sep(),
            app("Bookmarks", cmd::PAGE, "bookmarks").icon(Icon::Star).hint("Ctrl+Shift+O"),
            app("History", cmd::PAGE, "history").icon(Icon::Clock).hint("Ctrl+H"),
            app("Downloads", cmd::PAGE, "downloads").icon(Icon::Down).hint("Ctrl+J"),
            app("Find on page", cmd::FIND, "").icon(Icon::Search).hint("Ctrl+F"),
            MenuItem::sep(),
            flip("Bookmarks bar", "browser_bar"),
            flip("Tabs on the side", "browser_side_tabs"),
            flip("Continue where you left off", "browser_restore"),
            MenuItem::sep(),
            app("New identity", cmd::NEW_IDENTITY, "").icon(Icon::Onion).hint("Ctrl+Shift+U"),
            app("Clear browsing data", cmd::CLEAR, "").icon(Icon::Trash).hint("Ctrl+Shift+Del"),
            MenuItem::new("Browser settings", Action::Open(AppId::Settings, Some("network".into()))).icon(Icon::Gear),
        ]
    }

    fn tab_menu(&self, i: usize) -> Vec<MenuItem> {
        let arg = i.to_string();
        let app = |label: &str, c: u32| MenuItem::new(label, Action::App(AppCmd::Browser(c, arg.clone())));
        alloc::vec![
            app("Reload", cmd::RELOAD).icon(Icon::Restart),
            app("Duplicate", cmd::DUPLICATE).icon(Icon::Copy),
            app(if self.tabs[i].pinned { "Unpin tab" } else { "Pin tab" }, cmd::PIN),
            MenuItem::sep(),
            app("Close tab", cmd::CLOSE).hint("Ctrl+W"),
            app("Close other tabs", cmd::CLOSE_OTHERS).enabled(self.tabs.len() > 1),
            app("Close tabs after this one", cmd::CLOSE_RIGHT).enabled(i + 1 < self.tabs.len()),
            app("Reopen closed tab", cmd::REOPEN).hint("Ctrl+Shift+T"),
        ]
    }
}

/// Load a web page (runs as a background task): fetch it, then parse it and lay it out with
/// its style sheets. What isn't a page becomes a download; errors an error page.
fn fetch_page(ask: Ask, private: bool, width: i32, status: &mut dyn FnMut(&str)) -> Outcome {
    let url = ask.url.clone();
    let party = ask.party.clone();
    let mut tries = 0;
    let built = loop {
        let mut o = match web::open(&ask) {
            Ok(o) => o,
            Err(e) => break Err(e),
        };
        let kind = o.r.header("content-type").unwrap_or("").to_ascii_lowercase();
        let attached = o.r.header("content-disposition").is_some_and(|d| d.trim_start().to_ascii_lowercase().starts_with("attachment"));
        let text = kind.starts_with("text/") || kind.contains("json") || kind.contains("xml") || kind.contains("javascript");
        let image = kind.starts_with("image/") && !kind.contains("svg");
        if attached || !(kind.is_empty() || text || image) {
            return Outcome::Download(downloads::start(ask, o, private));
        }
        let body = match web::read_all(&mut o, 24 << 20) {
            Ok(b) => b,
            Err(e) => break Err(e),
        };
        // DuckDuckGo shows some Tor exit relays a bot check; another exit usually isn't asked
        let bot_check = ask.route == Route::Tor && web::host_of(&o.url).ends_with("duckduckgo.com") && body.windows(19).any(|w| w == b"bots use DuckDuckGo");
        if bot_check && tries < 1 {
            tries += 1;
            status("DuckDuckGo asked this Tor exit relay for a bot check; trying another exit");
            web::new_path(&party);
            continue;
        }
        let html = if kind.contains("html") || kind.is_empty() && body.starts_with(b"<") {
            web::to_text(&body)
        } else if image {
            web::keep_file(&party, &o.url, &kind, body);
            format!("<html><head><title>{}</title></head><body style='background:#222;text-align:center'><img src='{}'></body></html>", crate::fs::file_name(o.url.split('?').next().unwrap_or("")), o.url)
        } else {
            let text = web::to_text(&body).replace('&', "&amp;").replace('<', "&lt;");
            format!("<html><head><title>{}</title></head><body><pre>{}</pre></body></html>", web::host_of(&o.url), text)
        };
        break Ok((o.url, html));
    };
    let (final_url, html, ok) = match built {
        Ok((u, h)) => (u, h, true),
        // HTTPS-only mode upgraded a plain-HTTP address and HTTPS didn't work
        Err(e) if web::upgrade_url(&url).is_some() => (url.clone(), web::https_only_page(&url, &e), false),
        Err(e) => {
            let why = if e.contains("Tor") { format!("{e}. You can turn Tor off with the switch in the toolbar to browse directly.") } else { e };
            (url.clone(), web::error_page(&url, &why), false)
        }
    };
    let mut doc = Document::build(&final_url, &html, if ok { ask.route } else { Route::Direct }, &party, width, status);
    doc.ok = ok;
    if doc.via_tor {
        doc.exit = crate::tor::exit_name(&party).unwrap_or_default();
    }
    Outcome::Page { doc: Box::new(doc), final_url }
}

impl App for Browser {
    fn id(&self) -> AppId {
        AppId::Browser
    }
    fn title(&self) -> String {
        let t = &self.tabs[self.cur];
        format!("{} - {}", t.title, if t.private { "Private browsing" } else { "Browser" })
    }
    fn default_size(&self) -> (i32, i32) {
        (1240, 800)
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        let now = crate::time::uptime_ms();
        let mut changed = false;
        // animated GIF / WebP pictures on the page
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
        changed |= self.finish_loads();
        changed |= self.finish_pictures();
        changed |= self.ask_where(sys);
        // the window changed size: lay the page out again once it's done changing
        let (width, t) = (self.width, &mut self.tabs[self.cur]);
        if let Some(d) = t.doc.as_mut().filter(|d| d.width != width) {
            if now >= self.width_at + 250 {
                d.relayout(width);
                t.scaled.clear();
                changed = true;
            }
        }
        if self.panel == Panel::Overview {
            changed |= self.make_thumb();
        }
        let t = &mut self.tabs[self.cur];
        if t.busy() || t.status != self.noted.0 {
            self.noted = (t.status.clone(), now);
        } else if !t.status.is_empty() && now > self.noted.1 + 4000 {
            t.status.clear();
            changed = true;
        }
        // progress of downloads, twice a second
        self.ticks += 1;
        if self.ticks % 5 == 0 {
            let seen = downloads::with(|l| (l.len(), l.iter().map(|d| d.got).sum()));
            changed |= seen != core::mem::replace(&mut self.downloads_seen, seen);
        }
        if self.ticks % 10 == 0 {
            let saved: Vec<SavedTab> = self.tabs.iter().filter(|t| !t.private).map(Tab::save).collect();
            let cur = self.tabs[..self.cur].iter().filter(|t| !t.private).count().min(saved.len().saturating_sub(1));
            STORE.lock().save_session(self.window, Session { tabs: saved, cur });
        }
        // the caret, the clock and the spinner
        changed || (self.ticks % 3 == 0 && self.tabs.iter().any(Tab::busy)) || (self.ticks % 5 == 0 && (self.focus != Focus::Page || self.tabs[self.cur].focus_field.is_some()))
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.draw_all(cv, r, th, sys);
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        self.pointer(ev, sys)
    }

    fn command(&mut self, c: AppCmd, sys: &mut Sys) {
        let AppCmd::Browser(c, arg) = c else { return };
        let tab = arg.parse::<usize>().ok().filter(|&i| i < self.tabs.len());
        match c {
            cmd::NEW_TAB => self.open_tab(web::HOME, false, true),
            cmd::NEW_PRIVATE => self.open_tab(web::HOME, true, true),
            cmd::REOPEN => self.reopen_closed(),
            cmd::PAGE => self.own_page(&arg),
            cmd::NEW_IDENTITY => self.new_identity(),
            cmd::CLEAR => self.panel = Panel::Clear,
            cmd::OVERVIEW => self.open_overview(),
            cmd::PIN => {
                if let Some(i) = tab {
                    self.pin_tab(i);
                }
            }
            cmd::CLOSE => self.close_tab(tab.unwrap_or(self.cur)),
            cmd::CLOSE_OTHERS | cmd::CLOSE_RIGHT => {
                if let Some(keep) = tab {
                    for i in (0..self.tabs.len()).rev() {
                        if i > keep || c == cmd::CLOSE_OTHERS && i != keep && !self.tabs[i].pinned {
                            self.close_tab(i);
                        }
                    }
                }
            }
            cmd::DUPLICATE => {
                if let Some(i) = tab {
                    let (url, private) = (self.tabs[i].url.clone(), self.tabs[i].private);
                    self.cur = i;
                    self.open_tab(&url, private, true);
                }
            }
            cmd::RELOAD => {
                if let Some(i) = tab {
                    self.switch_to(i);
                }
                self.reload();
            }
            cmd::OPEN_NEW | cmd::OPEN_PRIVATE => {
                let private = c == cmd::OPEN_PRIVATE || self.tabs[self.cur].private;
                self.open_tab(&arg, private, c == cmd::OPEN_PRIVATE);
            }
            cmd::BACK => self.go_back(),
            cmd::FORWARD => self.go_forward(),
            cmd::STAR => self.star(),
            cmd::FIND => self.open_find(),
            cmd::UNMARK => {
                STORE.lock().toggle_mark(&arg, "");
            }
            cmd::MARK_LEFT | cmd::MARK_RIGHT => {
                let mut s = STORE.lock();
                if let Some(i) = s.marks.iter().position(|m| m.url == arg) {
                    s.move_mark(i, if c == cmd::MARK_LEFT { i.saturating_sub(1) } else { i + 1 });
                }
            }
            cmd::SELECT => {
                if let Some((f, v)) = arg.split_once(':') {
                    if let Ok(f) = f.parse() {
                        self.tab().values.insert(f, v.into());
                    }
                }
            }
            cmd::DROP_TILE => STORE.lock().toggle_shortcut(&arg, ""),
            cmd::OPEN_HERE => self.navigate(arg, None),
            _ => {}
        }
        let _ = sys;
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        let (ctrl, shift) = (k.mods.ctrl, k.mods.shift);
        let letter = match k.key {
            Key::Char(c) if ctrl => c.to_ascii_lowercase(),
            _ => '\0',
        };
        match (letter, shift) {
            ('t', true) => self.reopen_closed(),
            ('t', false) => self.open_tab(web::HOME, false, true),
            ('p' | 'n', true) => self.open_tab(web::HOME, true, true),
            ('w', _) => self.close_tab(self.cur),
            ('l', _) => self.focus_address(),
            ('r', _) => self.reload(),
            ('d', _) => self.star(),
            ('h', _) => self.own_page("history"),
            ('j', _) => self.own_page("downloads"),
            ('o', true) => self.own_page("bookmarks"),
            ('b', true) => settings::set("browser_bar", !settings::on("browser_bar") as i32),
            ('u', true) => self.new_identity(),
            ('a', true) => self.open_overview(),
            ('f', _) => self.open_find(),
            ('g', _) => self.next_match(shift),
            (c @ '1'..='9', _) => {
                let i = if c == '9' { self.tabs.len() - 1 } else { c as usize - '1' as usize };
                if i < self.tabs.len() {
                    self.switch_to(i);
                }
            }
            _ => match k.key {
                Key::Tab if ctrl => {
                    let n = self.tabs.len();
                    self.switch_to(if shift { (self.cur + n - 1) % n } else { (self.cur + 1) % n });
                }
                Key::Delete if ctrl && shift => self.panel = Panel::Clear,
                Key::Left if k.mods.alt => self.go_back(),
                Key::Right if k.mods.alt => self.go_forward(),
                Key::F(5) => self.reload(),
                Key::F(6) => self.focus_address(),
                _ => return self.typed(k, sys),
            },
        }
        true
    }
}

impl Browser {
    /// A key that isn't one of the browser's shortcuts: it goes to whatever has the focus.
    fn typed(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        match self.focus {
            Focus::Address => match k.key {
                Key::Enter => self.take_suggestion(self.pick, k.mods.alt),
                Key::Escape => {
                    if self.suggestions.is_empty() {
                        self.focus = Focus::Page;
                    }
                    self.suggestions.clear();
                    self.show_address();
                    self.addr.select_all();
                }
                Key::Down | Key::Up if !self.suggestions.is_empty() => {
                    let n = self.suggestions.len();
                    self.pick = if k.key == Key::Down { (self.pick + 1) % n } else { (self.pick + n - 1) % n };
                }
                Key::Tab => self.focus = Focus::Page,
                _ => {
                    if self.addr.key(k) {
                        self.suggest();
                    }
                }
            },
            Focus::SaveName | Focus::SaveDir => match k.key {
                Key::Enter => self.save_download(sys),
                Key::Escape => self.cancel_save(sys),
                Key::Tab => self.focus = if self.focus == Focus::SaveName { Focus::SaveDir } else { Focus::SaveName },
                _ => {
                    let first = self.focus == Focus::SaveName;
                    if let Some(s) = self.save_as.as_mut() {
                        if first { s.name.key(k) } else { s.dir.key(k) };
                    }
                }
            },
            Focus::Find => match k.key {
                Key::Escape => {
                    self.find = None;
                    self.focus = Focus::Page;
                }
                Key::Enter => self.next_match(k.mods.shift),
                _ => {
                    if self.find.as_mut().is_some_and(|f| f.text.key(k)) {
                        self.search_page();
                    }
                }
            },
            Focus::Search => match k.key {
                Key::Escape if self.panel == Panel::Overview => {
                    self.panel = Panel::None;
                    self.focus = Focus::Page;
                }
                Key::Escape => {
                    self.search.set("");
                    self.focus = Focus::Page;
                }
                Key::Enter if self.panel == Panel::Overview => {
                    if let Some(&i) = self.overview_tabs().first() {
                        self.switch_to(i);
                    }
                }
                Key::Down | Key::Up | Key::PageDown | Key::PageUp => return self.scroll_key(k.key),
                _ => {
                    if self.search.key(k) {
                        self.tab().scroll = 0;
                    }
                }
            },
            Focus::Page => {
                if let Some(f) = self.tabs[self.cur].focus_field {
                    let kind = self.tabs[self.cur].doc.as_ref().map(|d| d.page.fields[f].kind.clone());
                    match k.key {
                        Key::Enter if kind != Some(FieldKind::TextArea) => self.submit(f),
                        Key::Escape => self.focus_field(None),
                        Key::Tab => {
                            // the next field one can type in
                            let next = self.tabs[self.cur].doc.as_ref().and_then(|d| {
                                let n = d.page.fields.len();
                                (1..n).map(|k| (f + k) % n).find(|&k| matches!(d.page.fields[k].kind, FieldKind::Text | FieldKind::Password | FieldKind::TextArea))
                            });
                            self.focus_field(next.or(Some(f)));
                            self.search.select_all();
                        }
                        _ => {
                            if self.search.key(k) {
                                let v = self.search.text();
                                self.tab().values.insert(f, v);
                            }
                        }
                    }
                    return true;
                }
                match k.key {
                    Key::Escape if self.panel != Panel::None => self.panel = Panel::None,
                    Key::Escape if self.find.is_some() => self.find = None,
                    Key::Escape => self.tab().stop(),
                    Key::Backspace => self.go_back(),
                    key => return self.scroll_key(key),
                }
            }
        }
        true
    }

    fn scroll_key(&mut self, k: Key) -> bool {
        let page = self.view.h - 40;
        match k {
            Key::Down => self.scroll_by(60),
            Key::Up => self.scroll_by(-60),
            Key::PageDown | Key::Char(' ') => self.scroll_by(page),
            Key::PageUp => self.scroll_by(-page),
            Key::Home => self.tab().scroll = 0,
            Key::End => {
                let m = self.max_scroll();
                self.tab().scroll = m;
            }
            _ => return false,
        }
        true
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        STORE.lock().end_session(self.window);
    }
}
