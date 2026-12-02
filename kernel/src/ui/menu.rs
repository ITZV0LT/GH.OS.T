//! Context menus (right-click) and dropdowns: icons, shortcuts hints, check marks,
//! submenus, separators, scrolling for long lists, and full keyboard control.

use super::theme::Theme;
use crate::apps::Action;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::input::Key;
use alloc::string::String;
use alloc::vec::Vec;

const ROW: i32 = 32;
const SEP: i32 = 9;
const PAD: i32 = 6;

pub struct MenuItem {
    pub label: String,
    pub icon: Option<Icon>,
    pub hint: String,
    pub action: Action,
    pub enabled: bool,
    pub checked: Option<bool>,
    pub separator: bool,
    pub header: bool,
    pub children: Vec<MenuItem>,
}

impl MenuItem {
    pub fn new(label: impl Into<String>, action: Action) -> Self {
        MenuItem { label: label.into(), icon: None, hint: String::new(), action, enabled: true, checked: None, separator: false, header: false, children: Vec::new() }
    }
    pub fn icon(mut self, i: Icon) -> Self {
        self.icon = Some(i);
        self
    }
    pub fn hint(mut self, h: &str) -> Self {
        self.hint = h.into();
        self
    }
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    pub fn checked(mut self, on: bool) -> Self {
        self.checked = Some(on);
        self
    }
    pub fn sep() -> Self {
        let mut m = MenuItem::new("", Action::Nothing);
        m.separator = true;
        m.enabled = false;
        m
    }
    pub fn header(label: impl Into<String>) -> Self {
        let mut m = MenuItem::new(label, Action::Nothing);
        m.header = true;
        m.enabled = false;
        m
    }
    pub fn sub(label: impl Into<String>, children: Vec<MenuItem>) -> Self {
        let mut m = MenuItem::new(label, Action::Nothing);
        m.children = children;
        m
    }
    fn selectable(&self) -> bool {
        self.enabled && !self.separator && !self.header
    }
    fn height(&self) -> i32 {
        if self.separator { SEP } else { ROW }
    }
}

struct Panel {
    rect: Rect,
    rows: Vec<(Rect, usize)>,
    scroll: i32,
    content_h: i32,
}

pub struct Menu {
    items: Vec<MenuItem>,
    x: i32,
    y: i32,
    /// Indices of opened submenus, one per level beyond the first.
    open: Vec<usize>,
    /// Highlighted item per level.
    hover: Vec<Option<usize>>,
    panels: Vec<Panel>,
    scroll: Vec<i32>,
}

pub enum Outcome {
    /// Keep the menu open (redraw).
    Stay,
    /// Close the menu (clicked outside or Escape).
    Close,
    /// An item was chosen.
    Chosen(Action),
}

impl Menu {
    pub fn new(items: Vec<MenuItem>, x: i32, y: i32) -> Self {
        Menu { items, x, y, open: Vec::new(), hover: alloc::vec![None], panels: Vec::new(), scroll: alloc::vec![0] }
    }

    fn level_items(&self, level: usize) -> &Vec<MenuItem> {
        let mut items = &self.items;
        for &i in self.open.iter().take(level) {
            items = &items[i].children;
        }
        items
    }

    fn level_items_mut(&mut self, level: usize) -> &mut Vec<MenuItem> {
        let mut items = &mut self.items;
        for &i in self.open.iter().take(level) {
            items = &mut items[i].children;
        }
        items
    }

    fn levels(&self) -> usize {
        self.open.len() + 1
    }

    fn set_open(&mut self, level: usize, idx: Option<usize>) {
        self.open.truncate(level);
        self.hover.truncate(level + 1);
        self.scroll.truncate(level + 1);
        if let Some(i) = idx {
            if !self.level_items(level)[i].children.is_empty() {
                self.open.push(i);
                self.hover.push(None);
                self.scroll.push(0);
            }
        }
    }

    fn width_of(items: &[MenuItem]) -> i32 {
        let w = items
            .iter()
            .map(|m| font::width(&m.label, Style::Body) + font::width(&m.hint, Style::Body) + if m.hint.is_empty() { 0 } else { 28 })
            .max()
            .unwrap_or(100);
        (w + 84).clamp(200, 520)
    }

