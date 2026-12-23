//! What the browser remembers: history, bookmarks, finished downloads, new-tab shortcuts and
//! the open tabs. Kept as small text files in /system/config/browser (one record per line,
//! fields separated by tabs). Private tabs never get here.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

pub const DIR: &str = "/system/config/browser";
const MAX_VISITS: usize = 4000;
const MAX_DONE: usize = 200;

#[derive(Clone)]
pub struct Visit {
    /// UTC, seconds.
    pub time: i64,
    pub url: String,
    pub title: String,
}

/// A bookmark, or a shortcut on the new-tab page.
#[derive(Clone, PartialEq)]
pub struct Mark {
    pub url: String,
    pub title: String,
}

/// A finished download.
#[derive(Clone)]
pub struct Done {
    pub time: i64,
    pub url: String,
    pub path: String,
    pub size: u64,
}

/// A tab to open again.
#[derive(Clone, PartialEq)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    pub pinned: bool,
}

/// One window's tabs.
#[derive(Clone, PartialEq, Default)]
pub struct Session {
    pub tabs: Vec<SavedTab>,
    pub cur: usize,
}

#[derive(Default)]
pub struct Store {
    /// Oldest first.
    pub visits: Vec<Visit>,
    pub marks: Vec<Mark>,
    pub shortcuts: Vec<Mark>,
    pub done: Vec<Done>,
    /// Tabs closed lately (most recent last), for Ctrl+Shift+T.
    pub closed: Vec<SavedTab>,
    /// Open browser windows and their tabs.
    pub open: BTreeMap<u64, Session>,
    /// What was open when GH.OS.T last stopped; the first window takes it.
    pub last: Option<Session>,
    /// Files to write again.
    dirty: u8,
    dirty_since: u64,
    /// Goes up with every change, so pages showing a list know to redraw.
    pub version: u32,
}

const VISITS: u8 = 1;
const MARKS: u8 = 2;
const DONE: u8 = 4;
const TABS: u8 = 8;
const SHORTCUTS: u8 = 16;

pub static STORE: Mutex<Store> = Mutex::new(Store {
    visits: Vec::new(),
    marks: Vec::new(),
    shortcuts: Vec::new(),
    done: Vec::new(),
    closed: Vec::new(),
    open: BTreeMap::new(),
    last: None,
    dirty: 0,
    dirty_since: 0,
    version: 0,
});

/// A field as it's stored (tabs and line breaks would split the record).
fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn now() -> i64 {
    crate::drivers::rtc::epoch_now()
}

/// The same page, whatever part of it: without the fragment.
pub fn page_url(u: &str) -> &str {
    u.split('#').next().unwrap_or(u)
}

impl Store {
    fn touch(&mut self, what: u8) {
        if self.dirty == 0 {
            self.dirty_since = crate::time::uptime_ms();
        }
        self.dirty |= what;
        self.version += 1;
    }

    /// Remember a visit. Going back to the page just left doesn't count twice.
    pub fn visit(&mut self, url: &str, title: &str) {
        if !crate::settings::on("browser_history") || !(url.starts_with("http://") || url.starts_with("https://")) {
            return;
        }
        let (url, title) = (clean(url), clean(title));
        let t = now();
        match self.visits.iter_mut().rev().take(3).find(|v| page_url(&v.url) == page_url(&url)) {
            Some(v) => (v.time, v.title) = (t, title),
            None => self.visits.push(Visit { time: t, url, title }),
        }
        if self.visits.len() > MAX_VISITS {
            let extra = self.visits.len() - MAX_VISITS;
            self.visits.drain(..extra);
        }
        self.touch(VISITS);
    }

    pub fn remove_visit(&mut self, time: i64, url: &str) {
        self.visits.retain(|v| !(v.time == time && v.url == url));
        self.touch(VISITS);
    }

    /// Delete history from the last `secs` seconds (None: all of it).
    pub fn clear_history(&mut self, secs: Option<i64>) {
        let from = secs.map(|s| now() - s);
        self.visits.retain(|v| from.is_some_and(|f| v.time < f));
        self.closed.clear();
        self.touch(VISITS);
    }

    pub fn is_marked(&self, url: &str) -> bool {
        self.marks.iter().any(|m| page_url(&m.url) == page_url(url))
    }

    /// Add or remove a bookmark. Returns whether the page is bookmarked now.
    pub fn toggle_mark(&mut self, url: &str, title: &str) -> bool {
        let there = self.is_marked(url);
        if there {
            self.marks.retain(|m| page_url(&m.url) != page_url(url));
        } else {
            self.marks.push(Mark { url: clean(url), title: clean(title) });
        }
        self.touch(MARKS);
        !there
    }

