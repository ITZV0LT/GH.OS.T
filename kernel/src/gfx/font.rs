//! Text rendering: Inter for the interface and JetBrains Mono for terminal/code, pre-rendered
//! by `tools/fontgen` into anti-aliased glyph bitmaps (see that tool for the file format).

use super::{Canvas, Color};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

static DATA: &[u8] = include_bytes!("fonts.bin");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Body,
    Bold,
    Title,
    Big,
    Huge,
    /// Monospace (terminal, editor, hex views).
    Mono,
    Small,
    Medium,
    /// Very large title lettering (only the characters of "GH.OS.T").
    Display,
}

#[derive(Clone, Copy)]
struct Glyph {
    /// Advance in 1/64 px.
    adv: u16,
    xmin: i16,
    ymin: i16,
    w: u16,
    h: u16,
    off: u32,
}

struct Face {
    size: i32,
    baseline: i32,
    line_h: i32,
    latin: [Option<Glyph>; 256],
    other: BTreeMap<char, Glyph>,
}

impl Face {
    #[inline]
    fn glyph(&self, c: char) -> Option<&Glyph> {
        if (c as u32) < 256 { self.latin[c as usize].as_ref() } else { self.other.get(&c) }
    }
    #[inline]
    fn glyph_or_fallback(&self, c: char) -> Option<&Glyph> {
        self.glyph(c).or_else(|| self.glyph(match c {
            '\u{2026}' => '.',
            '\u{2713}' => 'v',
            _ => '?',
        }))
    }
}

struct Fonts {
    faces: Vec<Face>,
    bitmap: &'static [u8],
}

static FONTS: spin::Once<Fonts> = spin::Once::new();

fn rd16(o: &mut usize) -> u16 {
    let v = u16::from_le_bytes([DATA[*o], DATA[*o + 1]]);
    *o += 2;
    v
}
fn rd32(o: &mut usize) -> u32 {
    let v = u32::from_le_bytes([DATA[*o], DATA[*o + 1], DATA[*o + 2], DATA[*o + 3]]);
    *o += 4;
    v
}

fn fonts() -> &'static Fonts {
    FONTS.call_once(|| {
        assert!(&DATA[..4] == b"GHFN", "bad font data");
        let mut o = 4;
        let n = rd16(&mut o) as usize;
        let mut faces = Vec::with_capacity(n);
        for _ in 0..n {
            let size = rd16(&mut o) as i32;
            let baseline = rd16(&mut o) as i32;
            let line_h = rd16(&mut o) as i32;
            let glyphs = rd16(&mut o) as usize;
            let kerns = rd32(&mut o) as usize;
            let mut face = Face { size, baseline, line_h, latin: [None; 256], other: BTreeMap::new() };
            for _ in 0..glyphs {
                let c = rd32(&mut o);
                let g = Glyph {
                    adv: rd16(&mut o),
                    xmin: rd16(&mut o) as i16,
                    ymin: rd16(&mut o) as i16,
                    w: rd16(&mut o),
                    h: rd16(&mut o),
                    off: rd32(&mut o),
                };
                match char::from_u32(c) {
                    Some(ch) if c < 256 => face.latin[ch as usize] = Some(g),
                    Some(ch) => {
                        face.other.insert(ch, g);
                    }
                    None => {}
                }
            }
            o += kerns * 10;
            faces.push(face);
        }
        let len = rd32(&mut o) as usize;
        Fonts { faces, bitmap: &DATA[o..o + len] }
    })
}

impl Style {
    fn face(self) -> &'static Face {
        let i = match self {
            Style::Body => 0,
            Style::Bold => 1,
            Style::Title => 2,
            Style::Big => 3,
            Style::Huge => 4,
            Style::Mono => 5,
            Style::Small => 6,
            Style::Medium => 7,
            Style::Display => 8,
        };
        &fonts().faces[i]
    }
    /// Nominal text height used for vertical centering (the font's pixel size).
    pub fn height(self) -> i32 {
        self.face().size
    }
    /// Recommended distance between lines.
    pub fn line_height(self) -> i32 {
        self.face().line_h
    }
    /// Width of one character cell for monospace layouts; average width for proportional text.
    pub fn char_w(self) -> i32 {
        let f = self.face();
        let g = f.glyph(if self == Style::Mono { 'M' } else { 'n' });
        g.map(|g| (g.adv as i32 + 32) / 64).unwrap_or(8).max(1)
    }
}