    pub fn draw(&mut self, cv: &mut Canvas, th: &Theme, screen: Rect) {
        self.panels.clear();
        let mut px = self.x;
        let mut py = self.y;
        let mut prev: Option<Rect> = None;
        for level in 0..self.levels() {
            let items = self.level_items(level);
            let w = Self::width_of(items);
            let content_h: i32 = items.iter().map(|m| m.height()).sum::<i32>() + PAD * 2;
            let h = content_h.min(screen.h - 20);
            if let Some(p) = prev {
                // Submenu: next to the parent row, flipped left if there's no room on the right.
                let parent_row = self.panels[level - 1].rows.iter().find(|(_, i)| Some(*i) == self.open.get(level - 1).copied()).map(|r| r.0);
                py = parent_row.map(|r| r.y - PAD).unwrap_or(p.y);
                px = if p.right() + w - 4 <= screen.right() { p.right() - 4 } else { p.x - w + 4 };
            } else {
                if px + w > screen.right() {
                    px = (px - w).max(screen.x);
                }
            }
            if py + h > screen.bottom() - 4 {
                py = (screen.bottom() - 4 - h).max(screen.y + 4);
            }
            let rect = Rect::new(px, py, w, h);
            let max_scroll = (content_h - h).max(0);
            let scroll = self.scroll[level].clamp(0, max_scroll);
            self.scroll[level] = scroll;
            if th.shadows {
                cv.shadow(rect, th.radius.min(10), 200);
            }
            cv.round_rect(rect, th.radius.min(10), th.surface, 255);
            cv.round_stroke(rect, th.radius.min(10), th.border, 255);
            let old = cv.set_clip(rect.inset(1).intersect(&cv.clip()));
            let mut rows = Vec::new();
            let mut y = rect.y + PAD - scroll;
            let hover = self.hover.get(level).copied().flatten();
            let open_here = self.open.get(level).copied();
            let items = self.level_items(level);
            for (i, m) in items.iter().enumerate() {
                let rh = m.height();
                let row = Rect::new(rect.x + PAD, y, rect.w - PAD * 2, rh);
                if m.separator {
                    cv.hline(row.x + 8, row.y + rh / 2, row.w - 16, th.border);
                } else {
                    rows.push((row, i));
                    if m.selectable() && (hover == Some(i) || open_here == Some(i)) {
                        cv.round_rect(row, 6, th.accent_soft(), 255);
                    }
                    let fg = if m.header { th.faint } else if m.enabled { th.text } else { th.faint };
                    let ty = row.y + (rh - 16) / 2;
                    match m.checked {
                        Some(true) => {
                            let (cx, cy) = ((row.x + 18) as f32, (row.y + rh / 2) as f32);
                            cv.line(cx - 5.0, cy, cx - 1.5, cy + 4.0, 1.8, th.accent);
                            cv.line(cx - 1.5, cy + 4.0, cx + 5.0, cy - 4.0, 1.8, th.accent);
                        }
                        Some(false) => {}
                        None => {
                            if let Some(ic) = m.icon {
                                icons::draw(cv, ic, Rect::new(row.x + 9, row.y + (rh - 18) / 2, 18, 18), if m.enabled { th.accent } else { th.faint });
                            }
                        }
                    }
                    let style = if m.header { Style::Bold } else { Style::Body };
                    font::draw_fit(cv, row.x + 38, ty, &m.label, fg, style, row.w - 60 - font::width(&m.hint, Style::Body));
                    if !m.hint.is_empty() {
                        let hw = font::width(&m.hint, Style::Body);
                        font::draw(cv, row.right() - hw - 12, ty, &m.hint, th.faint, Style::Body);
                    }
                    if !m.children.is_empty() {
                        let (cx, cy) = ((row.right() - 14) as f32, (row.y + rh / 2) as f32);
                        cv.line(cx - 3.0, cy - 5.0, cx + 2.0, cy, 1.6, fg);
                        cv.line(cx + 2.0, cy, cx - 3.0, cy + 5.0, 1.6, fg);
                    }
                }
                y += rh;
            }
            cv.set_clip(old);
            if content_h > rect.h {
                crate::ui::widgets::scrollbar(cv, th, rect.inset(2), scroll, content_h);
            }
            self.panels.push(Panel { rect, rows, scroll, content_h });
            prev = Some(rect);
        }
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.panels.iter().any(|p| p.rect.contains(x, y))
    }

    fn hit(&self, x: i32, y: i32) -> Option<(usize, Option<usize>)> {
        for (level, p) in self.panels.iter().enumerate().rev() {
            if p.rect.contains(x, y) {
                let idx = p.rows.iter().find(|(r, _)| r.contains(x, y) && p.rect.inset(1).contains(x, y)).map(|(_, i)| *i);
                return Some((level, idx));
            }
        }
        None
    }

    /// Area covered by the menu's panels.
    pub fn bounds(&self) -> Rect {
        self.panels.iter().fold(Rect::default(), |a, p| a.union(&p.rect.inset(-16)))
    }

