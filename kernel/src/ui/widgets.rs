//! Immediate-mode widgets. Drawing records hit regions; event handlers look them up.

use super::theme::Theme;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect, blend};
use alloc::vec::Vec;

/// Clickable regions recorded during draw. Tags are app-defined.
#[derive(Default)]
pub struct Hits {
    items: Vec<(Rect, u32)>,
}

impl Hits {
    pub fn clear(&mut self) {
        self.items.clear();
    }
    pub fn add(&mut self, r: Rect, tag: u32) {
        self.items.push((r, tag));
    }
    pub fn rect_of(&self, tag: u32) -> Option<Rect> {
        self.items.iter().rev().find(|(_, t)| *t == tag).map(|(r, _)| *r)
    }

    /// Topmost (last added) region containing the point.
    pub fn at(&self, x: i32, y: i32) -> Option<(u32, Rect)> {
        self.items.iter().rev().find(|(r, _)| r.contains(x, y)).map(|(r, t)| (*t, *r))
    }
}

pub fn text_y(r: Rect, style: Style) -> i32 {
    r.y + (r.h - style.height()) / 2
}

pub fn button(cv: &mut Canvas, th: &Theme, r: Rect, label: &str, primary: bool, hover: bool) {
    let (bg, fg) = if primary {
        (if hover { blend(th.accent, 0xFFFFFF, 40) } else { th.accent }, th.on_accent)
    } else {
        (if hover { th.hover } else { th.surface2 }, th.text)
    };
    cv.round_rect(r, th.radius.min(6), bg, 255);
    if !primary {
        cv.round_stroke(r, th.radius.min(6), th.border, 255);
    }
    font::draw_center(cv, r.x, r.w, text_y(r, Style::Bold), label, fg, Style::Bold);
}

pub fn icon_button(cv: &mut Canvas, th: &Theme, r: Rect, icon: Icon, hover: bool, active: bool) {
    if hover || active {
        cv.round_rect(r, th.radius.min(6), if active { th.accent_soft() } else { th.hover }, 255);
    }
    let pad = r.h / 4;
    icons::draw(cv, icon, r.inset(pad), if active { th.accent } else { th.text });
}

pub fn toggle(cv: &mut Canvas, th: &Theme, r: Rect, on: bool, enabled: bool) {
    let track = Rect::new(r.x, r.y + (r.h - 22) / 2, 44, 22);
    let a = if enabled { 255 } else { 110 };
    if on {
        cv.round_rect(track, 11, th.accent, a);
        cv.circle((track.x + 33) as f32, (track.y + 11) as f32, 7.0, th.on_accent, a);
    } else {
        cv.round_stroke(track, 11, th.dim, a);
        cv.circle((track.x + 11) as f32, (track.y + 11) as f32, 6.0, th.dim, a);
    }
}

/// "‹ value >" choice picker. Returns (prev_rect, next_rect).
pub fn choice(cv: &mut Canvas, th: &Theme, r: Rect, value: &str, enabled: bool) -> (Rect, Rect) {
    let c = if enabled { th.text } else { th.faint };
    cv.round_rect(r, th.radius.min(6), th.surface2, 255);
    cv.round_stroke(r, th.radius.min(6), th.border, 255);
    let prev = Rect::new(r.x, r.y, 28, r.h);
    let next = Rect::new(r.right() - 28, r.y, 28, r.h);
    let cy = (r.y + r.h / 2) as f32;
    cv.line((prev.x + 16) as f32, cy - 5.0, (prev.x + 11) as f32, cy, 1.6, th.dim);
    cv.line((prev.x + 11) as f32, cy, (prev.x + 16) as f32, cy + 5.0, 1.6, th.dim);
    cv.line((next.x + 12) as f32, cy - 5.0, (next.x + 17) as f32, cy, 1.6, th.dim);
    cv.line((next.x + 17) as f32, cy, (next.x + 12) as f32, cy + 5.0, 1.6, th.dim);
    font::draw_fit(cv, r.x + 32, text_y(r, Style::Body), value, c, Style::Body, r.w - 64);
    (prev, next)
}

