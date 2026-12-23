//! Everything around the page: tabs, toolbar, bookmarks bar, suggestions and the panels that
//! open over the page; and what clicks on them do.

use super::*;
use crate::gfx::{blend, icons};
use crate::ui::widgets;

const TABS_H: i32 = 40;
const BAR_H: i32 = 46;
const MARKS_H: i32 = 32;
const SIDE_W: i32 = 224;
const SIDE_ROW: i32 = 36;
const PINNED_W: i32 = 44;
pub(super) const SCROLLBAR: i32 = 12;

/// What a place in the window does when clicked.
#[derive(Clone, PartialEq)]
pub(super) enum Do {
    /// Nothing, but it covers what's under it.
    Nothing,
    Page,
    ScrollBar,
    /// Close the panel that's open.
    Dismiss,
    Back,
    Forward,
    Reload,
    Address,
    Site,
    Star,
    Tor,
    Downloads,
    Menu,
    NewTab,
    Tab(usize),
    CloseTab(usize),
    /// A row under the address bar.
    Take(usize),
    /// A text field; the number is the room kept for its icon.
    Field(Focus, i32),
    Open(String),
    /// Bookmarks that don't fit on the bar.
    MoreMarks(usize),
    OwnPage(&'static str),
    // the site panel
    NewCircuit,
    ForgetSite,
    // find
    FindNext(bool),
    FindClose,
    // saving a download
    Place(String),
    Save,
    CancelSave,
    // downloads
    Pause(u32),
    Resume(u32),
    Cancel(u32),
    ClearDone,
    OpenFile(String),
    ShowFile(String),
    DropDone(usize),
    // clear data
    ClearNow,
    ClearRange(usize),
    ClearWhat(usize),
    AskClear,
    // the browser's own pages
    AddTile,
    Customize,
    DropVisit(i64, String),
    DropMark(String),
}

pub(super) struct Drag {
    tab: usize,
    /// Where in the tab it was grabbed, along the strip.
    grab: i32,
    start: i32,
    at: i32,
    moved: bool,
}

const RANGES: [(&str, Option<i64>); 4] = [("Last hour", Some(3600)), ("Last day", Some(86400)), ("Last week", Some(7 * 86400)), ("Everything", None)];

/// A round badge with a site's first letter, in a colour of its own.
pub(super) fn badge(cv: &mut Canvas, r: Rect, url: &str) {
    const COLORS: [u32; 10] = [0x3B82F6, 0x10A37F, 0xE0563F, 0x9B5DE5, 0xD9822B, 0x0FA3B1, 0xD6458B, 0x5C7C2F, 0x6366F1, 0x8A6D3B];
    let host = web::host_of(url);
    let site = web::site_of(&host);
    let h = site.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    cv.circle(r.x as f32 + r.w as f32 / 2.0, r.y as f32 + r.h as f32 / 2.0, r.w as f32 / 2.0, COLORS[(h % 10) as usize], 255);
    let letter: String = site.chars().next().unwrap_or('?').to_uppercase().collect();
    let style = if r.w >= 40 { Style::Big } else if r.w >= 24 { Style::Bold } else { Style::Small };
    font::draw_center(cv, r.x, r.w, widgets::text_y(r, style), &letter, 0xFFFFFF, style);
}

/// A turning ring of dots, for "loading".
fn spinner(cv: &mut Canvas, r: Rect, c: u32) {
    const AT: [(f32, f32); 8] = [(0.0, -1.0), (0.7, -0.7), (1.0, 0.0), (0.7, 0.7), (0.0, 1.0), (-0.7, 0.7), (-1.0, 0.0), (-0.7, -0.7)];
    let now = (crate::time::uptime_ms() / 120) as usize;
    let (cx, cy, rad) = (r.x as f32 + r.w as f32 / 2.0, r.y as f32 + r.h as f32 / 2.0, r.w as f32 * 0.4);
    for (i, (x, y)) in AT.iter().enumerate() {
        let age = (now + 8 - i) % 8;
        cv.circle(cx + x * rad, cy + y * rad, r.w as f32 * 0.1, c, 255 - age as u32 * 28);
    }
}

fn icon_at(cv: &mut Canvas, icon: Icon, r: Rect, size: i32, c: u32) {
    icons::draw(cv, icon, Rect::new(r.x + (r.w - size) / 2, r.y + (r.h - size) / 2, size, size), c);
}

/// How far a download is, in words.
fn progress(d: &downloads::Download) -> String {
    use crate::fs::human_size;
    use downloads::State::*;
    let size = match d.total {
        Some(t) => format!("{} of {}", human_size(d.got), human_size(t)),
        None => human_size(d.got),
    };
    match &d.state {
        Asking => format!("Where should it go? {size}"),
        Running => match (d.rate, d.total) {
            (0, _) => size,
            (r, Some(t)) => {
                let s = t.saturating_sub(d.got) / r;
                let left = if s >= 3600 { format!("{} h {} min", s / 3600, s / 60 % 60) } else if s >= 60 { format!("{} min", s / 60 + 1) } else { format!("{} s", s + 1) };
                format!("{size}, {}/s, {left} left", human_size(r))
            }
            (r, None) => format!("{size}, {}/s", human_size(r)),
        },
        Paused => format!("Paused, {size}"),
        Done => human_size(d.got),
        Failed(e) => format!("Failed: {e}"),
    }
}

/// One download: name, how far it is, and what can be done with it.
pub(super) fn download_row(cv: &mut Canvas, th: &Theme, hits: &mut Vec<(Rect, Do)>, hover: &Option<Do>, r: Rect, d: &downloads::Download) {
    use downloads::State::*;
    let icon = match d.state {
        Failed(_) => Icon::Warning,
        Done => Icon::File,
        _ => Icon::Down,
    };
    icons::draw(cv, icon, Rect::new(r.x + 12, r.y + 14, 22, 22), if matches!(d.state, Failed(_)) { th.bad } else { th.accent });
    let mut x = r.right() - 8;
    let mut add = |cv: &mut Canvas, icon: Icon, what: Do| {
        x -= 32;
        let b = Rect::new(x, r.y + 10, 30, 30);
        widgets::icon_button(cv, th, b, icon, *hover == Some(what.clone()), false);
        hits.push((b, what));
    };
    match d.state {
        Running | Asking => add(cv, Icon::Close, Do::Cancel(d.id)),
        _ => add(cv, Icon::Trash, Do::Cancel(d.id)),
    }
    match d.state {
        Running => add(cv, Icon::Pause, Do::Pause(d.id)),
        Paused | Failed(_) => add(cv, Icon::Restart, Do::Resume(d.id)),
        Done => add(cv, Icon::Folder, Do::ShowFile(d.path.clone())),
        Asking => {}
    }
    let w = x - r.x - 56;
    font::draw_fit(cv, r.x + 46, r.y + 8, &d.name, th.text, Style::Body, w);
    font::draw_fit(cv, r.x + 46, r.y + 28, &progress(d), if matches!(d.state, Failed(_)) { th.bad } else { th.dim }, Style::Small, w);
    if matches!(d.state, Running | Paused | Asking) {
        let bar = Rect::new(r.x + 46, r.bottom() - 7, w, 3);
        cv.round_rect(bar, 1, th.border, 255);
        if let Some(p) = d.permille() {
            cv.round_rect(Rect { w: (bar.w as i64 * p as i64 / 1000) as i32, ..bar }, 1, th.accent, 255);
        }
    }
    if matches!(d.state, Done) {
        hits.push((Rect::new(r.x, r.y, x - r.x, r.h), Do::OpenFile(d.path.clone())));
    }
}

impl Browser {
    pub(super) fn draw_all(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        self.tab_rects.clear();
        cv.fill(r, th.surface);
        let side = settings::on("browser_side_tabs");
        let mut y = r.y;
        if !side {
            self.draw_strip(cv, Rect::new(r.x, y, r.w, TABS_H), th);
            y += TABS_H;
        }
        let bar = Rect::new(r.x, y, r.w, BAR_H);
        self.draw_toolbar(cv, bar, th, sys);
        y += BAR_H;
        if settings::on("browser_bar") && !STORE.lock().marks.is_empty() {
            self.draw_marks(cv, Rect::new(r.x, y, r.w, MARKS_H), th);
            y += MARKS_H;
        }
        cv.hline(r.x, y - 1, r.w, th.border);
        let mut x = r.x;
        if side {
            self.draw_side(cv, Rect::new(r.x, y, SIDE_W, r.bottom() - y), th);
            x += SIDE_W;
        }
        // ---- the page
        let view = Rect::new(x, y, r.right() - x - SCROLLBAR, r.bottom() - y);
        self.view = view;
        if view.w != self.width {
            self.width = view.w;
            self.width_at = crate::time::uptime_ms();
        }
        self.hits.push((view, Do::Page));
        let all = Rect { w: view.w + SCROLLBAR, ..view };
        if self.panel == Panel::Overview {
            self.draw_overview(cv, all, th, sys);
            return;
        }
        self.scroll_by(0);
        let t = &self.tabs[self.cur];
        if t.doc.is_some() {
            self.draw_page(cv, all);
        } else if t.own() {
            self.draw_own(cv, all, th, sys);
        } else {
            cv.fill(all, th.surface);
            let c = Rect::new(all.x + all.w / 2 - 14, all.y + all.h / 3, 28, 28);
            if t.busy() {
                spinner(cv, c, th.accent);
                font::draw_center(cv, all.x, all.w, c.bottom() + 14, &web::host_of(t.pending.as_ref().map_or(&t.url, |p| &p.url)), th.dim, Style::Body);
            }
        }
        let content = self.max_scroll() + view.h;
        if content > view.h {
            let track = Rect::new(view.right(), view.y, SCROLLBAR, view.h);
            self.hits.push((track, Do::ScrollBar));
            let h = (view.h as i64 * view.h as i64 / content as i64).max(30) as i32;
            let y = view.y + ((view.h - h) as i64 * self.tabs[self.cur].scroll as i64 / (content - view.h).max(1) as i64) as i32;
            let wide = self.hover == Some(Do::ScrollBar) || self.bar_drag;
            cv.round_rect(Rect::new(track.x + 2, y, SCROLLBAR - 4, h), 4, 0x8A95A1, if wide { 255 } else { 170 });
        }
        self.draw_status(cv, view, th);
        self.draw_find(cv, view, th, sys);
        // ---- over it
        if self.save_as.is_some() {
            self.draw_save(cv, r, th, sys);
        } else if self.panel == Panel::Clear {
            self.draw_clear(cv, r, th);
        } else if self.panel != Panel::None {
            self.hits.push((r, Do::Dismiss));
            if self.panel == Panel::Downloads { self.draw_downloads(cv, bar, th) } else { self.draw_site(cv, th) }
        } else if self.focus == Focus::Address && !self.suggestions.is_empty() {
            self.draw_suggestions(cv, th);
        }
    }

