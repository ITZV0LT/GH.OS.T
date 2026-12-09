//! Device Manager: every piece of hardware GH.OS.T can see, grouped by kind, with all its IDs
//! and details: PCI and USB IDs, the driver running it, serial numbers, firmware facts. Devices
//! GH.OS.T has no driver for are listed first, so they're easy to report.

use super::{App, AppId, Mouse, Sys};
use crate::devinfo::{self, CATS, Cat, Dev, State};
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect, blend};
use crate::input::{Key, KeyEvent};
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

const T_SEARCH: u32 = 1;
const T_RESCAN: u32 = 2;
const T_CAT: u32 = 100;
const T_DEV: u32 = 10_000;

const TOP: i32 = 60;
const CAT_H: i32 = 36;
const DEV_H: i32 = 46;

pub struct DeviceManager {
    hits: Hits,
    hover: Option<u32>,
    devs: Vec<Dev>,
    loaded: bool,
    open: BTreeSet<Cat>,
    selected: Option<usize>,
    filter: String,
    scroll_l: i32,
    scroll_r: i32,
    split: i32,
    /// Plugged-in USB devices, disks and connections last time (a change means reload).
    signature: (usize, usize, usize),
    ticks: u32,
    /// The text cursor's blink state when last drawn.
    blink: bool,
}

impl DeviceManager {
    pub fn new() -> Self {
        let mut open = BTreeSet::new();
        open.insert(Cat::Unsupported);
        DeviceManager {
            hits: Hits::default(),
            hover: None,
            devs: Vec::new(),
            loaded: false,
            open,
            selected: None,
            filter: String::new(),
            scroll_l: 0,
            scroll_r: 0,
            split: 0,
            signature: (0, 0, 0),
            ticks: 0,
            blink: false,
        }
    }

    fn signature() -> (usize, usize, usize) {
        (crate::drivers::xhci::devices().len(), crate::storage::disks().len(), crate::net::adapters().len())
    }

    fn reload(&mut self, sys: &Sys) {
        // keep the selection on the same device across a reload
        let keep = self.selected.and_then(|i| self.devs.get(i)).map(|d| (d.name.clone(), d.ids.clone()));
        self.devs = devinfo::gather(sys);
        self.selected = keep.and_then(|k| self.devs.iter().position(|d| d.name == k.0 && d.ids == k.1));
        self.signature = Self::signature();
        self.loaded = true;
    }

