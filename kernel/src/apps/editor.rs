//! Text Editor with a read-only hex view for binary files.

use super::{App, AppId, Level, Mouse, Sys};
use crate::fs::{self, magic};
use crate::gfx::font::{self, Style};
use crate::gfx::{Canvas, Rect};
use crate::input::{Key, KeyEvent};
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

const T_SAVE: u32 = 1;
const T_SAVEAS: u32 = 2;
const T_WRAP: u32 = 3;
const T_TEXT: u32 = 10;

pub struct Editor {
    path: Option<String>,
    lines: Vec<String>,
    row: usize,
    col: usize,
    top: usize,
    dirty: bool,
    hex: Option<Vec<u8>>,
    kind: String,
    saving_as: Option<String>,
    hits: Hits,
    hover: Option<u32>,
    text_rect: Rect,
}

impl Editor {
    pub fn new(path: Option<String>, sys: &mut Sys) -> Self {
        let mut e = Editor {
            path: None,
            lines: alloc::vec![String::new()],
            row: 0,
            col: 0,
            top: 0,
            dirty: false,
            hex: None,
            kind: "Plain text".into(),
            saving_as: None,
            hits: Hits::default(),
            hover: None,
            text_rect: Rect::default(),
        };
        if let Some(p) = path {
            match sys.vfs.read(&p) {
                Ok(d) => {
                    let t = magic::identify_named(&p, &d);
                    e.kind = t.name.into();
                    let text_like = t.category == magic::Category::Text || d.is_empty() || core::str::from_utf8(&d).is_ok() && !d.contains(&0);
                    if text_like {
                        let s = String::from_utf8_lossy(&d).replace("\r\n", "\n").replace('\t', "    ");
                        e.lines = s.split('\n').map(|l| l.to_string()).collect();
                    } else {
                        e.hex = Some(d);
                    }
                }
                Err(err) => sys.notify("Can't open", &err.msg(), Level::Warning),
            }
            e.path = Some(p);
        }
        e
    }

    fn save(&mut self, sys: &mut Sys) {
        let Some(p) = self.path.clone() else {
            self.saving_as = Some("/home/ghost/Documents/Untitled.txt".into());
            return;
        };
        let data = self.lines.join("\n");
        match sys.vfs.write(&p, data.as_bytes()) {
            Ok(()) => {
                self.dirty = false;
                sys.add_recent(&p);
            }
            Err(e) => sys.notify("Save failed", &e.msg(), Level::Warning),
        }
    }

    fn clamp_col(&mut self) {
        self.col = self.col.min(self.lines[self.row].chars().count());
    }

    fn byte_idx(s: &str, col: usize) -> usize {
        s.char_indices().nth(col).map(|(i, _)| i).unwrap_or(s.len())
    }

    fn visible_rows(&self) -> usize {
        (self.text_rect.h / 20).max(1) as usize
    }

    fn scroll_to_cursor(&mut self) {
        let v = self.visible_rows();
        if self.row < self.top {
            self.top = self.row;
        } else if self.row >= self.top + v {
            self.top = self.row + 1 - v;
        }
    }
}