    // ------------------------------------------------------------ tabs

    fn hot(&self, d: &Do) -> bool {
        self.hover.as_ref() == Some(d)
    }

    /// A tab in the strip or the side list.
    fn draw_tab(&mut self, cv: &mut Canvas, i: usize, tr: Rect, th: &Theme, side: bool) {
        let active = i == self.cur;
        let (hot, hot_x) = (self.hot(&Do::Tab(i)) || self.hot(&Do::CloseTab(i)), self.hot(&Do::CloseTab(i)));
        self.hits.push((tr, Do::Tab(i)));
        let t = &self.tabs[i];
        let face = if t.private { blend(th.surface, 0x6D4BC3, 70) } else { th.surface };
        if active {
            let shape = if side { tr } else { Rect { h: tr.h + 8, ..tr } };
            cv.round_rect(shape, 8, if side { blend(face, th.accent, 45) } else { face }, 255);
        } else if hot {
            cv.round_rect(tr, 8, th.hover, 255);
        } else if t.private {
            cv.round_rect(tr, 8, face, 110);
        }
        let small = t.pinned && !side;
        let ir = Rect::new(if small { tr.x + (tr.w - 18) / 2 } else { tr.x + 10 }, tr.y + (tr.h - 18) / 2, 18, 18);
        if t.busy() {
            spinner(cv, ir, th.accent);
        } else if t.private && t.own() {
            icons::draw(cv, Icon::Shield, ir, 0xB79BFF);
        } else if t.own() {
            let icon = match t.url.as_str() {
                "about:history" => Icon::Clock,
                "about:bookmarks" => Icon::Star,
                "about:downloads" => Icon::Down,
                _ => Icon::Ghost,
            };
            icons::draw(cv, icon, ir, if active { th.accent } else { th.dim });
        } else {
            badge(cv, ir, &t.url);
        }
        if small {
            return;
        }
        let x_room = if active || hot { 28 } else { 6 };
        font::draw_fit(cv, tr.x + 36, widgets::text_y(tr, Style::Small), &t.title, if active { th.text } else { th.dim }, Style::Small, tr.w - 40 - x_room - if t.pinned { 18 } else { 0 });
        if t.pinned {
            icons::draw(cv, Icon::Pin, Rect::new(tr.right() - 22 - if active || hot { 24 } else { 0 }, tr.y + (tr.h - 14) / 2, 14, 14), th.faint);
        }
        if active || hot {
            let xb = Rect::new(tr.right() - 27, tr.y + (tr.h - 22) / 2, 22, 22);
            self.hits.push((xb, Do::CloseTab(i)));
            if hot_x {
                cv.round_rect(xb, 5, th.border, 255);
            }
            icon_at(cv, Icon::Close, xb, 12, if hot_x { th.text } else { th.dim });
        }
    }

