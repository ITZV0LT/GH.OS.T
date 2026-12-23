//! The browser's own pages: new tab, history, bookmarks and downloads.

use super::chrome::{Do, badge, download_row};
use super::*;
use crate::drivers::rtc;
use crate::gfx::{blend, icons};
use crate::ui::widgets;

enum Row {
    /// A day, or a part of the list.
    Head(String),
    /// left (time or size), title, address or folder, what it opens, and its key for removing.
    Entry { left: String, title: String, sub: String, open: Do, drop: Do, file: bool },
}

const ROW: i32 = 44;
const HEAD: i32 = 46;
const TOP: i32 = 130;

/// The rows of a list page, made again only when something changed.
#[derive(Default)]
pub(super) struct List {
    made: Option<(String, String, u32)>,
    rows: Vec<Row>,
    pub(super) height: i32,
}

impl List {
    pub(super) fn reset(&mut self) {
        self.made = None;
        self.rows.clear();
        self.height = 0;
    }

    fn make(&mut self, url: &str, query: &str) {
        let store = STORE.lock();
        let key = (url.to_string(), query.to_string(), store.version);
        if self.made.as_ref() == Some(&key) {
            return;
        }
        self.rows.clear();
        let q = query.to_lowercase();
        let matches = |a: &str, b: &str| q.split_whitespace().all(|w| a.to_lowercase().contains(w) || b.to_lowercase().contains(w));
        let off = crate::tz::display_offset();
        let today = (rtc::epoch_now() + off * 60).div_euclid(86400);
        let mut day = i64::MIN;
        let mut date = |rows: &mut Vec<Row>, t: i64| {
            let d = (t + off * 60).div_euclid(86400);
            if d != day {
                day = d;
                let c = rtc::from_epoch(t, off);
                let name = format!("{} {} {}", rtc::WEEKDAYS[c.weekday as usize], c.day, rtc::MONTHS[c.month as usize - 1]);
                rows.push(Row::Head(match today - d {
                    0 => format!("Today, {name}"),
                    1 => format!("Yesterday, {name}"),
                    _ => format!("{name} {}", c.year),
                }));
            }
            let c = rtc::from_epoch(t, off);
            format!("{:02}:{:02}", c.hour, c.minute)
        };
        match url {
            "about:history" => {
                for v in store.visits.iter().rev().filter(|v| matches(&v.title, &v.url)) {
                    let left = date(&mut self.rows, v.time);
                    self.rows.push(Row::Entry { left, title: v.title.clone(), sub: v.url.clone(), open: Do::Open(v.url.clone()), drop: Do::DropVisit(v.time, v.url.clone()), file: false });
                }
            }
            "about:bookmarks" => {
                for m in store.marks.iter().filter(|m| matches(&m.title, &m.url)) {
                    self.rows.push(Row::Entry { left: String::new(), title: m.title.clone(), sub: m.url.clone(), open: Do::Open(m.url.clone()), drop: Do::DropMark(m.url.clone()), file: false });
                }
            }
            _ => {
                for (i, d) in store.done.iter().enumerate().rev().filter(|(_, d)| matches(&d.path, &d.url)) {
                    let left = date(&mut self.rows, d.time);
                    self.rows.push(Row::Entry {
                        left,
                        title: crate::fs::file_name(&d.path).into(),
                        sub: format!("{}, from {}", crate::fs::human_size(d.size), web::host_of(&d.url)),
                        open: Do::OpenFile(d.path.clone()),
                        drop: Do::DropDone(i),
                        file: true,
                    });
                }
            }
        }
        self.height = self.rows.iter().map(|r| if matches!(r, Row::Head(_)) { HEAD } else { ROW }).sum();
        self.made = Some(key);
    }
}

impl Browser {
    pub(super) fn draw_own(&mut self, cv: &mut Canvas, all: Rect, th: &Theme, sys: &Sys) {
        let old = cv.set_clip(all.intersect(&cv.clip()));
        match self.tabs[self.cur].url.as_str() {
            "about:history" | "about:bookmarks" | "about:downloads" => self.draw_list(cv, all, th, sys),
            "about:blank" => cv.fill(all, 0xFFFFFF),
            _ => self.draw_home(cv, all, th),
        }
        cv.set_clip(old);
    }