    pub fn rename_mark(&mut self, url: &str, title: &str) {
        if let Some(m) = self.marks.iter_mut().find(|m| m.url == url) {
            m.title = clean(title);
            self.touch(MARKS);
        }
    }

    /// Move bookmark `from` to place `to`.
    pub fn move_mark(&mut self, from: usize, to: usize) {
        if from < self.marks.len() && to < self.marks.len() && from != to {
            let m = self.marks.remove(from);
            self.marks.insert(to, m);
            self.touch(MARKS);
        }
    }

    pub fn toggle_shortcut(&mut self, url: &str, title: &str) {
        let n = self.shortcuts.len();
        self.shortcuts.retain(|m| m.url != url);
        if self.shortcuts.len() == n {
            self.shortcuts.push(Mark { url: clean(url), title: clean(title) });
        }
        self.touch(SHORTCUTS);
    }

    pub fn add_done(&mut self, url: &str, path: &str, size: u64) {
        self.done.push(Done { time: now(), url: clean(url), path: clean(path), size });
        if self.done.len() > MAX_DONE {
            self.done.remove(0);
        }
        self.touch(DONE);
    }

    pub fn remove_done(&mut self, i: usize) {
        if i < self.done.len() {
            self.done.remove(i);
            self.touch(DONE);
        }
    }

    pub fn clear_done(&mut self) {
        self.done.clear();
        self.touch(DONE);
    }

    /// Remember a window's tabs.
    pub fn save_session(&mut self, window: u64, s: Session) {
        if self.open.get(&window) != Some(&s) {
            self.open.insert(window, s);
            self.touch(TABS);
        }
    }

    /// A window closed. The last one's tabs stay, to be opened again; another's go to the
    /// recently closed ones.
    pub fn end_session(&mut self, window: u64) {
        let Some(s) = self.open.remove(&window) else { return };
        if self.open.is_empty() {
            self.last = Some(s);
        } else {
            self.closed.extend(s.tabs.into_iter().filter(|t| t.url.starts_with("http")));
        }
        self.touch(TABS);
    }

    pub fn tab_closed(&mut self, t: SavedTab) {
        self.closed.push(t);
        if self.closed.len() > 30 {
            self.closed.remove(0);
        }
    }

    /// Pages for what's typed in the address bar, best first: (address, title, bookmarked).
    /// Only what this PC remembers is looked at; nothing is sent anywhere.
    pub fn suggest(&self, typed: &str, max: usize) -> Vec<(String, String, bool)> {
        let words: Vec<String> = typed.to_lowercase().split_whitespace().map(Into::into).collect();
        if words.is_empty() {
            return Vec::new();
        }
        let t = now();
        // address -> (score, title, bookmarked)
        let mut found: BTreeMap<&str, (i64, &str, bool)> = BTreeMap::new();
        let score = |url: &str, title: &str| -> i64 {
            let bare = page_url(url).split("://").nth(1).unwrap_or(url).trim_start_matches("www.").to_lowercase();
            let title = title.to_lowercase();
            let mut s = 0;
            for w in &words {
                let w = w.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.");
                s += if bare.starts_with(w) {
                    100
                } else if bare.split('/').next().unwrap_or("").contains(w) {
                    40
                } else if title.split(' ').any(|x| x.starts_with(w)) {
                    30
                } else if bare.contains(w) || title.contains(w) {
                    12
                } else {
                    return 0;
                };
            }
            s
        };
        for v in self.visits.iter().rev() {
            let e = found.entry(page_url(&v.url));
            match e {
                alloc::collections::btree_map::Entry::Occupied(mut o) => o.get_mut().0 += 3,
                alloc::collections::btree_map::Entry::Vacant(e) => {
                    let s = score(&v.url, &v.title);
                    if s > 0 {
                        // visited lately counts for more
                        let days = (t - v.time).max(0) / 86_400;
                        e.insert((s + (20 - days).max(0), &v.title, false));
                    }
                }
            }
        }
        for m in &self.marks {
            let s = score(&m.url, &m.title);
            if s > 0 {
                let e = found.entry(page_url(&m.url)).or_insert((s, &m.title, true));
                e.0 += 25;
                e.2 = true;
            }
        }
        let mut v: Vec<_> = found.into_iter().map(|(u, (s, t, b))| (s, u.to_string(), t.to_string(), b)).collect();
        v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.len().cmp(&b.1.len())));
        v.truncate(max);
        v.into_iter().map(|(_, u, t, b)| (u, t, b)).collect()
    }

    /// The sites visited most: for the new-tab page while it has no shortcuts of its own.
    pub fn top_sites(&self, max: usize) -> Vec<Mark> {
        let mut n: BTreeMap<String, (u32, i64)> = BTreeMap::new();
        // (the search engine is a keystroke away already)
        for v in self.visits.iter().filter(|v| super::site_of(&super::host_of(&v.url)) != "duckduckgo.com") {
            let e = n.entry(super::host_of(&v.url)).or_default();
            e.0 += 1;
            e.1 = v.time;
        }
        let mut v: Vec<_> = n.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v.into_iter().take(max).map(|(h, _)| Mark { url: alloc::format!("https://{h}/"), title: h.trim_start_matches("www.").into() }).collect()
    }
}