    fn draw_strip(&mut self, cv: &mut Canvas, strip: Rect, th: &Theme) {
        cv.fill(strip, th.bg);
        let n = self.tabs.len() as i32;
        let pinned = self.tabs.iter().filter(|t| t.pinned).count() as i32;
        let room = strip.w - 12 - 40;
        let w = ((room - pinned * PINNED_W) / (n - pinned).max(1)).clamp(96, 230);
        let left = |i: usize| (i as i32).min(pinned) * PINNED_W + (i as i32 - pinned).max(0) * w;
        // with more tabs than fit, the one in front stays in view
        let total = left(n as usize);
        let wide = if (self.cur as i32) < pinned { PINNED_W } else { w };
        let mut off = self.strip_scroll.clamp((left(self.cur) + wide - room).max(0), left(self.cur).max(0));
        off = off.clamp(0, (total - room).max(0));
        self.strip_scroll = off;
        let area = Rect::new(strip.x + 6, strip.y, room, strip.h);
        let old = cv.set_clip(area.intersect(&cv.clip()));
        let mut held = None;
        for i in 0..self.tabs.len() {
            let tw = if self.tabs[i].pinned { PINNED_W } else { w };
            let mut tr = Rect::new(area.x + left(i) - off, strip.y + 6, tw - 3, strip.h - 6);
            self.tab_rects.push(tr);
            if let Some(d) = self.drag.as_ref().filter(|d| d.tab == i && d.moved) {
                tr.x = (d.at - d.grab).clamp(area.x, area.x + (total - off - tw).min(room - tw).max(0));
                held = Some(tr);
                continue;
            }
            if tr.right() > area.x && tr.x < area.right() {
                self.draw_tab(cv, i, tr, th, false);
                // a line between two quiet tabs
                if i + 1 < self.tabs.len() && i != self.cur && i + 1 != self.cur {
                    cv.vline(tr.right() + 1, tr.y + 9, tr.h - 18, th.border);
                }
            }
        }
        if let (Some(tr), Some(i)) = (held, self.drag.as_ref().map(|d| d.tab)) {
            self.draw_tab(cv, i, tr, th, false);
        }
        cv.set_clip(old);
        let nb = Rect::new((area.x + total - off + 4).min(area.right() + 4), strip.y + 7, 30, 28);
        widgets::icon_button(cv, th, nb, Icon::Plus, self.hot(&Do::NewTab), false);
        self.hits.push((nb, Do::NewTab));
    }

    fn draw_side(&mut self, cv: &mut Canvas, r: Rect, th: &Theme) {
        cv.fill(r, th.bg);
        cv.vline(r.right() - 1, r.y, r.h, th.border);
        let nb = Rect::new(r.x + 8, r.y + 8, r.w - 17, 32);
        if self.hot(&Do::NewTab) {
            cv.round_rect(nb, 8, th.hover, 255);
        }
        icons::draw(cv, Icon::Plus, Rect::new(nb.x + 12, nb.y + 8, 16, 16), th.dim);
        font::draw(cv, nb.x + 36, widgets::text_y(nb, Style::Small), "New tab", th.dim, Style::Small);
        self.hits.push((nb, Do::NewTab));
        let area = Rect::new(r.x, r.y + 46, r.w - 1, r.h - 50);
        let total = self.tabs.len() as i32 * SIDE_ROW;
        self.side_scroll = self.side_scroll.clamp(0, (total - area.h).max(0));
        let old = cv.set_clip(area.intersect(&cv.clip()));
        let mut held = None;
        for i in 0..self.tabs.len() {
            let mut tr = Rect::new(area.x + 8, area.y + i as i32 * SIDE_ROW - self.side_scroll, area.w - 16, SIDE_ROW - 3);
            self.tab_rects.push(tr);
            if let Some(d) = self.drag.as_ref().filter(|d| d.tab == i && d.moved) {
                tr.y = (d.at - d.grab).clamp(area.y, area.bottom() - tr.h);
                held = Some((i, tr));
            } else if tr.bottom() > area.y && tr.y < area.bottom() {
                self.draw_tab(cv, i, tr, th, true);
            }
        }
        if let Some((i, tr)) = held {
            self.draw_tab(cv, i, tr, th, true);
        }
        cv.set_clip(old);
    }

    // ------------------------------------------------------------ toolbar

    fn draw_toolbar(&mut self, cv: &mut Canvas, bar: Rect, th: &Theme, sys: &Sys) {
        let private = self.tabs[self.cur].private;
        cv.fill(bar, if private { blend(th.surface, 0x6D4BC3, 70) } else { th.surface });
        let by = bar.y + 7;
        let t = &self.tabs[self.cur];
        let (can_back, can_fwd, busy) = (!t.back.is_empty(), !t.fwd.is_empty(), t.busy());
        let (web_page, marked) = (t.url.starts_with("http"), STORE.lock().is_marked(&t.url));
        let secure = t.url.starts_with("https://");
        let b = |s: &mut Self, cv: &mut Canvas, x: i32, icon: Icon, what: Do, on: bool| {
            let br = Rect::new(x, by, 32, 32);
            if on && s.hot(&what) {
                cv.round_rect(br, 7, th.hover, 255);
            }
            icon_at(cv, icon, br, 18, if on { th.text } else { th.faint });
            s.hits.push((br, what));
        };
        b(self, cv, bar.x + 8, Icon::Back, Do::Back, can_back);
        b(self, cv, bar.x + 42, Icon::Forward, Do::Forward, can_fwd);
        b(self, cv, bar.x + 76, if busy { Icon::Close } else { Icon::Restart }, Do::Reload, true);
        b(self, cv, bar.right() - 40, Icon::More, Do::Menu, true);
        b(self, cv, bar.right() - 74, Icon::Down, Do::Downloads, true);
        // the downloads button fills up
        let (active, done, total) = downloads::with(|l| {
            l.iter().filter(|d| d.state == downloads::State::Running).fold((0, 0, 0), |a, d| (a.0 + 1, a.1 + d.got, a.2 + d.total.unwrap_or(d.got * 2)))
        });
        if active > 0 {
            let pr = Rect::new(bar.right() - 72, by + 29, 28, 3);
            cv.round_rect(pr, 1, th.border, 255);
            cv.round_rect(Rect { w: (pr.w as u64 * done / total.max(1)) as i32, ..pr }, 1, th.accent, 255);
        }
        // Tor switch
        let tor_r = Rect::new(bar.right() - 178, by + 1, 98, 30);
        let (bg, fg) = if self.tor { (blend(th.surface, 0x7D4698, 110), 0xE6C9FF) } else { (th.surface2, th.dim) };
        cv.round_rect(tor_r, 15, bg, 255);
        if self.hot(&Do::Tor) {
            cv.round_stroke(tor_r, 15, th.accent, 255);
        }
        icons::draw(cv, Icon::Onion, Rect::new(tor_r.x + 10, tor_r.y + 6, 18, 18), fg);
        font::draw(cv, tor_r.x + 35, widgets::text_y(tor_r, Style::Small), if self.tor { "Tor on" } else { "Tor off" }, fg, Style::Small);
        self.hits.push((tor_r, Do::Tor));
        // address
        let ar = Rect::new(bar.x + 116, by, tor_r.x - bar.x - 126, 32);
        self.address_at = ar;
        let focused = self.focus == Focus::Address;
        cv.round_rect(ar, 16, th.bg, 255);
        cv.round_stroke(ar, 16, if focused { th.accent } else { th.border }, 255);
        self.hits.push((ar, Do::Address));
        let ir = Rect::new(ar.x + 4, ar.y + 3, 28, 26);
        if focused || !web_page {
            icon_at(cv, if private { Icon::Shield } else { Icon::Search }, ir, 16, if private { 0xB79BFF } else { th.dim });
        } else {
            if self.hot(&Do::Site) || self.panel == Panel::Site {
                cv.round_rect(ir, 13, th.hover, 255);
            }
            icon_at(cv, if secure { Icon::Lock } else { Icon::Warning }, ir, 16, if secure { th.ok } else { th.warn });
            self.hits.push((ir, Do::Site));
        }
        let star = Rect::new(ar.right() - 34, ar.y + 2, 30, 28);
        if web_page {
            if self.hot(&Do::Star) {
                cv.round_rect(star, 14, th.hover, 255);
            }
            icon_at(cv, if marked { Icon::Star } else { Icon::StarEmpty }, star, 17, if marked { 0xF5B301 } else { th.dim });
            self.hits.push((star, Do::Star));
        }
        let tr = Rect::new(ar.x + 38, ar.y, ar.w - 38 - 40, ar.h);
        let url = self.addr.text();
        if focused || !url.starts_with("http") {
            let hint = if private { "Search or type an address (private tab)" } else if self.tor { "Search privately or type an address" } else { "Search or type an address" };
            self.addr.draw_text(cv, th, tr, hint, focused, sys.blink);
        } else {
            // the site stands out from the rest of the address
            let shown = url.strip_prefix("https://").unwrap_or(&url);
            let host = shown.find(|c| "/?#".contains(c)).filter(|_| !shown.starts_with("http:")).unwrap_or(shown.len());
            let rest = if shown[host..] == *"/" { "" } else { &shown[host..] };
            let y = widgets::text_y(tr, Style::Body);
            let w = font::draw_fit(cv, tr.x, y, &shown[..host], th.text, Style::Body, tr.w);
            font::draw_fit(cv, tr.x + w, y, rest, th.dim, Style::Body, tr.w - w);
        }
    }