    fn draw_list(&mut self, cv: &mut Canvas, all: Rect, th: &Theme, sys: &Sys) {
        cv.fill(all, th.surface);
        let url = self.tabs[self.cur].url.clone();
        self.list.make(&url, &self.search.text());
        let w = (all.w - 40).min(860);
        let x = all.x + (all.w - w) / 2;
        let scroll = self.tabs[self.cur].scroll;
        let mut y = all.y + TOP - scroll;
        // downloads that aren't in the list of finished ones
        let mut active = 0;
        if url == "about:downloads" {
            let hover = self.hover.clone();
            let hits = &mut self.hits;
            downloads::with(|l| {
                for d in l.iter().rev().filter(|d| d.private || d.state != downloads::State::Done) {
                    let r = Rect::new(x, y, w, 52);
                    cv.round_rect(r, 8, th.surface2, 255);
                    download_row(cv, th, hits, &hover, r, d);
                    y += 58;
                    active += 58;
                }
            });
        }
        for row in &self.list.rows {
            match row {
                Row::Head(name) => {
                    if y + HEAD > all.y && y < all.bottom() {
                        font::draw(cv, x + 4, y + 20, name, th.dim, Style::Bold);
                    }
                    y += HEAD;
                }
                Row::Entry { left, title, sub, open, drop, file } => {
                    if y + ROW > all.y && y < all.bottom() {
                        let r = Rect::new(x, y, w, ROW - 2);
                        let hot = self.panel == Panel::None && r.contains(self.pointer_at.0, self.pointer_at.1);
                        if hot {
                            cv.round_rect(r, 8, th.hover, 255);
                        }
                        self.hits.push((r, open.clone()));
                        let mut tx = x + 12;
                        if !left.is_empty() {
                            font::draw(cv, tx, widgets::text_y(r, Style::Small), left, th.faint, Style::Small);
                            tx += 52;
                        }
                        let ir = Rect::new(tx, r.y + (r.h - 22) / 2, 22, 22);
                        if *file { icons::draw(cv, Icon::File, ir, th.accent) } else { badge(cv, ir, sub) }
                        let room = r.right() - tx - 34 - if *file { 84 } else { 48 };
                        font::draw_fit(cv, tx + 34, r.y + 4, title, th.text, Style::Body, room);
                        font::draw_fit(cv, tx + 34, r.y + 23, sub, th.dim, Style::Small, room);
                        let xb = Rect::new(r.right() - 38, r.y + 6, 30, 30);
                        widgets::icon_button(cv, th, xb, Icon::Close, self.hover.as_ref() == Some(drop), false);
                        self.hits.push((xb, drop.clone()));
                        if let (true, Do::OpenFile(p)) = (*file, open) {
                            let fb = Rect::new(xb.x - 34, xb.y, 30, 30);
                            let what = Do::ShowFile(p.clone());
                            widgets::icon_button(cv, th, fb, Icon::Folder, self.hover.as_ref() == Some(&what), false);
                            self.hits.push((fb, what));
                        }
                    }
                    y += ROW;
                }
            }
        }
        if self.list.rows.is_empty() && active == 0 {
            let none = match (self.search.is_empty(), url.as_str()) {
                (false, _) => "Nothing matches that.",
                (_, "about:history") if !settings::on("browser_history") => "History is turned off in Settings.",
                (_, "about:history") => "Pages you visit show up here. Private tabs never do.",
                (_, "about:bookmarks") => "Click the star in the address bar to keep a page here.",
                _ => "Files you download show up here.",
            };
            font::draw_center(cv, all.x, all.w, all.y + TOP + 50, none, th.dim, Style::Body);
        }
        self.list.height = y + scroll - all.y;
        // the head stays put while the list scrolls under it
        let head = Rect::new(all.x, all.y, all.w - chrome::SCROLLBAR, TOP - 14);
        cv.fill(head, th.surface);
        self.hits.push((head, Do::Nothing));
        let (name, button) = match url.as_str() {
            "about:history" => ("History", Some(("Clear data", Do::AskClear))),
            "about:bookmarks" => ("Bookmarks", None),
            _ => ("Downloads", Some(("Clear list", Do::ClearDone))),
        };
        font::draw(cv, x, all.y + 22, name, th.text, Style::Big);
        let fr = Rect::new(x, all.y + 68, w - if button.is_some() { 140 } else { 0 }, 36);
        self.search.draw(cv, th, fr, 24, &format!("Search {}", name.to_lowercase()), self.focus == Focus::Search, sys.blink);
        icons::draw(cv, Icon::Search, Rect::new(fr.x + 10, fr.y + 10, 16, 16), th.dim);
        self.hits.push((fr, Do::Field(Focus::Search, 24)));
        if let Some((label, what)) = button {
            let b = Rect::new(x + w - 128, fr.y, 128, 36);
            widgets::button(cv, th, b, label, false, self.hover.as_ref() == Some(&what));
            self.hits.push((b, what));
        }
        if scroll > 0 {
            cv.hline(all.x, head.bottom(), head.w, th.border);
        }
    }