/// Horizontal slider; returns the track rect for hit-testing.
pub fn slider(cv: &mut Canvas, th: &Theme, r: Rect, frac: f32, enabled: bool) -> Rect {
    let track = Rect::new(r.x + 8, r.y + r.h / 2 - 2, r.w - 16, 4);
    cv.round_rect(track, 2, th.faint, 255);
    let fx = track.x + (track.w as f32 * frac.clamp(0.0, 1.0)) as i32;
    cv.round_rect(Rect::new(track.x, track.y, fx - track.x, 4), 2, if enabled { th.accent } else { th.dim }, 255);
    cv.circle(fx as f32, (track.y + 2) as f32, 8.0, if enabled { th.accent } else { th.dim }, 255);
    cv.circle(fx as f32, (track.y + 2) as f32, 4.0, th.surface, 255);
    track
}

pub fn pill(cv: &mut Canvas, x: i32, y: i32, label: &str, fg: u32, bg: u32) -> i32 {
    let w = font::width(label, Style::Body) + 14;
    cv.round_rect(Rect::new(x, y, w, 20), 10, bg, 255);
    font::draw(cv, x + 7, y + 2, label, fg, Style::Body);
    w
}

pub fn scrollbar(cv: &mut Canvas, th: &Theme, r: Rect, scroll: i32, content: i32) {
    if content <= r.h {
        return;
    }
    let h = (r.h as i64 * r.h as i64 / content as i64).max(24) as i32;
    let y = r.y + ((r.h - h) as i64 * scroll as i64 / (content - r.h).max(1) as i64) as i32;
    cv.round_rect(Rect::new(r.right() - 6, y, 4, h), 2, th.faint, 200);
}

/// Single-line text field. `focused` draws a caret at the end.
pub fn text_field(cv: &mut Canvas, th: &Theme, r: Rect, text: &str, placeholder: &str, focused: bool, blink: bool) {
    cv.round_rect(r, th.radius.min(6), th.bg, 230);
    cv.round_stroke(r, th.radius.min(6), if focused { th.accent } else { th.border }, 255);
    let ty = text_y(r, Style::Body);
    let max_w = r.w - 20;
    if text.is_empty() && !focused {
        font::draw_fit(cv, r.x + 10, ty, placeholder, th.faint, Style::Body, max_w);
        return;
    }
    let shown = tail_fitting(text, max_w - 4);
    let w = font::draw(cv, r.x + 10, ty, &shown, th.text, Style::Body);
    if focused && blink {
        cv.fill(Rect::new(r.x + 10 + w + 1, ty, 2, Style::Body.height()), th.accent);
    }
    if text.is_empty() && focused {
        font::draw_fit(cv, r.x + 14, ty, placeholder, th.faint, Style::Body, max_w);
    }
}

/// A text field with all of its text selected (typing replaces it), like Run's remembered command.
pub fn text_field_selected(cv: &mut Canvas, th: &Theme, r: Rect, text: &str) {
    cv.round_rect(r, th.radius.min(6), th.bg, 230);
    cv.round_stroke(r, th.radius.min(6), th.accent, 255);
    let ty = text_y(r, Style::Body);
    let shown = tail_fitting(text, r.w - 24);
    let w = font::width(&shown, Style::Body);
    cv.round_rect(Rect::new(r.x + 8, ty - 3, w + 4, Style::Body.height() + 6), 3, th.accent, 80);
    font::draw(cv, r.x + 10, ty, &shown, th.text, Style::Body);
}

/// The end of `text` that fits in `max_w` pixels (a field shows where you're typing).
fn tail_fitting(text: &str, max_w: i32) -> alloc::string::String {
    let chars: Vec<char> = text.chars().collect();
    let mut start = 0;
    while start < chars.len() && font::width(&chars[start..].iter().collect::<alloc::string::String>(), Style::Body) > max_w {
        start += 1;
    }
    chars[start..].iter().collect()
}