    fn draw_marks(&mut self, cv: &mut Canvas, r: Rect, th: &Theme) {
        let marks = STORE.lock().marks.clone();
        let mut x = r.x + 8;
        for (i, m) in marks.iter().enumerate() {
            let w = (font::width(&m.title, Style::Small) + 38).clamp(60, 190);
            if x + w > r.right() - 40 {
                let b = Rect::new(r.right() - 36, r.y + 1, 28, 26);
                let what = Do::MoreMarks(i);
                widgets::icon_button(cv, th, b, Icon::More, self.hot(&what), false);
                self.hits.push((b, what));
                break;
            }
            let b = Rect::new(x, r.y + 1, w, 26);
            let what = Do::Open(m.url.clone());
            if self.hot(&what) {
                cv.round_rect(b, 6, th.hover, 255);
            }
            badge(cv, Rect::new(b.x + 7, b.y + 5, 16, 16), &m.url);
            font::draw_fit(cv, b.x + 29, widgets::text_y(b, Style::Small), &m.title, th.text, Style::Small, w - 36);
            self.hits.push((b, what));
            x += w + 2;
        }
    }

    fn draw_suggestions(&mut self, cv: &mut Canvas, th: &Theme) {
        let a = self.address_at;
        let r = Rect::new(a.x, a.bottom() + 5, a.w, self.suggestions.len() as i32 * 38 + 10);
        widgets::panel(cv, th, r);
        self.hits.push((r, Do::Nothing));
        for (i, s) in self.suggestions.iter().enumerate() {
            let row = Rect::new(r.x + 5, r.y + 5 + i as i32 * 38, r.w - 10, 36);
            if i == self.pick || self.hover == Some(Do::Take(i)) {
                cv.round_rect(row, 7, if i == self.pick { th.accent_soft() } else { th.hover }, 255);
            }
            self.hits.push((row, Do::Take(i)));
            icons::draw(cv, s.icon, Rect::new(row.x + 10, row.y + 10, 16, 16), if s.icon == Icon::Star { 0xF5B301 } else { th.dim });
            let y = widgets::text_y(row, Style::Body);
            let title = if s.title.is_empty() { &s.url } else { &s.title };
            let w = font::draw_fit(cv, row.x + 38, y, title, th.text, Style::Body, row.w * 3 / 5);
            if i > 0 && !s.title.is_empty() {
                font::draw_fit(cv, row.x + 52 + w, y + 1, s.url.trim_start_matches("https://"), th.faint, Style::Small, row.w - w - 66);
            }
        }
    }

    // ------------------------------------------------------------ over the page

    /// The page, with what the search found marked on it.
    fn draw_page(&mut self, cv: &mut Canvas, all: Rect) {
        let caret = (self.search.caret(), self.search.selection());
        let view = self.view;
        let t = &mut self.tabs[self.cur];
        let Some(doc) = &t.doc else { return };
        cv.fill(all, doc.background);
        let mut look = paint::Look { scroll: t.scroll, focus: t.focus_field, caret: caret.0, sel: caret.1, values: &t.values, checks: &t.checks, scaled: &mut t.scaled };
        paint::page(cv, view, &doc.page, &doc.images, doc.background, &mut look);
        if let Some(f) = &self.find {
            let old = cv.set_clip(view.intersect(&cv.clip()));
            for (i, areas) in f.at.iter().enumerate() {
                for a in areas {
                    let a = a.offset(view.x, view.y - t.scroll);
                    if a.bottom() > view.y && a.y < view.bottom() {
                        cv.fill_a(a, if i == f.cur { 0xFF7A00 } else { 0xFFD400 }, 110);
                    }
                }
            }
            cv.set_clip(old);
        }
    }

    fn draw_status(&mut self, cv: &mut Canvas, view: Rect, th: &Theme) {
        let t = &self.tabs[self.cur];
        let status = if t.busy() {
            let tor = if self.tor { crate::tor::status() } else { String::new() };
            if !tor.is_empty() {
                format!("Tor: {tor}")
            } else if t.status.is_empty() {
                "Loading...".into()
            } else {
                format!("{}{}", t.status, if self.tor { " through Tor..." } else { "..." })
            }
        } else if let Some(l) = &self.hover_link {
            l.clone()
        } else {
            t.status.clone()
        };
        if status.is_empty() {
            return;
        }
        let w = (font::width(&status, Style::Small) + 20).min(view.w - 20);
        let sr = Rect::new(view.x + 8, view.bottom() - 32, w, 26);
        cv.round_rect(sr, 6, th.surface2, 245);
        cv.round_stroke(sr, 6, th.border, 255);
        font::draw_fit(cv, sr.x + 10, widgets::text_y(sr, Style::Small), &status, th.text, Style::Small, sr.w - 18);
    }

    fn draw_find(&mut self, cv: &mut Canvas, view: Rect, th: &Theme, sys: &Sys) {
        let hover = self.hover.clone();
        let focused = self.focus == Focus::Find;
        let Some(f) = self.find.as_mut() else { return };
        let r = Rect::new(view.right() - 420, view.y + 8, 410, 46);
        widgets::panel(cv, th, r);
        self.hits.push((r, Do::Nothing));
        let fr = Rect::new(r.x + 8, r.y + 7, 214, 32);
        f.text.draw(cv, th, fr, 0, "Find on this page", focused, sys.blink);
        self.hits.push((fr, Do::Field(Focus::Find, 0)));
        let n = if f.text.is_empty() { String::new() } else if f.at.is_empty() { "None".into() } else { format!("{} of {}", f.cur + 1, f.at.len()) };
        font::draw_center(cv, fr.right(), 84, widgets::text_y(fr, Style::Small), &n, th.dim, Style::Small);
        for (i, (icon, what)) in [(Icon::Up, Do::FindNext(true)), (Icon::Down, Do::FindNext(false)), (Icon::Close, Do::FindClose)].into_iter().enumerate() {
            let b = Rect::new(r.x + 306 + i as i32 * 33, r.y + 7, 31, 32);
            widgets::icon_button(cv, th, b, if icon == Icon::Down { Icon::Lower } else { icon }, hover == Some(what.clone()), false);
            self.hits.push((b, what));
        }
    }