/// Width of `s` in pixels.
pub fn width(s: &str, style: Style) -> i32 {
    let f = style.face();
    let adv: u32 = s.chars().map(|c| f.glyph_or_fallback(c).map(|g| g.adv as u32).unwrap_or(0)).sum();
    ((adv + 32) / 64) as i32
}

pub fn draw(cv: &mut Canvas, x: i32, y: i32, s: &str, c: Color, style: Style) -> i32 {
    let f = style.face();
    let clip = cv.clip();
    if y >= clip.bottom() || y + f.line_h <= clip.y || x >= clip.right() {
        return width(s, style);
    }
    let bitmap = fonts().bitmap;
    let base = y + f.baseline;
    let mut pen: i32 = x * 64;
    for ch in s.chars() {
        let Some(g) = f.glyph_or_fallback(ch) else { continue };
        let gx = (pen + 32) / 64 + g.xmin as i32;
        if gx >= clip.right() {
            break;
        }
        let (gw, gh) = (g.w as i32, g.h as i32);
        if gw > 0 && gx + gw > clip.x {
            let top = base - g.ymin as i32 - gh;
            let y0 = top.max(clip.y);
            let y1 = (top + gh).min(clip.bottom());
            let x0 = gx.max(clip.x);
            let x1 = (gx + gw).min(clip.right());
            for py in y0..y1 {
                let row = g.off as usize + ((py - top) * gw) as usize;
                let dst = (py * cv.w) as usize;
                for px in x0..x1 {
                    let a = bitmap[row + (px - gx) as usize] as u32;
                    if a > 0 {
                        let i = dst + px as usize;
                        cv.buf[i] = super::blend(cv.buf[i], c, a);
                    }
                }
            }
        }
        pen += g.adv as i32;
    }
    (pen + 32) / 64 - x
}

/// Draw text truncated with an ellipsis to fit `max_w` pixels.
pub fn draw_fit(cv: &mut Canvas, x: i32, y: i32, s: &str, c: Color, style: Style, max_w: i32) -> i32 {
    if width(s, style) <= max_w {
        return draw(cv, x, y, s, c, style);
    }
    let ell = width("\u{2026}", style);
    if max_w <= ell {
        return 0;
    }
    let f = style.face();
    let mut acc = 0i32;
    let mut t = String::new();
    for ch in s.chars() {
        let a = f.glyph_or_fallback(ch).map(|g| g.adv as i32).unwrap_or(0);
        if (acc + a + 32) / 64 + ell > max_w {
            break;
        }
        acc += a;
        t.push(ch);
    }
    let t = String::from(t.trim_end());
    let w = draw(cv, x, y, &t, c, style);
    w + draw(cv, x + w, y, "\u{2026}", c, style)
}

/// Draw text centered horizontally within [x, x+w).
pub fn draw_center(cv: &mut Canvas, x: i32, w: i32, y: i32, s: &str, c: Color, style: Style) {
    let tw = width(s, style);
    draw(cv, x + (w - tw) / 2, y, s, c, style);
}

/// Draw text word-wrapped to `max_w` pixels; returns the height used.
pub fn draw_wrapped(cv: &mut Canvas, x: i32, y: i32, s: &str, c: Color, style: Style, max_w: i32) -> i32 {
    let lh = style.line_height().max(style.height() + 4);
    let lines = wrap(s, max_w.max(20), style);
    for (k, line) in lines.iter().enumerate() {
        draw(cv, x, y + k as i32 * lh, line, c, style);
    }
    lines.len() as i32 * lh
}

/// Split text into lines no wider than `max_w` pixels (word wrap, long words broken).
pub fn wrap(text: &str, max_w: i32, style: Style) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            let cand = if line.is_empty() { String::from(word) } else { alloc::format!("{line} {word}") };
            if width(&cand, style) <= max_w || line.is_empty() && width(word, style) <= max_w {
                line = cand;
                continue;
            }
            if !line.is_empty() {
                out.push(core::mem::take(&mut line));
            }
            // break words that are too long on their own
            let mut part = String::new();
            for ch in word.chars() {
                part.push(ch);
                if width(&part, style) > max_w && part.chars().count() > 1 {
                    let last = part.pop().unwrap();
                    out.push(core::mem::take(&mut part));
                    part.push(last);
                }
            }
            line = part;
        }
        out.push(line);
    }
    out
}