/// Apply a typed key to a single-line text buffer. Returns true if it changed.
pub fn edit_line(buf: &mut alloc::string::String, key: crate::input::Key) -> bool {
    use crate::input::Key;
    match key {
        Key::Char(c) if !c.is_control() => {
            buf.push(c);
            true
        }
        Key::Backspace => buf.pop().is_some(),
        _ => false,
    }
}

/// Word wrap to a pixel width in the body font.
pub fn wrap(text: &str, max_w: i32) -> Vec<alloc::string::String> {
    font::wrap(text, max_w, Style::Body)
}

pub fn panel(cv: &mut Canvas, th: &Theme, r: Rect) {
    if th.shadows {
        cv.shadow(r, th.radius, 160);
    }
    // floating panels get a quarter of the transparency: without a blur behind them, sharp
    // windows and text showing through look like glitches
    let alpha = 255 - (255 - th.alpha.min(255)) / 4;
    cv.round_rect(r, th.radius, th.surface, alpha);
    cv.round_stroke(r, th.radius, th.border, 255);
}

/// A line of text being edited, with a caret, a selection and the clipboard.
#[derive(Default, Clone)]
pub struct LineEdit {
    chars: Vec<char>,
    /// Between characters: 0..=len.
    caret: usize,
    /// The other end of the selection.
    anchor: usize,
    /// First character shown.
    first: usize,
}

impl LineEdit {
    pub fn new(s: &str) -> LineEdit {
        let mut e = LineEdit::default();
        e.set(s);
        e
    }

    /// Replace the text; the caret goes to the end.
    pub fn set(&mut self, s: &str) {
        self.chars = s.chars().collect();
        self.caret = self.chars.len();
        self.anchor = self.caret;
        self.first = 0;
    }