    fn draw_site(&mut self, cv: &mut Canvas, th: &Theme) {
        let t = &self.tabs[self.cur];
        let secure = t.url.starts_with("https://");
        let (via_tor, exit, blocked) = t.doc.as_ref().map_or((false, String::new(), 0), |d| (d.via_tor, d.exit.clone(), d.blocked));
        let ok = t.doc.as_ref().is_some_and(|d| d.ok);
        let cookies = web::cookie_count(&t.party());
        let r = Rect::new(self.address_at.x, self.address_at.bottom() + 5, 400, 264);
        widgets::panel(cv, th, r);
        self.hits.push((r, Do::Nothing));
        badge(cv, Rect::new(r.x + 16, r.y + 14, 26, 26), &t.url);
        font::draw_fit(cv, r.x + 52, r.y + 18, &web::host_of(&t.url), th.text, Style::Bold, r.w - 68);
        let mut y = r.y + 54;
        let mut line = |icon: Icon, c: u32, a: &str, b: &str| {
            icons::draw(cv, icon, Rect::new(r.x + 20, y + 4, 18, 18), c);
            font::draw_fit(cv, r.x + 52, y - 1, a, th.text, Style::Body, r.w - 66);
            font::draw_fit(cv, r.x + 52, y + 17, b, th.dim, Style::Small, r.w - 66);
            y += 42;
        };
        if !ok {
            line(Icon::Warning, th.warn, "This page didn't load", "Nothing was received from the site.");
        } else if secure {
            line(Icon::Lock, th.ok, "Secure connection", "Encrypted, and the site proved who it is.");
        } else {
            line(Icon::Warning, th.warn, "Not secure", "Others on the way can read and change this page.");
        }
        if via_tor {
            line(Icon::Onion, 0xC99BEA, "Through Tor", &if exit.is_empty() { "The site doesn't see your address.".into() } else { format!("The site sees the exit relay \"{exit}\", not you.") });
        } else {
            line(Icon::Globe, th.dim, "Direct", "The site sees your internet address.");
        }
        line(Icon::Shield, th.dim, &match blocked { 0 => "No ads or trackers blocked".into(), 1 => "1 ad or tracker blocked".into(), n => format!("{n} ads and trackers blocked") }, &match cookies { 0 => "No cookies".into(), 1 => "1 cookie, forgotten at shutdown".into(), n => format!("{n} cookies, forgotten at shutdown") });
        let b1 = Rect::new(r.x + 16, r.bottom() - 48, 180, 34);
        let b2 = Rect::new(r.x + 204, r.bottom() - 48, 180, 34);
        if via_tor {
            widgets::button(cv, th, b1, "New Tor path", false, self.hover == Some(Do::NewCircuit));
            self.hits.push((b1, Do::NewCircuit));
        }
        widgets::button(cv, th, b2, "Clear site data", false, self.hover == Some(Do::ForgetSite));
        self.hits.push((b2, Do::ForgetSite));
    }

    fn draw_downloads(&mut self, cv: &mut Canvas, bar: Rect, th: &Theme) {
        let hover = self.hover.clone();
        let hits = &mut self.hits;
        downloads::with(|l| {
            let n = l.len().min(6) as i32;
            let r = Rect::new(bar.right() - 428, bar.bottom() + 2, 420, 52 + (n * 54).max(60) + 50);
            widgets::panel(cv, th, r);
            hits.push((r, Do::Nothing));
            font::draw(cv, r.x + 16, r.y + 15, "Downloads", th.text, Style::Bold);
            if n == 0 {
                font::draw(cv, r.x + 16, r.y + 62, "Nothing here right now.", th.dim, Style::Body);
            }
            for (k, d) in l.iter().rev().take(6).enumerate() {
                download_row(cv, th, hits, &hover, Rect::new(r.x + 4, r.y + 46 + k as i32 * 54, r.w - 8, 52), d);
            }
            let b1 = Rect::new(r.x + 12, r.bottom() - 44, 190, 34);
            let b2 = Rect::new(r.right() - 202, r.bottom() - 44, 190, 34);
            widgets::button(cv, th, b1, "All downloads", false, hover == Some(Do::OwnPage("downloads")));
            hits.push((b1, Do::OwnPage("downloads")));
            if l.iter().any(|d| matches!(d.state, downloads::State::Done | downloads::State::Failed(_))) {
                widgets::button(cv, th, b2, "Clear finished", false, hover == Some(Do::ClearDone));
                hits.push((b2, Do::ClearDone));
            }
        });
    }

    /// Darken the window behind a question.
    fn shade(&mut self, cv: &mut Canvas, r: Rect, w: i32, h: i32, th: &Theme) -> Rect {
        cv.fill_a(r, 0, 120);
        self.hits.push((r, Do::Nothing));
        let p = Rect::new(r.x + (r.w - w) / 2, r.y + ((r.h - h) / 3).max(10), w, h);
        widgets::panel(cv, th, p);
        p
    }

    fn draw_save(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &Sys) {
        let p = self.shade(cv, r, 560, 356, th);
        let hover = self.hover.clone();
        let focus = self.focus;
        let Some(s) = self.save_as.as_mut() else { return };
        let (site, size) = downloads::with(|l| l.iter().find(|d| d.id == s.id).map(|d| (web::host_of(&d.url), progress_size(d)))).unwrap_or_default();
        font::draw(cv, p.x + 22, p.y + 18, "Save this file?", th.text, Style::Title);
        font::draw_fit(cv, p.x + 22, p.y + 48, &format!("From {site}{size}"), th.dim, Style::Small, p.w - 44);
        font::draw(cv, p.x + 22, p.y + 76, "Name", th.dim, Style::Small);
        let nr = Rect::new(p.x + 22, p.y + 94, p.w - 44, 34);
        s.name.draw(cv, th, nr, 0, "File name", focus == Focus::SaveName, sys.blink);
        self.hits.push((nr, Do::Field(Focus::SaveName, 0)));
        font::draw(cv, p.x + 22, p.y + 140, "Folder", th.dim, Style::Small);
        let dr = Rect::new(p.x + 22, p.y + 158, p.w - 44, 34);
        s.dir.draw(cv, th, dr, 0, "/home/ghost/Downloads", focus == Focus::SaveDir, sys.blink);
        self.hits.push((dr, Do::Field(Focus::SaveDir, 0)));
        let (mut x, mut y) = (p.x + 22, p.y + 202);
        let now = s.dir.text();
        for (label, path) in &s.places {
            let w = (font::width(label, Style::Small) + 24).min(200);
            if x + w > p.right() - 22 {
                (x, y) = (p.x + 22, y + 34);
            }
            let b = Rect::new(x, y, w, 28);
            let what = Do::Place(path.clone());
            let on = now == *path;
            cv.round_rect(b, 14, if on { th.accent } else if hover == Some(what.clone()) { th.hover } else { th.surface2 }, 255);
            font::draw_fit(cv, b.x + 12, widgets::text_y(b, Style::Small), label, if on { th.on_accent } else { th.text }, Style::Small, w - 20);
            self.hits.push((b, what));
            x += w + 8;
        }
        let ok = Rect::new(p.right() - 132, p.bottom() - 52, 110, 36);
        let no = Rect::new(ok.x - 120, ok.y, 110, 36);
        widgets::button(cv, th, no, "Cancel", false, hover == Some(Do::CancelSave));
        widgets::button(cv, th, ok, "Save", true, hover == Some(Do::Save));
        self.hits.push((no, Do::CancelSave));
        self.hits.push((ok, Do::Save));
    }

