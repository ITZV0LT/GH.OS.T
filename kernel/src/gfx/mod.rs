//! Software rendering: canvases, colors, shapes, text.

pub mod font;
pub mod icons;
pub mod wallpaper;

use alloc::vec;
use alloc::vec::Vec;

/// 0x00RRGGBB
pub type Color = u32;

#[allow(dead_code)]
pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
    ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

#[inline]
pub fn blend(dst: Color, src: Color, a: u32) -> Color {
    if a >= 255 {
        return src;
    }
    if a == 0 {
        return dst;
    }
    let ia = 255 - a;
    // (x * 257 + 257) >> 16 == x / 255 for the 0..=65025 range, without a division.
    let ch = |sh: u32| -> u32 {
        let v = ((src >> sh) & 0xFF) * a + ((dst >> sh) & 0xFF) * ia;
        (v * 257 + 257) >> 16
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// Integer square root (floor).
#[inline]
pub fn isqrt(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut x = 1u64 << ((64 - n.leading_zeros()).div_ceil(2));
    loop {
        let y = (x + n / x) >> 1;
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// Sub-pixel precision for shape math: 1 pixel = 256 units. (The UEFI target has no hardware
/// floating point, so all per-pixel shape math is done in integers.)
const FX: i64 = 256;

#[inline]
fn fx(v: f32) -> i64 {
    (v * FX as f32) as i64
}

/// Coverage (0..=256) of a pixel whose center is `d` units from an edge at `edge` units.
#[inline]
fn cov(edge: i64, d: i64) -> i64 {
    (edge + FX / 2 - d).clamp(0, FX)
}

/// Cached anti-aliased quarter-circle masks for rounded corners: (radius, stroke) -> radius^2 alphas.
static CORNERS: spin::Mutex<alloc::collections::BTreeMap<(i32, bool), Vec<u8>>> = spin::Mutex::new(alloc::collections::BTreeMap::new());

/// Top-left corner mask; entry (x, y) is the coverage of pixel (x, y) in a radius x radius box.
fn corner_mask(rad: i32, stroke: bool) -> Vec<u8> {
    let mut m = CORNERS.lock();
    if let Some(v) = m.get(&(rad, stroke)) {
        return v.clone();
    }
    let r = rad as i64 * FX;
    let mut v = alloc::vec![0u8; (rad * rad) as usize];
    for y in 0..rad {
        for x in 0..rad {
            let dx = r - (x as i64 * FX + FX / 2);
            let dy = r - (y as i64 * FX + FX / 2);
            let d = isqrt((dx * dx + dy * dy) as u64) as i64;
            let c = if stroke {
                (FX - (d - (r - FX / 2)).abs()).clamp(0, FX)
            } else {
                cov(r, d)
            };
            v[(y * rad + x) as usize] = (c * 255 / FX) as u8;
        }
    }
    m.insert((rad, stroke), v.clone());
    v
}


pub fn lerp(a: Color, b: Color, t: f32) -> Color {
    blend(a, b, (t.clamp(0.0, 1.0) * 255.0) as u32)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.right() && py < self.bottom()
    }
    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        Rect::new(x, y, (r - x).max(0), (b - y).max(0))
    }
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x = self.x.min(o.x);
        let y = self.y.min(o.y);
        Rect::new(x, y, self.right().max(o.right()) - x, self.bottom().max(o.bottom()) - y)
    }
    pub fn inset(&self, d: i32) -> Rect {
        Rect::new(self.x + d, self.y + d, self.w - 2 * d, self.h - 2 * d)
    }
    pub fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

pub struct Canvas {
    pub w: i32,
    pub h: i32,
    pub buf: Vec<u32>,
    clip: Rect,
    /// Outer limit for all drawing; every clip is intersected with it.
    limit: Rect,
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Self {
        Canvas { w, h, buf: vec![0; (w * h) as usize], clip: Rect::new(0, 0, w, h), limit: Rect::new(0, 0, w, h) }
    }

    /// Restrict all drawing to `r` (None = whole canvas). Resets the clip.
    pub fn set_limit(&mut self, r: Option<Rect>) {
        self.limit = r.unwrap_or(self.bounds()).intersect(&self.bounds());
        self.clip = self.limit;
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    /// Restrict drawing to `r` (intersected with the canvas). Returns the previous clip.
    pub fn set_clip(&mut self, r: Rect) -> Rect {
        let old = self.clip;
        self.clip = r.intersect(&self.bounds()).intersect(&self.limit);
        old
    }

    pub fn clip(&self) -> Rect {
        self.clip
    }

    #[inline]
    pub fn put_a(&mut self, x: i32, y: i32, c: Color, a: u32) {
        if self.clip.contains(x, y) {
            let i = (y * self.w + x) as usize;
            self.buf[i] = blend(self.buf[i], c, a);
        }
    }

    /// Copy a region from another same-sized canvas.
    pub fn copy_rect_from(&mut self, src: &Canvas, r: Rect) {
        let r = r.intersect(&self.bounds()).intersect(&src.bounds());
        for y in r.y..r.bottom() {
            let s = (y * src.w + r.x) as usize;
            let d = (y * self.w + r.x) as usize;
            self.buf[d..d + r.w as usize].copy_from_slice(&src.buf[s..s + r.w as usize]);
        }
    }

    pub fn fill(&mut self, r: Rect, c: Color) {
        let r = r.intersect(&self.clip);
        for y in r.y..r.bottom() {
            let s = (y * self.w + r.x) as usize;
            self.buf[s..s + r.w as usize].fill(c);
        }
    }

    pub fn fill_a(&mut self, r: Rect, c: Color, a: u32) {
        if a >= 255 {
            return self.fill(r, c);
        }
        let r = r.intersect(&self.clip);
        for y in r.y..r.bottom() {
            let s = (y * self.w + r.x) as usize;
            for p in &mut self.buf[s..s + r.w as usize] {
                *p = blend(*p, c, a);
            }
        }
    }

    pub fn hline(&mut self, x: i32, y: i32, w: i32, c: Color) {
        self.fill(Rect::new(x, y, w, 1), c);
    }

    pub fn vline(&mut self, x: i32, y: i32, h: i32, c: Color) {
        self.fill(Rect::new(x, y, 1, h), c);
    }

    /// Anti-aliased line with the given width (fixed-point; only pixels near the segment).
    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, c: Color) {
        let (ax, ay, bx, by) = (fx(x0), fx(y0), fx(x1), fx(y1));
        let hw = fx(width) / 2;
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = (dx * dx + dy * dy).max(1);
        let len = isqrt(len2 as u64) as i64;
        let pad = hw + FX * 3 / 2;
        let clip = self.clip;
        if clip.is_empty() {
            return;
        }
        let plot = |me: &mut Self, x: i32, y: i32| {
            let px = x as i64 * FX + FX / 2;
            let py = y as i64 * FX + FX / 2;
            let t = ((px - ax) * dx + (py - ay) * dy).clamp(0, len2);
            let qx = ax + dx * t / len2 - px;
            let qy = ay + dy * t / len2 - py;
            let d = isqrt((qx * qx + qy * qy) as u64) as i64;
            let cv = cov(hw, d);
            if cv > 0 {
                me.put_a(x, y, c, (cv * 255 / FX) as u32);
            }
        };
        let floor = |v: i64| v.div_euclid(FX) as i32;
        if dx.abs() >= dy.abs() {
            let span = pad * len / dx.abs().max(1);
            let xa = floor(ax.min(bx) - pad).max(clip.x);
            let xb = (floor(ax.max(bx) + pad) + 1).min(clip.right() - 1);
            for x in xa..=xb {
                let px = x as i64 * FX + FX / 2;
                let yc = if dx != 0 { ay + dy * (px - ax).clamp(dx.min(0), dx.max(0)) / dx } else { ay };
                let ya = floor(yc - span).max(clip.y);
                let yb = (floor(yc + span) + 1).min(clip.bottom() - 1);
                for y in ya..=yb {
                    plot(self, x, y);
                }
            }
        } else {
            let span = pad * len / dy.abs().max(1);
            let ya = floor(ay.min(by) - pad).max(clip.y);
            let yb = (floor(ay.max(by) + pad) + 1).min(clip.bottom() - 1);
            for y in ya..=yb {
                let py = y as i64 * FX + FX / 2;
                let xc = ax + dx * (py - ay).clamp(dy.min(0), dy.max(0)) / dy;
                let xa = floor(xc - span).max(clip.x);
                let xb = (floor(xc + span) + 1).min(clip.right() - 1);
                for x in xa..=xb {
                    plot(self, x, y);
                }
            }
        }
    }

    /// Fill a rectangle whose top-right corner is rounded (used for the close button).
    pub fn fill_round_tr(&mut self, r: Rect, radius: i32, c: Color) {
        let rad = radius.min(r.w).min(r.h).max(0);
        if rad == 0 {
            return self.fill(r, c);
        }
        self.fill(Rect::new(r.x, r.y, r.w - rad, r.h), c);
        self.fill(Rect::new(r.right() - rad, r.y + rad, rad, r.h - rad), c);
        let m = corner_mask(rad, false);
        for y in 0..rad {
            for x in 0..rad {
                // mirror the top-left mask horizontally
                let a = m[(y * rad + (rad - 1 - x)) as usize] as u32;
                if a > 0 {
                    self.put_a(r.right() - rad + x, r.y + y, c, a);
                }
            }
        }
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, c: Color, a: u32) {
        let (cx, cy, rr) = (fx(cx), fx(cy), fx(r));
        let clip = self.clip;
        let x0 = ((cx - rr) / FX - 1).max(clip.x as i64) as i32;
        let x1 = ((cx + rr) / FX + 1).min(clip.right() as i64 - 1) as i32;
        let y0 = ((cy - rr) / FX - 1).max(clip.y as i64) as i32;
        let y1 = ((cy + rr) / FX + 1).min(clip.bottom() as i64 - 1) as i32;
        for y in y0..=y1 {
            let dy = y as i64 * FX + FX / 2 - cy;
            for x in x0..=x1 {
                let dx = x as i64 * FX + FX / 2 - cx;
                let cv = cov(rr, isqrt((dx * dx + dy * dy) as u64) as i64);
                if cv > 0 {
                    self.put_a(x, y, c, (cv * a as i64 / FX) as u32);
                }
            }
        }
    }

    pub fn ring(&mut self, cx: f32, cy: f32, r: f32, width: f32, c: Color) {
        let (cx, cy, rr, hw) = (fx(cx), fx(cy), fx(r), fx(width) / 2);
        let ext = rr + hw + FX;
        let clip = self.clip;
        let x0 = ((cx - ext) / FX).max(clip.x as i64) as i32;
        let x1 = ((cx + ext) / FX + 1).min(clip.right() as i64 - 1) as i32;
        let y0 = ((cy - ext) / FX).max(clip.y as i64) as i32;
        let y1 = ((cy + ext) / FX + 1).min(clip.bottom() as i64 - 1) as i32;
        for y in y0..=y1 {
            let dy = y as i64 * FX + FX / 2 - cy;
            for x in x0..=x1 {
                let dx = x as i64 * FX + FX / 2 - cx;
                let d = isqrt((dx * dx + dy * dy) as u64) as i64;
                let cv = cov(hw, (d - rr).abs());
                if cv > 0 {
                    self.put_a(x, y, c, (cv * 255 / FX) as u32);
                }
            }
        }
    }

    /// Blend a top-left-oriented corner mask into the four corners of `r`.
    fn corners_masked(&mut self, r: Rect, rad: i32, mask: &[u8], c: Color, a: u32) {
        for y in 0..rad {
            for x in 0..rad {
                let m = mask[(y * rad + x) as usize] as u32;
                if m == 0 {
                    continue;
                }
                let al = m * a / 255;
                self.put_a(r.x + x, r.y + y, c, al);
                self.put_a(r.right() - 1 - x, r.y + y, c, al);
                self.put_a(r.x + x, r.bottom() - 1 - y, c, al);
                self.put_a(r.right() - 1 - x, r.bottom() - 1 - y, c, al);
            }
        }
    }

    /// Filled rounded rectangle with anti-aliased corners and alpha.
    pub fn round_rect(&mut self, r: Rect, radius: i32, c: Color, a: u32) {
        let rad = radius.min(r.w / 2).min(r.h / 2).max(0);
        if rad == 0 {
            return self.fill_a(r, c, a);
        }
        self.fill_a(Rect::new(r.x, r.y + rad, r.w, r.h - 2 * rad), c, a);
        self.fill_a(Rect::new(r.x + rad, r.y, r.w - 2 * rad, rad), c, a);
        self.fill_a(Rect::new(r.x + rad, r.bottom() - rad, r.w - 2 * rad, rad), c, a);
        let m = corner_mask(rad, false);
        self.corners_masked(r, rad, &m, c, a);
    }

    /// 1px rounded outline.
    pub fn round_stroke(&mut self, r: Rect, radius: i32, c: Color, a: u32) {
        let rad = radius.min(r.w / 2).min(r.h / 2).max(0);
        self.fill_a(Rect::new(r.x + rad, r.y, r.w - 2 * rad, 1), c, a);
        self.fill_a(Rect::new(r.x + rad, r.bottom() - 1, r.w - 2 * rad, 1), c, a);
        self.fill_a(Rect::new(r.x, r.y + rad, 1, r.h - 2 * rad), c, a);
        self.fill_a(Rect::new(r.right() - 1, r.y + rad, 1, r.h - 2 * rad), c, a);
        if rad == 0 {
            return;
        }
        let m = corner_mask(rad, true);
        self.corners_masked(r, rad, &m, c, a);
    }

    /// Soft drop shadow outside `r`: straight edges use a 1-D falloff, corners a small radial one.
    pub fn shadow(&mut self, r: Rect, radius: i32, strength: u32) {
        const S: i32 = 14;
        let sr = r.offset(0, 4);
        let rad = radius.max(0).min(sr.w / 2).min(sr.h / 2);
        let alpha = |d: i64| -> u32 {
            // d in 1/256 px outside the shape
            if d <= 0 {
                return (strength * 45 / 100).min(255);
            }
            let t = (S as i64 * FX - d).max(0);
            (strength as i64 * t * t * 45 / (100 * (S as i64 * FX) * (S as i64 * FX))) as u32
        };
        let clip = self.clip;
        let px = |me: &mut Self, x: i32, y: i32, a: u32| {
            if a > 0 && clip.contains(x, y) && !r.contains(x, y) {
                let i = (y * me.w + x) as usize;
                me.buf[i] = blend(me.buf[i], 0, a);
            }
        };
        // edges
        for k in 0..S {
            let a = alpha(k as i64 * FX + FX / 2);
            for x in sr.x + rad..sr.right() - rad {
                px(self, x, sr.y - 1 - k, a);
                px(self, x, sr.bottom() + k, a);
            }
            for y in sr.y + rad..sr.bottom() - rad {
                px(self, sr.x - 1 - k, y, a);
                px(self, sr.right() + k, y, a);
            }
        }
        // corners
        let ext = rad + S;
        let cr = rad as i64 * FX;
        for j in 0..ext {
            for i in 0..ext {
                let dx = (ext - i) as i64 * FX - FX / 2;
                let dy = (ext - j) as i64 * FX - FX / 2;
                let d = isqrt((dx * dx + dy * dy) as u64) as i64 - cr;
                if d < 0 {
                    continue;
                }
                let a = alpha(d);
                let (lx, ty) = (sr.x + rad - ext + i, sr.y + rad - ext + j);
                let (rx, by) = (sr.right() - rad + ext - 1 - i, sr.bottom() - rad + ext - 1 - j);
                px(self, lx, ty, a);
                px(self, rx, ty, a);
                px(self, lx, by, a);
                px(self, rx, by, a);
            }
        }
    }

    pub fn text(&mut self, x: i32, y: i32, s: &str, c: Color, style: font::Style) -> i32 {
        font::draw(self, x, y, s, c, style)
    }
}


/// Compare `cur` against `prev` (what is on screen), update `prev`, and return the changed
/// regions as horizontal bands. Lets the compositor send only changed pixels to the display.
/// Like `diff_bands`, but only looks inside `region`.
pub fn diff_bands_in(cur: &Canvas, prev: &mut Canvas, region: Rect) -> Vec<Rect> {
    let region = region.intersect(&cur.bounds());
    let w = region.w as usize;
    let x0 = region.x as usize;
    let mut bands: Vec<Rect> = Vec::new();
    let mut open: Option<(i32, i32, i32, i32)> = None; // y0, y1, xmin, xmax
    if w == 0 {
        return bands;
    }
    for y in region.y..region.bottom() {
        let s = y as usize * cur.w as usize + x0;
        let a = &cur.buf[s..s + w];
        let b = &mut prev.buf[s..s + w];
        let first = a.iter().zip(b.iter()).position(|(p, q)| p != q);
        match first {
            Some(f) => {
                let l = w - 1 - a.iter().rev().zip(b.iter().rev()).position(|(p, q)| p != q).unwrap_or(0);
                b[f..=l].copy_from_slice(&a[f..=l]);
                let (f, l) = (f as i32 + region.x, l as i32 + region.x);
                open = Some(match open {
                    Some((y0, _, mn, mx)) if y - y0 < 64 => (y0, y, mn.min(f), mx.max(l)),
                    Some((y0, y1, mn, mx)) => {
                        bands.push(Rect::new(mn, y0, mx - mn + 1, y1 - y0 + 1));
                        (y, y, f, l)
                    }
                    None => (y, y, f, l),
                });
            }
            None => {
                if let Some((y0, y1, mn, mx)) = open.take() {
                    bands.push(Rect::new(mn, y0, mx - mn + 1, y1 - y0 + 1));
                }
            }
        }
    }
    if let Some((y0, y1, mn, mx)) = open {
        bands.push(Rect::new(mn, y0, mx - mn + 1, y1 - y0 + 1));
    }
    bands
}

/// Description of the firmware framebuffer, captured before ExitBootServices.
#[derive(Clone, Copy)]
pub struct FrameBuffer {
    pub ptr: *mut u32,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub bgr: bool,
}

unsafe impl Send for FrameBuffer {}
unsafe impl Sync for FrameBuffer {}

impl FrameBuffer {
    /// Copy a rectangle of a back buffer to the screen.
    pub fn present(&self, src: &Canvas, r: Rect) {
        let r = r.intersect(&src.bounds());
        for y in r.y..r.bottom() {
            let s = (y * src.w + r.x) as usize;
            let row = &src.buf[s..s + r.w as usize];
            let dst = unsafe { self.ptr.add(y as usize * self.stride + r.x as usize) };
            if self.bgr {
                unsafe { core::ptr::copy_nonoverlapping(row.as_ptr(), dst, row.len()) };
            } else {
                for (i, &p) in row.iter().enumerate() {
                    unsafe { dst.add(i).write_volatile(swap_rb(p)) };
                }
            }
        }
    }

    /// Draw a small canvas at a screen position (used for the mouse cursor).
    pub fn present_at(&self, src: &Canvas, dx: i32, dy: i32) {
        for sy in 0..src.h {
            for sx in 0..src.w {
                self.put(dx + sx, dy + sy, src.buf[(sy * src.w + sx) as usize]);
            }
        }
    }

    pub fn put(&self, x: i32, y: i32, c: Color) {
        if x < 0 || y < 0 || x as usize >= self.width || y as usize >= self.height {
            return;
        }
        let v = if self.bgr { c } else { swap_rb(c) };
        unsafe { self.ptr.add(y as usize * self.stride + x as usize).write_volatile(v) };
    }
}

fn swap_rb(p: u32) -> u32 {
    ((p & 0xFF) << 16) | (p & 0xFF00) | ((p >> 16) & 0xFF)
}