/// Load everything at start.
pub fn load(vfs: &crate::fs::Vfs) {
    let read = |n: &str| vfs.read(&alloc::format!("{DIR}/{n}")).map(|d| String::from_utf8_lossy(&d).into_owned()).unwrap_or_default();
    fn rows(t: &str, n: usize) -> Vec<Vec<String>> {
        t.lines().map(|l| l.split('\t').map(Into::into).collect::<Vec<String>>()).filter(|f| f.len() >= n).collect()
    }
    let marks = |t: &str| rows(t, 2).into_iter().map(|f| Mark { url: f[0].clone(), title: f[1].clone() }).collect::<Vec<_>>();
    let mut s = STORE.lock();
    s.visits = rows(&read("history"), 3).into_iter().map(|f| Visit { time: f[0].parse().unwrap_or(0), url: f[1].clone(), title: f[2].clone() }).collect();
    s.marks = marks(&read("bookmarks"));
    s.shortcuts = marks(&read("shortcuts"));
    s.done = rows(&read("downloads"), 4).into_iter().map(|f| Done { time: f[0].parse().unwrap_or(0), size: f[1].parse().unwrap_or(0), path: f[2].clone(), url: f[3].clone() }).collect();
    let tabs = read("tabs");
    let list: Vec<SavedTab> = rows(&tabs, 4).into_iter().map(|f| SavedTab { pinned: f[0] == "pinned", url: f[2].clone(), title: f[3].clone() }).collect();
    if !list.is_empty() {
        let cur = rows(&tabs, 4).iter().position(|f| f[1] == "front").unwrap_or(0);
        s.last = Some(Session { tabs: list, cur });
    }
}

/// Write what changed (from the desktop's tick; changes are gathered for a moment first).
pub fn save(vfs: &mut crate::fs::Vfs) {
    let mut s = STORE.lock();
    if s.dirty == 0 || crate::time::uptime_ms() < s.dirty_since + 1500 {
        return;
    }
    let dirty = core::mem::take(&mut s.dirty);
    vfs.mkdir_all(DIR);
    let mut put = |n: &str, t: String| {
        let _ = vfs.write(&alloc::format!("{DIR}/{n}"), t.as_bytes());
    };
    let marks = |v: &[Mark]| v.iter().map(|m| alloc::format!("{}\t{}\n", m.url, m.title)).collect::<String>();
    if dirty & VISITS != 0 {
        put("history", s.visits.iter().map(|v| alloc::format!("{}\t{}\t{}\n", v.time, v.url, v.title)).collect());
    }
    if dirty & MARKS != 0 {
        put("bookmarks", marks(&s.marks));
    }
    if dirty & SHORTCUTS != 0 {
        put("shortcuts", marks(&s.shortcuts));
    }
    if dirty & DONE != 0 {
        put("downloads", s.done.iter().map(|d| alloc::format!("{}\t{}\t{}\t{}\n", d.time, d.size, d.path, d.url)).collect());
    }
    if dirty & TABS != 0 {
        let mut t = String::new();
        let one;
        let all: Vec<&Session> = if s.open.is_empty() {
            one = s.last.clone().unwrap_or_default();
            alloc::vec![&one]
        } else {
            s.open.values().collect()
        };
        for w in all {
            for (i, x) in w.tabs.iter().enumerate() {
                t.push_str(&alloc::format!("{}\t{}\t{}\t{}\n", if x.pinned { "pinned" } else { "-" }, if i == w.cur { "front" } else { "-" }, clean(&x.url), clean(&x.title)));
            }
        }
        put("tabs", t);
    }
}