    fn draw_clear(&mut self, cv: &mut Canvas, r: Rect, th: &Theme) {
        let p = self.shade(cv, r, 520, 330, th);
        font::draw(cv, p.x + 22, p.y + 18, "Clear browsing data", th.text, Style::Title);
        let mut x = p.x + 22;
        for (i, (label, _)) in RANGES.iter().enumerate() {
            let w = font::width(label, Style::Small) + 26;
            let b = Rect::new(x, p.y + 56, w, 30);
            let on = i == self.clear_range;
            cv.round_rect(b, 15, if on { th.accent } else if self.hot(&Do::ClearRange(i)) { th.hover } else { th.surface2 }, 255);
            font::draw_center(cv, b.x, b.w, widgets::text_y(b, Style::Small), label, if on { th.on_accent } else { th.text }, Style::Small);
            self.hits.push((b, Do::ClearRange(i)));
            x += w + 8;
        }
        let rows = [("History", "Pages you visited in that time, and closed tabs"), ("Cookies and files", "All of them: signs you out everywhere, new Tor paths"), ("List of downloads", "The files themselves stay")];
        for (i, (a, b)) in rows.iter().enumerate() {
            let row = Rect::new(p.x + 14, p.y + 100 + i as i32 * 52, p.w - 28, 48);
            if self.hot(&Do::ClearWhat(i)) {
                cv.round_rect(row, 8, th.hover, 255);
            }
            font::draw(cv, row.x + 10, row.y + 6, a, th.text, Style::Body);
            font::draw_fit(cv, row.x + 10, row.y + 26, b, th.dim, Style::Small, row.w - 80);
            widgets::toggle(cv, th, Rect::new(row.right() - 54, row.y, 44, row.h), self.clear[i], true);
            self.hits.push((row, Do::ClearWhat(i)));
        }
        let ok = Rect::new(p.right() - 132, p.bottom() - 52, 110, 36);
        let no = Rect::new(ok.x - 120, ok.y, 110, 36);
        widgets::button(cv, th, no, "Cancel", false, self.hot(&Do::Dismiss));
        widgets::button(cv, th, ok, "Clear", true, self.hot(&Do::ClearNow));
        self.hits.push((no, Do::Dismiss));
        self.hits.push((ok, Do::ClearNow));
    }

    // ------------------------------------------------------------ all tabs

    pub(super) fn open_overview(&mut self) {
        self.focus_field(None);
        self.panel = Panel::Overview;
        self.over_scroll = 0;
        self.search.set("");
        self.focus = Focus::Search;
    }

    /// Tabs matching what's typed in the overview.
    pub(super) fn overview_tabs(&self) -> Vec<usize> {
        let q = self.search.text().to_lowercase();
        (0..self.tabs.len()).filter(|&i| q.split_whitespace().all(|w| self.tabs[i].title.to_lowercase().contains(w) || self.tabs[i].url.to_lowercase().contains(w))).collect()
    }

    /// Make the small picture of one page that doesn't have it yet. True if it did.
    pub(super) fn make_thumb(&mut self) -> bool {
        let shown = self.view.h.max(200);
        let Some(t) = self.tabs.iter_mut().find(|t| t.thumb.is_none() && t.doc.is_some()) else { return false };
        let doc = t.doc.as_ref().unwrap();
        let (w, h) = (doc.width, (doc.width * 5 / 8).min(shown * 2));
        let mut cv = Canvas::new(w, h);
        let mut look = paint::Look { scroll: t.scroll, focus: None, caret: 0, sel: (0, 0), values: &t.values, checks: &t.checks, scaled: &mut t.scaled };
        paint::page(&mut cv, Rect::new(0, 0, w, h), &doc.page, &doc.images, doc.background, &mut look);
        // each pixel of the small picture is the average of a block of the page
        let (tw, th) = (264, 264 * h / w.max(1));
        let mut px = Vec::with_capacity((tw * th) as usize);
        for y in 0..th {
            let (y0, y1) = (y * h / th, ((y + 1) * h / th).max(y * h / th + 1));
            for x in 0..tw {
                let (x0, x1) = (x * w / tw, ((x + 1) * w / tw).max(x * w / tw + 1));
                let (mut r, mut g, mut b, mut n) = (0, 0, 0, 0);
                for yy in y0..y1 {
                    for p in &cv.buf[(yy * w + x0) as usize..(yy * w + x1) as usize] {
                        r += p >> 16 & 255;
                        g += p >> 8 & 255;
                        b += p & 255;
                        n += 1;
                    }
                }
                px.push((r / n) << 16 | (g / n) << 8 | b / n);
            }
        }
        t.thumb = Some((tw, th, px));
        true
    }

    fn draw_overview(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &Sys) {
        cv.fill(r, th.bg);
        self.hits.push((r, Do::Dismiss));
        let list = self.overview_tabs();
        let (cw, ch) = (280, 214);
        let cols = ((r.w - 40) / (cw + 16)).max(1);
        let rows = (list.len() as i32 + cols - 1) / cols;
        let area = Rect::new(r.x, r.y + 64, r.w, r.h - 64);
        self.over_scroll = self.over_scroll.clamp(0, (rows * (ch + 16) + 20 - area.h).max(0));
        let left = r.x + (r.w - cols * (cw + 16) + 16) / 2;
        let old = cv.set_clip(area.intersect(&cv.clip()));
        for (k, &i) in list.iter().enumerate() {
            let c = Rect::new(left + k as i32 % cols * (cw + 16), area.y + 6 + k as i32 / cols * (ch + 16) - self.over_scroll, cw, ch);
            if c.bottom() < area.y || c.y > area.bottom() {
                continue;
            }
            let hot = self.hot(&Do::Tab(i)) || self.hot(&Do::CloseTab(i));
            let t = &self.tabs[i];
            cv.round_rect(c, 10, if t.private { blend(th.surface, 0x6D4BC3, 70) } else { th.surface }, 255);
            let pic = Rect::new(c.x + 8, c.y + 38, 264, 165);
            if let Some((tw, thh, px)) = &t.thumb {
                for y in 0..pic.h.min(*thh) {
                    for x in 0..*tw {
                        cv.put_a(pic.x + x, pic.y + y, px[(y * tw + x) as usize], 255);
                    }
                }
            } else {
                cv.fill(pic, th.surface2);
                if t.own() {
                    icon_at(cv, Icon::Ghost, pic, 48, th.faint);
                } else {
                    badge(cv, Rect::new(pic.x + pic.w / 2 - 24, pic.y + pic.h / 2 - 24, 48, 48), &t.url);
                }
            }
            if t.own() {
                icons::draw(cv, Icon::Ghost, Rect::new(c.x + 10, c.y + 11, 18, 18), th.dim);
            } else {
                badge(cv, Rect::new(c.x + 10, c.y + 11, 18, 18), &t.url);
            }
            font::draw_fit(cv, c.x + 36, c.y + 12, &t.title, th.text, Style::Small, cw - 72);
            cv.round_stroke(c, 10, if i == self.cur || hot { th.accent } else { th.border }, 255);
            self.hits.push((c, Do::Tab(i)));
            let xb = Rect::new(c.right() - 32, c.y + 8, 24, 24);
            if self.hot(&Do::CloseTab(i)) {
                cv.round_rect(xb, 5, th.hover, 255);
            }
            icon_at(cv, Icon::Close, xb, 12, th.dim);
            self.hits.push((xb, Do::CloseTab(i)));
        }
        cv.set_clip(old);
        let head = Rect::new(r.x, r.y, r.w, 64);
        cv.fill(head, th.bg);
        let fr = Rect::new(r.x + (r.w - 460) / 2, r.y + 14, 460, 36);
        self.search.draw(cv, th, fr, 24, "Search your tabs", self.focus == Focus::Search, sys.blink);
        icons::draw(cv, Icon::Search, Rect::new(fr.x + 10, fr.y + 10, 16, 16), th.dim);
        self.hits.push((head, Do::Nothing));
        self.hits.push((fr, Do::Field(Focus::Search, 24)));
        if list.is_empty() {
            font::draw_center(cv, r.x, r.w, r.y + 120, "No tab like that", th.dim, Style::Body);
        }
    }