    fn matches(&self, d: &Dev) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let f = self.filter.to_lowercase();
        d.name.to_lowercase().contains(&f) || d.ids.to_lowercase().contains(&f) || d.props.iter().any(|(k, v)| k.to_lowercase().contains(&f) || v.to_lowercase().contains(&f))
    }

    /// Indices of the devices shown in the tree, in order (for arrow keys).
    fn visible(&self) -> Vec<usize> {
        let mut out = Vec::new();
        for &c in CATS {
            if !self.filter.is_empty() || self.open.contains(&c) {
                out.extend(self.devs.iter().enumerate().filter(|(_, d)| d.cat == c && self.matches(d)).map(|(i, _)| i));
            }
        }
        out
    }

    fn state_color(th: &Theme, s: &State) -> Option<u32> {
        match s {
            State::NoDriver => Some(th.warn),
            State::NotRunning(_) => Some(th.bad),
            State::Working => Some(th.ok),
            State::Basic => Some(th.dim),
            State::Info => None,
        }
    }

    fn state_text(s: &State) -> String {
        match s {
            State::Working => "Working".into(),
            State::Basic => "Working (basic driver)".into(),
            State::NoDriver => "No driver".into(),
            State::NotRunning(why) => format!("Driver not running: {why}"),
            State::Info => "Information".into(),
        }
    }

    fn draw_tree(&mut self, cv: &mut Canvas, th: &Theme, pane: Rect) {
        let old = cv.set_clip(pane.intersect(&cv.clip()));
        let mut y = pane.y + 8 - self.scroll_l;
        let x = pane.x + 10;
        let w = pane.w - 20;
        let searching = !self.filter.is_empty();
        for (ci, &c) in CATS.iter().enumerate() {
            let items: Vec<usize> = self.devs.iter().enumerate().filter(|(_, d)| d.cat == c && self.matches(d)).map(|(i, _)| i).collect();
            if items.is_empty() {
                continue;
            }
            let open = searching || self.open.contains(&c);
            let row = Rect::new(x, y, w, CAT_H - 4);
            let tag = T_CAT + ci as u32;
            self.hits.add(row, tag);
            if self.hover == Some(tag) {
                cv.round_rect(row, 6, th.hover, 255);
            }
            let warn = c == Cat::Unsupported;
            let col = if warn { th.warn } else { th.text };
            // chevron
            let cx = row.x + 12;
            let cy = row.y + row.h / 2;
            if open {
                cv.line((cx - 4) as f32, (cy - 2) as f32, cx as f32, (cy + 2) as f32, 1.6, th.dim);
                cv.line(cx as f32, (cy + 2) as f32, (cx + 4) as f32, (cy - 2) as f32, 1.6, th.dim);
            } else {
                cv.line((cx - 2) as f32, (cy - 4) as f32, (cx + 2) as f32, cy as f32, 1.6, th.dim);
                cv.line((cx + 2) as f32, cy as f32, (cx - 2) as f32, (cy + 4) as f32, 1.6, th.dim);
            }
            icons::draw(cv, c.icon(), Rect::new(row.x + 26, row.y + 6, 20, 20), if warn { th.warn } else { th.accent });
            let label = format!("{}  ({})", c.name(), items.len());
            font::draw_fit(cv, row.x + 54, widgets::text_y(row, Style::Bold), &label, col, Style::Bold, row.w - 60);
            y += CAT_H;
            if !open {
                continue;
            }
            for i in items {
                let d = &self.devs[i];
                let row = Rect::new(x + 20, y, w - 20, DEV_H - 4);
                let tag = T_DEV + i as u32;
                self.hits.add(row, tag);
                if self.selected == Some(i) {
                    cv.round_rect(row, 6, blend(th.surface, th.accent, 60), 255);
                } else if self.hover == Some(tag) {
                    cv.round_rect(row, 6, th.hover, 255);
                }
                let mut tx = row.x + 12;
                if let Some(sc) = Self::state_color(th, &d.state) {
                    if matches!(d.state, State::NoDriver | State::NotRunning(_)) {
                        icons::draw(cv, Icon::Warning, Rect::new(row.x + 8, row.y + 11, 18, 18), sc);
                        tx = row.x + 32;
                    } else {
                        cv.circle((row.x + 14) as f32, (row.y + 20) as f32, 3.5, sc, 255);
                        tx = row.x + 26;
                    }
                }
                font::draw_fit(cv, tx, row.y + 4, &d.name, th.text, Style::Body, row.right() - tx - 8);
                if !d.ids.is_empty() {
                    font::draw_fit(cv, tx, row.y + 23, &d.ids, th.dim, Style::Small, row.right() - tx - 8);
                }
                y += DEV_H;
            }
        }
        if self.devs.iter().all(|d| !self.matches(d)) {
            font::draw_wrapped(cv, x + 6, y + 8, &format!("No device matches \"{}\".", self.filter), th.dim, Style::Body, w - 12);
        }
        let content = y + self.scroll_l - pane.y + 16;
        cv.set_clip(old);
        self.scroll_l = self.scroll_l.clamp(0, (content - pane.h).max(0));
        widgets::scrollbar(cv, th, pane, self.scroll_l, content);
    }

    fn draw_details(&mut self, cv: &mut Canvas, th: &Theme, pane: Rect) {
        let old = cv.set_clip(pane.intersect(&cv.clip()));
        let x = pane.x + 24;
        let w = pane.w - 48;
        let mut y = pane.y + 18 - self.scroll_r;
        match self.selected.and_then(|i| self.devs.get(i)) {
            None => {
                font::draw(cv, x, y, "Select a device", th.text, Style::Title);
                y += 40;
                let unsupported = self.devs.iter().filter(|d| d.cat == Cat::Unsupported).count();
                let text = format!(
                    "GH.OS.T found {} devices. Click one to see its hardware IDs, the driver that runs it and everything else known about it. Type to search: a vendor, an ID like 10EC:8179, a serial number.",
                    self.devs.len()
                );
                y += font::draw_wrapped(cv, x, y, &text, th.dim, Style::Body, w) + 12;
                if unsupported > 0 {
                    let t = format!("{unsupported} device(s) need a driver GH.OS.T doesn't have yet: they're listed first under \"Unknown or unsupported\".");
                    icons::draw(cv, Icon::Warning, Rect::new(x, y, 20, 20), th.warn);
                    y += font::draw_wrapped(cv, x + 30, y, &t, th.warn, Style::Body, w - 30) + 12;
                }
            }
            Some(d) => {
                let d = d.clone();
                y += font::draw_wrapped(cv, x, y, &d.name, th.text, Style::Title, w) + 6;
                let mut px = x;
                if !d.ids.is_empty() {
                    px += widgets::pill(cv, px, y, &d.ids, th.text, th.surface2) + 8;
                }
                let st = Self::state_text(&d.state);
                let sc = Self::state_color(th, &d.state).unwrap_or(th.dim);
                widgets::pill(cv, px, y, &st, sc, blend(th.surface, sc, 40));
                y += 34;
                font::draw(cv, x, y, d.cat.name(), th.dim, Style::Small);
                y += 26;
                let label_w = (w / 3).clamp(150, 230);
                for (k, v) in &d.props {
                    let lh = font::draw_wrapped(cv, x, y, k, th.dim, Style::Body, label_w - 12);
                    let vh = font::draw_wrapped(cv, x + label_w, y, v, th.text, Style::Body, w - label_w);
                    let h = lh.max(vh).max(Style::Body.line_height());
                    y += h + 6;
                    cv.fill(Rect::new(x, y - 3, w, 1), blend(th.surface, th.border, 120));
                    y += 4;
                }
            }
        }
        let content = y + self.scroll_r - pane.y + 20;
        cv.set_clip(old);
        self.scroll_r = self.scroll_r.clamp(0, (content - pane.h).max(0));
        widgets::scrollbar(cv, th, pane, self.scroll_r, content);
    }
}

