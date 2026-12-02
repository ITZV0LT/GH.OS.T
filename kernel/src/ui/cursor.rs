//! Software mouse pointer. The pointer is stamped into the back buffer right before the
//! changed regions are sent to the display and removed right after, so every screen update
//! already contains the pointer: it never flickers, and moving it costs two 48x48 blends.

use super::theme::Theme;
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::settings;
use alloc::vec::Vec;

pub const SIZE: i32 = 48;

pub struct Cursor {
    /// Pixels underneath the stamped pointer, and where it was stamped.
    under: Vec<u32>,
    stamped: Option<Rect>,
    /// Where the pointer is currently visible on screen.
    pub shown: Option<Rect>,
    /// Pre-rendered pointer image: (color, alpha) per pixel, and the settings it was made for.
    sprite: Vec<(u32, u32)>,
    sprite_key: (i32, i32, u32),
}

/// Arrow outline in a 12x19 design grid.
const ARROW: &[(f32, f32)] = &[(0.0, 0.0), (0.0, 16.0), (4.0, 12.5), (7.0, 19.0), (9.6, 18.0), (6.8, 11.8), (11.5, 11.8)];

fn inside(poly: &[(f32, f32)], x: f32, y: f32) -> bool {
    let mut c = false;
    let n = poly.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            c = !c;
        }
        j = i;
    }
    c
}

impl Cursor {
    pub fn new() -> Self {
        Cursor { under: alloc::vec![0; (SIZE * SIZE) as usize], stamped: None, shown: None, sprite: Vec::new(), sprite_key: (-1, -1, 0) }
    }

    /// Screen rectangle the pointer occupies when its hotspot is at (x, y).
    pub fn rect(&self, x: i32, y: i32) -> Rect {
        let hot = if settings::get("cursor_style") >= 2 { SIZE / 2 } else { 4 };
        Rect::new(x - hot, y - hot, SIZE, SIZE)
    }

    /// Blend the pointer into `back` at (x, y), remembering what was underneath.
    pub fn stamp(&mut self, back: &mut Canvas, x: i32, y: i32) {
        let style = settings::get("cursor_style");
        let accent = Theme::current().accent;
        let key = (style, settings::get("cursor_size"), accent);
        if key != self.sprite_key {
            self.sprite = make_sprite(style, key.1, accent);
            self.sprite_key = key;
        }
        let r = self.rect(x, y);
        for cy in 0..SIZE {
            let sy = r.y + cy;
            if sy < 0 || sy >= back.h {
                continue;
            }
            for cx in 0..SIZE {
                let sx = r.x + cx;
                if sx < 0 || sx >= back.w {
                    continue;
                }
                let i = (sy * back.w + sx) as usize;
                let k = (cy * SIZE + cx) as usize;
                self.under[k] = back.buf[i];
                let (c, a) = self.sprite[k];
                if a > 0 {
                    back.buf[i] = crate::gfx::blend(back.buf[i], c, a);
                }
            }
        }
        self.stamped = Some(r);
    }

    /// Undo `stamp`, leaving `back` exactly as composed.
    pub fn unstamp(&mut self, back: &mut Canvas) {
        let Some(r) = self.stamped.take() else { return };
        for cy in 0..SIZE {
            let sy = r.y + cy;
            if sy < 0 || sy >= back.h {
                continue;
            }
            for cx in 0..SIZE {
                let sx = r.x + cx;
                if sx >= 0 && sx < back.w {
                    back.buf[(sy * back.w + sx) as usize] = self.under[(cy * SIZE + cx) as usize];
                }
            }
        }
    }
}

/// Draw the pointer shape onto a canvas.
fn render_shape(buf: &mut Canvas, style: i32, size: i32, accent: u32) {
    let scale = [1.0f32, 1.5, 2.0][size as usize % 3];
    match style {
        1 => {
            let s = (20.0 * scale) as i32;
            icons::draw(buf, Icon::Ghost, Rect::new(4, 4, s, s), accent);
        }
        2 => {
            let c = (SIZE / 2) as f32 + 0.5;
            let l = 9.0 * scale;
            for (w, col) in [(3.0, 0x000000), (1.4, 0xFFFFFF)] {
                buf.line(c - l, c, c + l, c, w, col);
                buf.line(c, c - l, c, c + l, w, col);
            }
        }
        3 => {
            let c = (SIZE / 2) as f32 + 0.5;
            buf.circle(c, c, 5.0 * scale, 0x000000, 200);
            buf.circle(c, c, 3.5 * scale, accent, 255);
        }
        _ => {
            let s = 1.1 * scale;
            let poly: alloc::vec::Vec<(f32, f32)> = ARROW.iter().map(|(px, py)| (4.0 + px * s, 4.0 + py * s)).collect();
            for cy in 0..SIZE {
                for cx in 0..SIZE {
                    let mut cov = 0;
                    let mut edge = 0;
                    for sy in 0..4 {
                        for sx in 0..4 {
                            let px = cx as f32 + (sx as f32 + 0.5) / 4.0;
                            let py = cy as f32 + (sy as f32 + 0.5) / 4.0;
                            if inside(&poly, px, py) {
                                cov += 1;
                                let near = [(-1.2, 0.0), (1.2, 0.0), (0.0, -1.2), (0.0, 1.2)].iter().any(|(dx, dy)| !inside(&poly, px + dx, py + dy));
                                if near {
                                    edge += 1;
                                }
                            }
                        }
                    }
                    if cov > 0 {
                        let fill = if edge * 2 > cov { 0x05080C } else { 0xF2FBFF };
                        buf.put_a(cx, cy, fill, (cov * 255 / 16) as u32);
                    }
                }
            }
        }
    }
}

/// Render the pointer once over black and once over white, and recover color + alpha from the
/// difference. Moving the pointer is then just a 48x48 blend.
fn make_sprite(style: i32, size: i32, accent: u32) -> alloc::vec::Vec<(u32, u32)> {
    let mut black = Canvas::new(SIZE, SIZE);
    let mut white = Canvas::new(SIZE, SIZE);
    white.fill(white.bounds(), 0xFFFFFF);
    render_shape(&mut black, style, size, accent);
    render_shape(&mut white, style, size, accent);
    let ch = |p: u32, s: u32| (p >> s) & 0xFF;
    black
        .buf
        .iter()
        .zip(white.buf.iter())
        .map(|(&b, &w)| {
            let a = 255 - (ch(w, 8) as i32 - ch(b, 8) as i32).clamp(0, 255) as u32;
            if a == 0 {
                return (0, 0);
            }
            let un = |s: u32| ((ch(b, s) * 255 + a / 2) / a).min(255);
            ((un(16) << 16) | (un(8) << 8) | un(0), a)
        })
        .collect()
}