    // ------------------------------------------------------------ the pointer

    pub(super) fn pointer(&mut self, ev: Mouse, sys: &mut Sys) -> bool {
        let at = |s: &Self, x: i32, y: i32| s.hits.iter().rev().find(|(r, _)| r.contains(x, y)).cloned();
        match ev {
            Mouse::Move { x, y, held } => {
                self.pointer_at = (x, y);
                if held && self.drag.is_some() {
                    return self.drag_tab(x, y);
                }
                if held && self.bar_drag {
                    self.scroll_to(y);
                    return true;
                }
                if held && self.selecting {
                    let hit = self.hits.iter().rev().find(|(_, d)| matches!(d, Do::Field(f, _) if *f == self.focus) || self.focus == Focus::Address && *d == Do::Address).cloned();
                    if let Some((r, d)) = hit {
                        self.place_caret(&d, r, x, true);
                    }
                    return true;
                }
                let hit = at(self, x, y).map(|h| h.1);
                // (rows of a list can lead to the same place: they redraw as the pointer moves)
                let mut changed = hit != self.hover || self.tabs[self.cur].own() && matches!(hit, Some(Do::Open(_) | Do::OpenFile(_)));
                self.hover = hit;
                let link = if self.hover == Some(Do::Page) {
                    let t = &self.tabs[self.cur];
                    t.doc.as_ref().and_then(|d| {
                        let (px, py) = (x - self.view.x, y - self.view.y + t.scroll);
                        d.page.links.iter().find(|(lr, l)| lr.contains(px, py) && !l.starts_with(FOR)).map(|(_, l)| web::resolve(&d.url, l))
                    })
                } else {
                    match &self.hover {
                        Some(Do::Open(u)) => Some(u.clone()),
                        _ => None,
                    }
                };
                if link != self.hover_link {
                    self.hover_link = link;
                    changed = true;
                }
                changed
            }
            Mouse::Wheel { x, y, lines } => {
                if self.panel == Panel::Overview {
                    self.over_scroll -= lines * 60;
                } else if settings::on("browser_side_tabs") && x < self.view.x && y > self.view.y {
                    self.side_scroll -= lines * SIDE_ROW;
                } else if self.save_as.is_none() {
                    self.scroll_by(-lines * 60);
                }
                true
            }
            Mouse::Up { .. } => {
                self.selecting = false;
                self.bar_drag = false;
                self.drag.take().is_some()
            }
            Mouse::Down { x, y, right, double } => {
                let Some((r, d)) = at(self, x, y) else { return false };
                // clicking elsewhere ends typing in the address bar
                if self.focus == Focus::Address && !matches!(d, Do::Address | Do::Take(_) | Do::Nothing) {
                    self.focus = Focus::Page;
                    self.suggestions.clear();
                    self.show_address();
                }
                if d != Do::Page && self.tabs[self.cur].focus_field.is_some() {
                    self.focus_field(None);
                }
                if right { self.context(d, sys, x, y) } else { self.act(d, r, x, y, double, sys) }
                true
            }
        }
    }

    fn drag_tab(&mut self, x: i32, y: i32) -> bool {
        let side = settings::on("browser_side_tabs");
        let Some(d) = self.drag.as_mut() else { return false };
        d.at = if side { y } else { x };
        if !d.moved && (d.at - d.start).abs() < 7 {
            return false;
        }
        d.moved = true;
        let (from, at) = (d.tab, d.at);
        let over = self.tab_rects.iter().position(|r| if side { at >= r.y && at < r.bottom() } else { at >= r.x && at < r.right() });
        if let Some(to) = over.filter(|&to| to != from && self.tabs[to].pinned == self.tabs[from].pinned) {
            self.move_tab(from, to);
            if let Some(d) = self.drag.as_mut() {
                d.tab = to;
            }
        }
        true
    }

    /// The scrollbar's thumb follows the pointer.
    fn scroll_to(&mut self, y: i32) {
        let m = self.max_scroll();
        let v = self.view;
        let h = (v.h as i64 * v.h as i64 / (m + v.h) as i64).max(30) as i32;
        self.tabs[self.cur].scroll = ((y - v.y - h / 2) as i64 * m as i64 / (v.h - h).max(1) as i64).clamp(0, m as i64) as i32;
    }