    pub fn text(&self) -> alloc::string::String {
        self.chars.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.chars.len();
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    /// The selected range of characters (empty: nothing selected).
    pub fn selection(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    fn selected_text(&self) -> alloc::string::String {
        let (a, b) = self.selection();
        self.chars[a..b].iter().collect()
    }

    fn remove_selection(&mut self) -> bool {
        let (a, b) = self.selection();
        self.chars.drain(a..b);
        (self.caret, self.anchor) = (a, a);
        a != b
    }

    pub fn insert(&mut self, s: &str) {
        self.remove_selection();
        for c in s.chars().filter(|c| !c.is_control()) {
            self.chars.insert(self.caret, c);
            self.caret += 1;
        }
        self.anchor = self.caret;
    }

    /// Where the word before or after the caret ends.
    fn word(&self, back: bool) -> usize {
        let mut i = self.caret;
        let sep = |c: char| !c.is_alphanumeric();
        if back {
            while i > 0 && sep(self.chars[i - 1]) {
                i -= 1;
            }
            while i > 0 && !sep(self.chars[i - 1]) {
                i -= 1;
            }
        } else {
            while i < self.chars.len() && !sep(self.chars[i]) {
                i += 1;
            }
            while i < self.chars.len() && sep(self.chars[i]) {
                i += 1;
            }
        }
        i
    }

    /// Handle a key. True if the text changed.
    pub fn key(&mut self, k: crate::input::KeyEvent) -> bool {
        use crate::input::Key;
        let (ctrl, shift) = (k.mods.ctrl, k.mods.shift);
        let go = |e: &mut Self, to: usize| {
            e.caret = to;
            if !shift {
                e.anchor = to;
            }
            false
        };
        match k.key {
            Key::Char('a' | 'A') if ctrl => {
                self.select_all();
                false
            }
            Key::Char('c' | 'C') if ctrl => {
                if self.caret != self.anchor {
                    crate::apps::copy_text(&self.selected_text());
                }
                false
            }
            Key::Char('x' | 'X') if ctrl => {
                if self.caret != self.anchor {
                    crate::apps::copy_text(&self.selected_text());
                }
                self.remove_selection()
            }
            Key::Char('v' | 'V') if ctrl => {
                self.insert(&crate::apps::clip_text());
                true
            }
            Key::Char(_) if ctrl || k.mods.alt => false,
            Key::Char(c) if !c.is_control() => {
                let mut b = [0u8; 4];
                self.insert(c.encode_utf8(&mut b));
                true
            }
            Key::Backspace | Key::Delete => {
                if self.caret == self.anchor {
                    let back = k.key == Key::Backspace;
                    self.anchor = if ctrl { self.word(back) } else if back { self.caret.saturating_sub(1) } else { (self.caret + 1).min(self.chars.len()) };
                }
                self.remove_selection()
            }
            Key::Left if !shift && self.caret != self.anchor && !ctrl => {
                let a = self.selection().0;
                go(self, a)
            }
            Key::Right if !shift && self.caret != self.anchor && !ctrl => {
                let b = self.selection().1;
                go(self, b)
            }
            Key::Left => {
                let to = if ctrl { self.word(true) } else { self.caret.saturating_sub(1) };
                go(self, to)
            }
            Key::Right => {
                let to = if ctrl { self.word(false) } else { (self.caret + 1).min(self.chars.len()) };
                go(self, to)
            }
            Key::Home => go(self, 0),
            Key::End => {
                let n = self.chars.len();
                go(self, n)
            }
            _ => false,
        }
    }

    fn x_of(&self, i: usize) -> i32 {
        font::width(&self.chars[self.first.min(i)..i].iter().collect::<alloc::string::String>(), Style::Body)
    }

    /// Put the caret at `x` pixels from where the text starts (`extend`: selecting).
    pub fn click(&mut self, x: i32, extend: bool) {
        let mut i = self.first;
        while i < self.chars.len() && (self.x_of(i) + self.x_of(i + 1)) / 2 < x {
            i += 1;
        }
        self.caret = i;
        if !extend {
            self.anchor = i;
        }
    }

    /// Draw the text (no frame) in `r`.
    pub fn draw_text(&mut self, cv: &mut Canvas, th: &Theme, r: Rect, placeholder: &str, focused: bool, blink: bool) {
        let ty = text_y(r, Style::Body);
        if self.chars.is_empty() {
            font::draw_fit(cv, r.x + if focused { 4 } else { 0 }, ty, placeholder, th.faint, Style::Body, r.w - 4);
        }
        if !focused {
            self.first = 0;
        } else if self.caret < self.first {
            self.first = self.caret;
        }
        while focused && self.first < self.caret && self.x_of(self.caret) > r.w - 4 {
            self.first += 1;
        }
        let old = cv.set_clip(r.intersect(&cv.clip()));
        if focused && self.caret != self.anchor {
            let (a, b) = self.selection();
            let (xa, xb) = (if a <= self.first { 0 } else { self.x_of(a) }, self.x_of(b));
            cv.round_rect(Rect::new(r.x + xa - 1, ty - 3, xb - xa + 2, Style::Body.height() + 6), 3, th.accent, 90);
        }
        let shown: alloc::string::String = self.chars[self.first..].iter().take(400).collect();
        font::draw(cv, r.x, ty, &shown, th.text, Style::Body);
        if focused && blink {
            cv.fill(Rect::new(r.x + self.x_of(self.caret), ty - 1, 2, Style::Body.height() + 2), th.accent);
        }
        cv.set_clip(old);
    }

    /// Draw it as a text field; `left` pixels are kept free for an icon.
    pub fn draw(&mut self, cv: &mut Canvas, th: &Theme, r: Rect, left: i32, placeholder: &str, focused: bool, blink: bool) {
        cv.round_rect(r, th.radius.min(6), th.bg, 230);
        cv.round_stroke(r, th.radius.min(6), if focused { th.accent } else { th.border }, 255);
        self.draw_text(cv, th, Rect::new(r.x + 10 + left, r.y, r.w - 20 - left, r.h), placeholder, focused, blink);
    }
}