    /// Number of open submenu levels (a change means panels appeared or disappeared).
    pub fn depth(&self) -> usize {
        self.open.len()
    }

    /// Returns true if a redraw is needed.
    pub fn mouse_move(&mut self, x: i32, y: i32) -> bool {
        let Some((level, idx)) = self.hit(x, y) else { return false };
        let before = (self.hover.clone(), self.open.clone());
        let idx = idx.filter(|&i| self.level_items(level)[i].selectable());
        self.hover.resize(self.levels(), None);
        if level < self.hover.len() {
            self.hover[level] = idx;
        }
        match idx {
            Some(i) if self.open.get(level) != Some(&i) => self.set_open(level, Some(i)),
            None => {}
            _ => {}
        }
        (self.hover.clone(), self.open.clone()) != before
    }

    pub fn click(&mut self, x: i32, y: i32) -> Outcome {
        match self.hit(x, y) {
            None => Outcome::Close,
            Some((_, None)) => Outcome::Stay,
            Some((level, Some(i))) => self.activate(level, i),
        }
    }

    fn activate(&mut self, level: usize, i: usize) -> Outcome {
        let item = &self.level_items(level)[i];
        if !item.selectable() {
            return Outcome::Stay;
        }
        if !item.children.is_empty() {
            self.set_open(level, Some(i));
            let first = self.level_items(level + 1).iter().position(|m| m.selectable());
            if let Some(h) = self.hover.get_mut(level + 1) {
                *h = first;
            }
            return Outcome::Stay;
        }
        let a = core::mem::replace(&mut self.level_items_mut(level)[i].action, Action::Nothing);
        Outcome::Chosen(a)
    }

    pub fn wheel(&mut self, x: i32, y: i32, lines: i32) -> bool {
        if let Some((level, _)) = self.hit(x, y) {
            let p = &self.panels[level];
            if p.content_h > p.rect.h {
                self.scroll[level] = p.scroll - lines * ROW;
                return true;
            }
        }
        false
    }

    pub fn key(&mut self, k: Key) -> Outcome {
        let level = self.levels() - 1;
        let n = self.level_items(level).len();
        let cur = self.hover.get(level).copied().flatten();
        let step = |me: &Self, from: Option<usize>, down: bool| -> Option<usize> {
            let items = me.level_items(level);
            let mut i = from.unwrap_or(if down { n - 1 } else { 0 });
            for _ in 0..n {
                i = if down { (i + 1) % n } else { (i + n - 1) % n };
                if items[i].selectable() {
                    return Some(i);
                }
            }
            None
        };
        match k {
            Key::Escape => return Outcome::Close,
            Key::Down | Key::Up => {
                let next = step(self, cur, k == Key::Down);
                self.hover.resize(self.levels(), None);
                self.hover[level] = next;
                // keep the highlighted row visible
                if let (Some(i), Some(p)) = (next, self.panels.get(level)) {
                    if let Some((r, _)) = p.rows.iter().find(|(_, j)| *j == i) {
                        if r.y < p.rect.y + PAD {
                            self.scroll[level] -= p.rect.y + PAD - r.y;
                        } else if r.bottom() > p.rect.bottom() - PAD {
                            self.scroll[level] += r.bottom() - (p.rect.bottom() - PAD);
                        }
                    }
                }
            }
            Key::Right => {
                if let Some(i) = cur {
                    if !self.level_items(level)[i].children.is_empty() {
                        return self.activate(level, i);
                    }
                } else if level > 0 {
                    // A submenu opened by hovering: Right steps into it.
                    self.hover.resize(self.levels(), None);
                    self.hover[level] = self.level_items(level).iter().position(|m| m.selectable());
                }
            }
            Key::Left if level > 0 => self.set_open(level - 1, None),
            Key::Enter | Key::Char(' ') => {
                if let Some(i) = cur {
                    return self.activate(level, i);
                }
            }
            _ => {}
        }
        Outcome::Stay
    }

    /// Start keyboard navigation on the first selectable entry.
    pub fn select_first(&mut self) {
        self.hover[0] = self.items.iter().position(|m| m.selectable());
    }

    /// Scroll so the first checked entry is visible (long dropdowns such as time zones).
    pub fn reveal_checked(&mut self, visible_rows: i32) {
        if let Some(i) = self.items.iter().position(|m| m.checked == Some(true)) {
            self.hover[0] = Some(i);
            let y: i32 = self.items[..i].iter().map(|m| m.height()).sum();
            self.scroll[0] = (y - visible_rows * ROW / 2).max(0);
        }
    }
}