    fn place_caret(&mut self, d: &Do, r: Rect, x: i32, extend: bool) {
        match d {
            Do::Address => self.addr.click(x - r.x - 38, extend),
            Do::Field(f, left) => {
                let x = x - r.x - 10 - left;
                match f {
                    Focus::Search => self.search.click(x, extend),
                    Focus::Find => {
                        if let Some(f) = self.find.as_mut() {
                            f.text.click(x, extend);
                        }
                    }
                    Focus::SaveName | Focus::SaveDir => {
                        if let Some(s) = self.save_as.as_mut() {
                            if *f == Focus::SaveName { s.name.click(x, extend) } else { s.dir.click(x, extend) }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Right-click menus.
    fn context(&mut self, d: Do, sys: &mut Sys, x: i32, y: i32) {
        let app = |label: &str, c: u32, arg: &str| MenuItem::new(label, Action::App(AppCmd::Browser(c, arg.into())));
        let menu = match d {
            Do::Page if self.tabs[self.cur].doc.is_some() => return self.click_page(x, y, true, sys),
            Do::Tab(i) | Do::CloseTab(i) => self.tab_menu(i),
            Do::Back | Do::Forward => return,
            Do::Open(url) => {
                let store = STORE.lock();
                let mut m = alloc::vec![
                    app("Open in new tab", cmd::OPEN_NEW, &url).icon(Icon::Plus),
                    app("Open in private tab", cmd::OPEN_PRIVATE, &url).icon(Icon::Shield),
                    MenuItem::new("Copy link", Action::CopyText(url.clone())).icon(Icon::Copy),
                ];
                if let Some(k) = store.marks.iter().find(|k| k.url == url) {
                    m.push(MenuItem::sep());
                    m.push(MenuItem::new("Rename", Action::Ask { title: "Rename bookmark".into(), body: k.url.clone(), initial: k.title.clone(), ok: "Rename".into(), then: AskThen::BookmarkName(url.clone()) }).icon(Icon::Rename));
                    m.push(app("Move left", cmd::MARK_LEFT, &url).icon(Icon::Back));
                    m.push(app("Move right", cmd::MARK_RIGHT, &url).icon(Icon::Forward));
                    m.push(app("Delete bookmark", cmd::UNMARK, &url).icon(Icon::Trash));
                }
                if self.tabs[self.cur].url == web::HOME && store.shortcuts.iter().any(|k| k.url == url) {
                    m.push(MenuItem::sep());
                    m.push(app("Remove shortcut", cmd::DROP_TILE, &url).icon(Icon::Trash));
                }
                m
            }
            Do::NewTab => alloc::vec![app("New tab", cmd::NEW_TAB, "").icon(Icon::Plus), app("New private tab", cmd::NEW_PRIVATE, "").icon(Icon::Shield), app("Reopen closed tab", cmd::REOPEN, "").icon(Icon::Restart)],
            _ => return,
        };
        sys.actions.push(Action::ContextMenu(menu));
    }

    fn act(&mut self, d: Do, r: Rect, x: i32, y: i32, double: bool, sys: &mut Sys) {
        match d {
            Do::Nothing => {}
            Do::Page => {
                self.focus = Focus::Page;
                self.click_page(x, y, false, sys);
            }
            Do::ScrollBar => {
                self.bar_drag = true;
                self.scroll_to(y);
            }
            Do::Dismiss => {
                self.panel = Panel::None;
                self.focus = Focus::Page;
            }
            Do::Back => self.go_back(),
            Do::Forward => self.go_forward(),
            Do::Reload => self.reload(),
            Do::Address => {
                if self.focus != Focus::Address {
                    self.focus_address();
                } else if double {
                    self.addr.select_all();
                } else {
                    self.place_caret(&d, r, x, crate::input::held().shift);
                    self.selecting = true;
                }
            }
            Do::Site => self.panel = Panel::Site,
            Do::Star => self.star(),
            Do::Tor => {
                self.tor = !self.tor;
                if self.tor {
                    crate::tor::warm_up();
                }
                let msg = if self.tor { "Pages now load through Tor" } else { "Tor is off: sites see your internet address" };
                self.tab().status = msg.into();
            }
            Do::Downloads => self.panel = Panel::Downloads,
            Do::Menu => sys.actions.push(Action::ContextMenu(self.main_menu())),
            Do::NewTab => self.open_tab(web::HOME, false, true),
            Do::Tab(i) => {
                let overview = self.panel == Panel::Overview;
                if i != self.cur || overview {
                    self.switch_to(i);
                }
                if !overview {
                    let side = settings::on("browser_side_tabs");
                    let (at, edge) = if side { (y, r.y) } else { (x, r.x) };
                    self.drag = Some(Drag { tab: i, grab: at - edge, start: at, at, moved: false });
                }
            }
            Do::CloseTab(i) => self.close_tab(i),
            Do::Take(i) => self.take_suggestion(i, crate::input::held().ctrl),
            Do::Field(f, _) => {
                self.focus = f;
                self.place_caret(&d, r, x, crate::input::held().shift);
                self.selecting = true;
            }
            Do::Open(u) => {
                if crate::input::held().ctrl {
                    self.open_tab(&u, false, false);
                } else {
                    self.navigate(u, None);
                }
            }
            Do::MoreMarks(from) => {
                let items = STORE.lock().marks[from..].iter().take(60).map(|m| MenuItem::new(m.title.clone(), Action::App(AppCmd::Browser(cmd::OPEN_HERE, m.url.clone()))).icon(Icon::Star)).collect();
                sys.actions.push(Action::ContextMenu(items));
            }
            Do::OwnPage(p) => {
                self.panel = Panel::None;
                self.own_page(p);
            }
            Do::NewCircuit => {
                let party = self.tabs[self.cur].party();
                web::new_path(&party);
                self.panel = Panel::None;
                self.reload();
            }
            Do::ForgetSite => {
                let party = self.tabs[self.cur].party();
                web::forget(Some(&party));
                self.panel = Panel::None;
                self.tab().status = "This site's cookies and files are gone".into();
            }
            Do::FindNext(back) => self.next_match(back),
            Do::FindClose => {
                self.find = None;
                self.focus = Focus::Page;
            }
            Do::Place(p) => {
                if let Some(s) = self.save_as.as_mut() {
                    s.dir.set(&p);
                }
            }
            Do::Save => self.save_download(sys),
            Do::CancelSave => self.cancel_save(sys),
            Do::Pause(id) => downloads::pause(id),
            Do::Resume(id) => downloads::resume(id),
            Do::Cancel(id) => downloads::cancel(id, &mut sys.vfs),
            Do::ClearDone => {
                downloads::clear_finished(&mut sys.vfs);
                if self.tabs[self.cur].url == "about:downloads" && self.panel == Panel::None {
                    STORE.lock().clear_done();
                }
            }
            Do::OpenFile(p) => {
                self.panel = Panel::None;
                sys.actions.push(Action::OpenPath(p));
            }
            Do::ShowFile(p) => {
                self.panel = Panel::None;
                sys.actions.push(Action::Open(AppId::Explorer, Some(crate::fs::parent(&p))));
            }
            Do::DropDone(i) => STORE.lock().remove_done(i),
            Do::ClearRange(i) => self.clear_range = i,
            Do::ClearWhat(i) => self.clear[i] = !self.clear[i],
            Do::AskClear => self.panel = Panel::Clear,
            Do::ClearNow => {
                let [history, cookies, list] = self.clear;
                if history {
                    let mut s = STORE.lock();
                    s.clear_history(RANGES[self.clear_range].1);
                    s.closed.clear();
                }
                if cookies {
                    web::new_identity();
                }
                if list {
                    downloads::clear_finished(&mut sys.vfs);
                    STORE.lock().clear_done();
                }
                self.panel = Panel::None;
                self.tab().status = "Cleared".into();
            }
            Do::AddTile => sys.actions.push(Action::Ask { title: "New shortcut".into(), body: "Address of the site:".into(), initial: String::new(), ok: "Add".into(), then: AskThen::Shortcut }),
            Do::Customize => {
                let flip = |label: &str, key: &'static str| MenuItem::new(label, Action::SetSetting(key, !settings::on(key) as i32)).checked(settings::on(key));
                let back = settings::get("browser_home_back");
                let mut m = alloc::vec![flip("Clock", "browser_home_clock"), flip("Shortcuts", "browser_home_tiles"), flip("Bookmarks bar", "browser_bar"), MenuItem::header("Background")];
                for (i, n) in ["Plain", "Glow", "Wallpaper"].iter().enumerate() {
                    m.push(MenuItem::new(*n, Action::SetSetting("browser_home_back", i as i32)).checked(back == i as i32));
                }
                sys.actions.push(Action::ContextMenu(m));
            }
            Do::DropVisit(t, u) => STORE.lock().remove_visit(t, &u),
            Do::DropMark(u) => {
                STORE.lock().toggle_mark(&u, "");
            }
        }
    }
}

/// ", 12 MB" once the size is known.
fn progress_size(d: &downloads::Download) -> String {
    d.total.map(|t| format!(", {}", crate::fs::human_size(t))).unwrap_or_default()
}