    /// Behind the new-tab page. Returns whether light text goes on it.
    fn home_back(&self, cv: &mut Canvas, all: Rect, th: &Theme) -> bool {
        match settings::get("browser_home_back") {
            2 => {
                let wall = crate::ui::WALL.lock();
                let (w, h, px) = (wall.0, wall.1, &wall.2);
                if px.len() < (w * h).max(1) as usize {
                    cv.fill(all, th.bg);
                    return true;
                }
                // cover the page, a bit darker so text can be read on it
                let scale = ((all.w << 8) / w).max((all.h << 8) / h).max(1);
                let (ox, oy) = ((w - (all.w << 8) / scale) / 2, (h - (all.h << 8) / scale) / 2);
                let clip = all.intersect(&cv.clip());
                for y in clip.y..clip.bottom() {
                    let sy = (oy + ((y - all.y) << 8) / scale).clamp(0, h - 1);
                    let line = &px[(sy * w) as usize..((sy + 1) * w) as usize];
                    let at = (y * cv.w) as usize;
                    let out = &mut cv.buf[at + clip.x as usize..at + clip.right() as usize];
                    for (k, o) in out.iter_mut().enumerate() {
                        let fx = ((clip.x - all.x + k as i32) << 8) / scale + ox;
                        let p = line[fx.clamp(0, w - 1) as usize];
                        *o = ((p >> 1) & 0x7F7F7F) + ((p >> 3) & 0x1F1F1F);
                    }
                }
                true
            }
            1 => {
                // light falling in from the top
                let private = self.tabs[self.cur].private;
                let c = if private { 0x6D4BC3 } else { th.accent };
                for y in 0..all.h {
                    let d = (all.h - y) as u32;
                    let a = d * d / (all.h as u32 * all.h as u32 / 70).max(1);
                    cv.fill(Rect::new(all.x, all.y + y, all.w, 1), blend(th.surface, c, a));
                }
                false
            }
            _ => {
                cv.fill(all, th.surface);
                false
            }
        }
    }