impl App for Editor {
    fn id(&self) -> AppId {
        AppId::Editor
    }
    fn title(&self) -> String {
        let name = self.path.as_deref().map(fs::file_name).unwrap_or("Untitled");
        format!("{}{} - Text Editor", if self.dirty { "* " } else { "" }, name)
    }
    fn default_size(&self) -> (i32, i32) {
        (900, 620)
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        // toolbar
        let mut x = r.x + 10;
        for (tag, label) in [(T_SAVE, "Save  Ctrl+S"), (T_SAVEAS, "Save as")] {
            let w = font::width(label, Style::Body) + 24;
            let b = Rect::new(x, r.y + 6, w, 30);
            self.hits.add(b, tag);
            if self.hover == Some(tag) {
                cv.round_rect(b, 6, th.hover, 255);
            }
            let enabled = self.hex.is_none();
            font::draw(cv, b.x + 12, widgets::text_y(b, Style::Body), label, if enabled { th.text } else { th.faint }, Style::Body);
            x += w + 4;
        }
        let _ = T_WRAP;
        cv.hline(r.x, r.y + 42, r.w, th.border);
        let status_h = 28;
        let ta = Rect::new(r.x, r.y + 43, r.w, r.h - 43 - status_h - if self.saving_as.is_some() { 46 } else { 0 });
        self.text_rect = Rect::new(ta.x + 60, ta.y + 8, ta.w - 70, ta.h - 16);
        self.hits.add(ta, T_TEXT);
        cv.fill(ta, th.bg);
        let cw = Style::Mono.char_w();
        if let Some(data) = &self.hex {
            let v = self.visible_rows();
            let total = data.len().div_ceil(16);
            self.top = self.top.min(total.saturating_sub(v));
            for k in 0..v {
                let line = self.top + k;
                if line >= total {
                    break;
                }
                let chunk = &data[line * 16..(line * 16 + 16).min(data.len())];
                let y = self.text_rect.y + k as i32 * 20;
                font::draw(cv, ta.x + 10, y, &format!("{:08x}", line * 16), th.faint, Style::Mono);
                let hex: String = chunk.iter().map(|b| format!("{b:02x} ")).collect();
                font::draw(cv, ta.x + 10 + 10 * cw, y, &hex, th.text, Style::Mono);
                let asc: String = chunk.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
                font::draw(cv, ta.x + 10 + 60 * cw, y, &asc, th.dim, Style::Mono);
            }
        } else {
            let v = self.visible_rows();
            for k in 0..v {
                let i = self.top + k;
                if i >= self.lines.len() {
                    break;
                }
                let y = self.text_rect.y + k as i32 * 20;
                let n = format!("{:>4}", i + 1);
                font::draw(cv, ta.x + 8, y, &n, if i == self.row { th.accent } else { th.faint }, Style::Mono);
                if i == self.row {
                    cv.fill_a(Rect::new(self.text_rect.x - 6, y - 1, self.text_rect.w + 6, 20), th.accent, 14);
                }
                font::draw(cv, self.text_rect.x, y, &self.lines[i], th.text, Style::Mono);
            }
            if sys.blink && self.saving_as.is_none() && self.row >= self.top && self.row < self.top + v {
                let x = self.text_rect.x + self.col as i32 * cw;
                let y = self.text_rect.y + (self.row - self.top) as i32 * 20;
                cv.fill(Rect::new(x, y, 2, 18), th.accent);
            }
        }
        let mut sy = ta.bottom();
        if let Some(p) = &self.saving_as {
            let bar = Rect::new(r.x, sy, r.w, 46);
            cv.fill(bar, th.surface2);
            let lw = font::draw(cv, bar.x + 14, widgets::text_y(bar, Style::Bold), "Save as:", th.text, Style::Bold);
            widgets::text_field(cv, th, Rect::new(bar.x + 28 + lw, bar.y + 7, bar.w - lw - 60, 32), p, "", true, sys.blink);
            sy += 46;
        }
        let st = Rect::new(r.x, sy, r.w, status_h);
        cv.fill(st, th.surface2);
        cv.hline(r.x, st.y, r.w, th.border);
        let left = if self.hex.is_some() {
            format!("Hex view (read-only)  ·  {} bytes", self.hex.as_ref().map(|d| d.len()).unwrap_or(0))
        } else {
            format!("Ln {}, Col {}  ·  {} lines", self.row + 1, self.col + 1, self.lines.len())
        };
        let right = format!("{}  ·  UTF-8", self.kind);
        let rw = font::width(&right, Style::Body).min(st.w / 2);
        font::draw_fit(cv, st.x + 12, widgets::text_y(st, Style::Body), &left, th.dim, Style::Body, st.w - rw - 48);
        font::draw_fit(cv, st.right() - rw - 12, widgets::text_y(st, Style::Body), &right, th.dim, Style::Body, rw);
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Wheel { lines, .. } => {
                self.top = (self.top as i32 - lines).max(0) as usize;
                true
            }
            Mouse::Down { x, y, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    Some(T_SAVE) if self.hex.is_none() => self.save(sys),
                    Some(T_SAVEAS) if self.hex.is_none() => {
                        self.saving_as = Some(self.path.clone().unwrap_or_else(|| "/home/ghost/Documents/Untitled.txt".into()));
                    }
                    Some(T_TEXT) if self.hex.is_none() => {
                        let tr = self.text_rect;
                        let row = self.top + ((y - tr.y).max(0) / 20) as usize;
                        self.row = row.min(self.lines.len() - 1);
                        self.col = ((x - tr.x).max(0) / Style::Mono.char_w()) as usize;
                        self.clamp_col();
                    }
                    _ => {}
                }
                true
            }
            Mouse::Up { .. } => false,
        }
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        if let Some(p) = &mut self.saving_as {
            match k.key {
                Key::Enter => {
                    let path = fs::normalize(p);
                    self.saving_as = None;
                    self.path = Some(path);
                    self.save(sys);
                }
                Key::Escape => self.saving_as = None,
                key => {
                    widgets::edit_line(p, key);
                }
            }
            return true;
        }
        if k.mods.ctrl && matches!(k.key, Key::Char('s') | Key::Char('S')) {
            if self.hex.is_none() {
                self.save(sys);
            }
            return true;
        }
        if self.hex.is_some() {
            match k.key {
                Key::Down => self.top += 1,
                Key::Up => self.top = self.top.saturating_sub(1),
                Key::PageDown => self.top += 20,
                Key::PageUp => self.top = self.top.saturating_sub(20),
                _ => return false,
            }
            return true;
        }
        match k.key {
            Key::Char(c) if !c.is_control() && !k.mods.ctrl => {
                let line = &mut self.lines[self.row];
                let i = Self::byte_idx(line, self.col);
                line.insert(i, c);
                self.col += 1;
                self.dirty = true;
            }
            Key::Tab => {
                let line = &mut self.lines[self.row];
                let i = Self::byte_idx(line, self.col);
                line.insert_str(i, "    ");
                self.col += 4;
                self.dirty = true;
            }
            Key::Enter => {
                let line = &mut self.lines[self.row];
                let i = Self::byte_idx(line, self.col);
                let rest = line.split_off(i);
                self.lines.insert(self.row + 1, rest);
                self.row += 1;
                self.col = 0;
                self.dirty = true;
            }
            Key::Backspace => {
                if self.col > 0 {
                    let line = &mut self.lines[self.row];
                    let i = Self::byte_idx(line, self.col - 1);
                    line.remove(i);
                    self.col -= 1;
                    self.dirty = true;
                } else if self.row > 0 {
                    let cur = self.lines.remove(self.row);
                    self.row -= 1;
                    self.col = self.lines[self.row].chars().count();
                    self.lines[self.row].push_str(&cur);
                    self.dirty = true;
                }
            }
            Key::Delete => {
                let n = self.lines[self.row].chars().count();
                if self.col < n {
                    let line = &mut self.lines[self.row];
                    let i = Self::byte_idx(line, self.col);
                    line.remove(i);
                    self.dirty = true;
                } else if self.row + 1 < self.lines.len() {
                    let next = self.lines.remove(self.row + 1);
                    self.lines[self.row].push_str(&next);
                    self.dirty = true;
                }
            }
            Key::Left => {
                if self.col > 0 {
                    self.col -= 1;
                } else if self.row > 0 {
                    self.row -= 1;
                    self.col = self.lines[self.row].chars().count();
                }
            }
            Key::Right => {
                if self.col < self.lines[self.row].chars().count() {
                    self.col += 1;
                } else if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = 0;
                }
            }
            Key::Up => {
                self.row = self.row.saturating_sub(1);
                self.clamp_col();
            }
            Key::Down => {
                self.row = (self.row + 1).min(self.lines.len() - 1);
                self.clamp_col();
            }
            Key::Home => self.col = 0,
            Key::End => self.col = self.lines[self.row].chars().count(),
            Key::PageUp => {
                self.row = self.row.saturating_sub(self.visible_rows());
                self.clamp_col();
            }
            Key::PageDown => {
                self.row = (self.row + self.visible_rows()).min(self.lines.len() - 1);
                self.clamp_col();
            }
            _ => return false,
        }
        self.scroll_to_cursor();
        true
    }
}