impl App for DeviceManager {
    fn id(&self) -> AppId {
        AppId::DeviceManager
    }
    fn default_size(&self) -> (i32, i32) {
        (1120, 720)
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        if !self.loaded {
            self.reload(sys);
        }
        self.hits.clear();
        self.blink = sys.blink;
        cv.fill(r, th.surface);
        // top bar: search, summary, rescan
        let field = Rect::new(r.x + 16, r.y + 13, (r.w / 3).clamp(220, 380), 34);
        self.hits.add(field, T_SEARCH);
        widgets::text_field(cv, th, field, &self.filter, "Search devices, IDs, serial numbers", true, sys.blink);
        let rb = Rect::new(r.right() - 132, r.y + 13, 116, 34);
        self.hits.add(rb, T_RESCAN);
        widgets::button(cv, th, rb, "Rescan", false, self.hover == Some(T_RESCAN));
        let unsupported = self.devs.iter().filter(|d| d.cat == Cat::Unsupported).count();
        let summary = if unsupported > 0 { format!("{} devices  ·  {unsupported} without a driver", self.devs.len()) } else { format!("{} devices  ·  all have drivers or need none", self.devs.len()) };
        let sx = field.right() + 20;
        font::draw_fit(cv, sx, widgets::text_y(field, Style::Body), &summary, if unsupported > 0 { th.warn } else { th.dim }, Style::Body, rb.x - sx - 16);
        cv.fill(Rect::new(r.x, r.y + TOP - 1, r.w, 1), th.border);
        // panes
        self.split = (r.w * 2 / 5).clamp(300, 480);
        let left = Rect::new(r.x, r.y + TOP, self.split, r.h - TOP);
        let right = Rect::new(r.x + self.split + 1, r.y + TOP, r.w - self.split - 1, r.h - TOP);
        cv.fill(left, blend(th.surface, th.bg, 90));
        cv.fill(Rect::new(right.x - 1, right.y, 1, right.h), th.border);
        self.draw_tree(cv, th, left);
        self.draw_details(cv, th, right);
    }

    fn mouse(&mut self, ev: Mouse, r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Wheel { x, lines, .. } => {
                if x < r.x + self.split {
                    self.scroll_l -= lines * 40;
                } else {
                    self.scroll_r -= lines * 40;
                }
                true
            }
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Down { x, y, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    Some(T_RESCAN) => {
                        crate::drivers::pci::DEVICES.lock().clone_from(&crate::drivers::pci::scan());
                        self.reload(sys);
                    }
                    Some(t) if (T_CAT..T_DEV).contains(&t) => {
                        if let Some(&c) = CATS.get((t - T_CAT) as usize) {
                            if !self.open.remove(&c) {
                                self.open.insert(c);
                            }
                        }
                    }
                    Some(t) if t >= T_DEV => {
                        self.selected = Some((t - T_DEV) as usize);
                        self.scroll_r = 0;
                    }
                    _ => return false,
                }
                true
            }
            _ => false,
        }
    }

    fn key(&mut self, k: KeyEvent, _sys: &mut Sys) -> bool {
        match k.key {
            Key::Escape if !self.filter.is_empty() => {
                self.filter.clear();
                self.scroll_l = 0;
                true
            }
            Key::Up | Key::Down => {
                let vis = self.visible();
                if vis.is_empty() {
                    return false;
                }
                let at = self.selected.and_then(|s| vis.iter().position(|&v| v == s));
                let next = match (at, k.key) {
                    (None, _) => 0,
                    (Some(i), Key::Up) => i.saturating_sub(1),
                    (Some(i), _) => (i + 1).min(vis.len() - 1),
                };
                self.selected = Some(vis[next]);
                self.scroll_r = 0;
                true
            }
            key => {
                let changed = widgets::edit_line(&mut self.filter, key);
                if changed {
                    self.scroll_l = 0;
                }
                changed
            }
        }
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        // notice devices plugged in or out (every 2 s)
        self.ticks += 1;
        if self.ticks % 20 == 0 && Self::signature() != self.signature {
            self.reload(sys);
            return true;
        }
        sys.blink != self.blink
    }
}