    fn draw_home(&mut self, cv: &mut Canvas, all: Rect, th: &Theme) {
        self.list.height = 0;
        let on_wall = self.home_back(cv, all, th);
        let (text, dim) = if on_wall { (0xFFFFFF, 0xD5DAE0) } else { (th.text, th.dim) };
        let private = self.tabs[self.cur].private;
        let mut y = all.y + (all.h / 7).max(20);
        if private {
            icons::draw(cv, Icon::Shield, Rect::new(all.x + all.w / 2 - 28, y, 56, 56), 0xB79BFF);
            font::draw_center(cv, all.x, all.w, y + 70, "Private tab", text, Style::Big);
            y += 122;
        } else if settings::on("browser_home_clock") {
            let t = crate::ui::local_time();
            font::draw_center(cv, all.x, all.w, y, &format!("{:02}:{:02}", t.hour, t.minute), text, Style::Huge);
            font::draw_center(cv, all.x, all.w, y + Style::Huge.height() + 10, &format!("{} {} {}", rtc::WEEKDAYS[t.weekday as usize], t.day, rtc::MONTHS[t.month as usize - 1]), dim, Style::Body);
            y += Style::Huge.height() + 58;
        } else {
            icons::draw(cv, Icon::Ghost, Rect::new(all.x + all.w / 2 - 32, y, 64, 64), th.accent);
            y += 94;
        }
        // the search box: typing goes to the address bar, with its suggestions
        let w = (all.w - 60).min(580);
        let sr = Rect::new(all.x + (all.w - w) / 2, y, w, 48);
        cv.round_rect(sr, 24, th.bg, if on_wall { 215 } else { 255 });
        cv.round_stroke(sr, 24, if self.hover == Some(Do::Address) { th.accent } else { th.border }, 255);
        icons::draw(cv, if self.tor { Icon::Onion } else { Icon::Search }, Rect::new(sr.x + 18, sr.y + 15, 18, 18), if self.tor { 0xC99BEA } else { th.dim });
        font::draw_fit(cv, sr.x + 48, widgets::text_y(sr, Style::Body), if self.tor { "Search DuckDuckGo through Tor, or type an address" } else { "Search DuckDuckGo or type an address" }, th.dim, Style::Body, w - 70);
        self.hits.push((sr, Do::Address));
        y += 84;
        if private {
            let lines = [
                "This PC forgets private tabs: no history, and their cookies and files are wiped when the last one closes.",
                if self.tor { "Tor is on, so sites and your internet provider can't tell who visits what." } else { "Tor is off: sites and your internet provider still see where you go." },
                "Files you save stay on your drive.",
            ];
            for l in lines {
                for part in widgets::wrap(l, w) {
                    font::draw_center(cv, all.x, all.w, y, &part, dim, Style::Body);
                    y += 22;
                }
                y += 6;
            }
        } else if settings::on("browser_home_tiles") {
            let (tiles, own) = {
                let s = STORE.lock();
                if s.shortcuts.is_empty() { (s.top_sites(7), false) } else { (s.shortcuts.iter().take(15).cloned().collect::<Vec<_>>(), true) }
            };
            let (tw, gap) = (104, 12);
            let cols = ((all.w - 40) / (tw + gap)).clamp(1, 6);
            let n = tiles.len() as i32 + 1;
            for k in 0..n {
                let in_row = cols.min(n - k / cols * cols);
                let left = all.x + (all.w - in_row * (tw + gap) + gap) / 2;
                let r = Rect::new(left + k % cols * (tw + gap), y + k / cols * 108, tw, 98);
                let tile = tiles.get(k as usize);
                let what = tile.map_or(Do::AddTile, |t| Do::Open(t.url.clone()));
                if self.hover.as_ref() == Some(&what) {
                    cv.round_rect(r, 12, th.hover, if on_wall { 150 } else { 255 });
                }
                let ir = Rect::new(r.x + (tw - 48) / 2, r.y + 12, 48, 48);
                match tile {
                    Some(t) => {
                        badge(cv, ir, &t.url);
                        let name = if own || !t.title.is_empty() { t.title.clone() } else { web::host_of(&t.url) };
                        let nw = font::width(&name, Style::Small).min(tw - 8);
                        font::draw_fit(cv, r.x + (tw - nw) / 2, r.y + 70, &name, text, Style::Small, tw - 8);
                    }
                    None => {
                        cv.circle(ir.x as f32 + 24.0, ir.y as f32 + 24.0, 24.0, th.surface2, if on_wall { 160 } else { 255 });
                        icons::draw(cv, Icon::Plus, ir.inset(15), th.dim);
                        font::draw_center(cv, r.x, tw, r.y + 70, "Add shortcut", dim, Style::Small);
                    }
                }
                self.hits.push((r, what));
            }
        }
        let c = Rect::new(all.right() - 136, all.bottom() - 46, 120, 32);
        cv.round_rect(c, 16, if self.hover == Some(Do::Customize) { th.hover } else { th.surface2 }, if on_wall { 190 } else { 255 });
        icons::draw(cv, Icon::Palette, Rect::new(c.x + 12, c.y + 8, 16, 16), th.dim);
        font::draw(cv, c.x + 36, widgets::text_y(c, Style::Small), "Customize", th.text, Style::Small);
        self.hits.push((c, Do::Customize));
    }
}
