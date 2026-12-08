//! Procedural wallpapers. Image wallpapers (PNG/JPEG/BMP) plug in once the image decoders land.

use super::{Canvas, Color, Rect, blend, lerp};
use alloc::vec::Vec;

pub const NAMES: &[&str] = &["Spectral", "Aurora", "Nebula", "Horizon Grid", "Midnight", "Solid", "Custom image"];

/// Small deterministic PRNG so wallpapers look the same on every boot.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32
    }
    fn f(&mut self) -> f32 {
        (self.next() % 10_000) as f32 / 10_000.0
    }
}

/// A soft round light: strength / (1 + 1.6 d^2 / r^2), squared. Integer math per pixel (the
/// kernel emulates floating point in software, so a float per pixel made wallpapers slow).
fn glow(cv: &mut Canvas, cx: f32, cy: f32, radius: f32, c: Color, strength: f32) {
    let (cx, cy) = (cx as i64, cy as i64);
    let r2 = ((radius * radius) as i64).max(1) * 10;
    let s = (strength * 256.0) as i64;
    let reach = (radius * 2.5) as i64;
    let x0 = (cx - reach).max(0) as i32;
    let x1 = (cx + reach).min(cv.w as i64) as i32;
    let y0 = (cy - reach).max(0) as i32;
    let y1 = (cy + reach).min(cv.h as i64) as i32;
    for y in y0..y1 {
        let dy = y as i64 - cy;
        let row = (y * cv.w) as usize;
        for x in x0..x1 {
            let dx = x as i64 - cx;
            // f in 8.8 fixed point, then f^2
            let f = s * r2 / (r2 + (dx * dx + dy * dy) * 16);
            let a = (f * f >> 8).min(256);
            if a > 1 {
                let i = row + x as usize;
                cv.buf[i] = blend(cv.buf[i], c, (a * 255 >> 8) as u32);
            }
        }
    }
}

/// Where the title sits: (x, y, w, h) of its padded mask, and the padding.
fn title_box(cv: &Canvas) -> (Rect, i32) {
    let f = super::font::Style::Display;
    let pad = 72;
    let (w, h) = (super::font::width(TITLE, f) + pad * 2, f.line_height() + pad * 2);
    (Rect::new((cv.w - w) / 2, (cv.h - h) / 2 - cv.h / 12, w, h), pad)
}

const TITLE: &str = "GH.OS.T";

/// The name in big letters: a wide soft haze, a tighter halo, then the letters with a light
/// top-to-bottom gradient.
fn title(cv: &mut Canvas, accent: Color) {
    let f = super::font::Style::Display;
    let (b, pad) = title_box(cv);
    let mut m = Canvas::new(b.w, b.h);
    super::font::draw(&mut m, pad, pad, TITLE, 0xFFFFFF, f);
    let mask: Vec<u8> = m.buf.iter().map(|p| ((p >> 8) & 0xFF) as u8).collect();
    let put = |cv: &mut Canvas, x: i32, y: i32, c: Color, a: u32| {
        let (px, py) = (b.x + x, b.y + y);
        if a > 0 && px >= 0 && py >= 0 && px < cv.w && py < cv.h {
            let i = (py * cv.w + px) as usize;
            cv.buf[i] = blend(cv.buf[i], c, a);
        }
    };
    for (radius, strength, color) in [(34, 120u32, accent), (10, 140, blend(accent, 0xFFFFFF, 70))] {
        let g = blur(&mask, b.w, b.h, radius);
        for y in 0..b.h {
            for x in 0..b.w {
                put(cv, x, y, color, g[(y * b.w + x) as usize] as u32 * strength / 255);
            }
        }
    }
    let lh = f.line_height().max(1);
    let (top, bottom) = (0xF6FBFF, blend(0xE8F2FF, accent, 110));
    for y in 0..b.h {
        let c = blend(top, bottom, ((y - pad).clamp(0, lh) * 255 / lh) as u32);
        for x in 0..b.w {
            put(cv, x, y, c, mask[(y * b.w + x) as usize] as u32);
        }
    }
}

/// Three box blurs in each direction, close to a gaussian blur (integer only).
fn blur(src: &[u8], w: i32, h: i32, radius: i32) -> Vec<u8> {
    let mut a: Vec<u32> = src.iter().map(|&v| v as u32).collect();
    let mut b = alloc::vec![0u32; a.len()];
    let r = (radius / 2).max(1);
    for _ in 0..3 {
        box_pass(&a, &mut b, w, h, r, true);
        box_pass(&b, &mut a, w, h, r, false);
    }
    a.into_iter().map(|v| v.min(255) as u8).collect()
}

/// Running-sum box filter along rows (`horizontal`) or columns.
fn box_pass(src: &[u32], dst: &mut [u32], w: i32, h: i32, r: i32, horizontal: bool) {
    let (len, lines) = if horizontal { (w, h) } else { (h, w) };
    let at = |line: i32, k: i32| if horizontal { (line * w + k) as usize } else { (k * w + line) as usize };
    let n = (2 * r + 1) as u32;
    for line in 0..lines {
        let mut sum: u32 = (0..=r.min(len - 1)).map(|k| src[at(line, k)]).sum();
        for k in 0..len {
            dst[at(line, k)] = sum / n;
            if k - r >= 0 {
                sum -= src[at(line, k - r)];
            }
            if k + r + 1 < len {
                sum += src[at(line, k + r + 1)];
            }
        }
    }
}

fn stars(cv: &mut Canvas, n: usize, seed: u64, c: Color) {
    let mut rng = Rng(seed);
    for _ in 0..n {
        let x = (rng.next() % cv.w as u32) as i32;
        let y = (rng.next() % cv.h as u32) as i32;
        let a = 40 + rng.next() % 160;
        cv.put_a(x, y, c, a);
        if rng.next() % 9 == 0 {
            cv.put_a(x + 1, y, c, a / 3);
            cv.put_a(x - 1, y, c, a / 3);
            cv.put_a(x, y + 1, c, a / 3);
            cv.put_a(x, y - 1, c, a / 3);
        }
    }
}

fn vgrad(cv: &mut Canvas, top: Color, bottom: Color) {
    let h = cv.h.max(1) as f32;
    for y in 0..cv.h {
        let c = lerp(top, bottom, y as f32 / h);
        let s = (y * cv.w) as usize;
        cv.buf[s..s + cv.w as usize].fill(c);
    }
}

/// The Spectral background without the GH.OS.T title (the lock screen's background).
pub fn render_plain_spectral(cv: &mut Canvas, accent: Color) {
    spectral(cv, accent, false);
}

/// Render wallpaper `index` (see NAMES) using the given accent.
pub fn render(cv: &mut Canvas, index: usize, accent: Color) {
    let (w, h) = (cv.w as f32, cv.h as f32);
    match index {
        1 => {
            // Aurora: flowing bands. The band curves are computed once per column (the kernel
            // emulates floating point in software); the per-pixel work is integer only.
            vgrad(cv, 0x050812, 0x02040A);
            let t1 = (0.09 * h) as i32;
            let t2 = (0.07 * h) as i32;
            for x in 0..cv.w {
                let fx = x as f32 / w;
                let b1 = ((libm::sinf(fx * 6.0 + libm::sinf(fx * 2.3) * 2.0) * 0.12 + 0.38) * h) as i32;
                let b2 = ((libm::sinf(fx * 4.0 + 1.7) * 0.1 + 0.5) * h) as i32;
                for (band, t, color, max) in [(b1, t1, accent, 150), (b2, t2, 0x8A5CFF, 90)] {
                    let y0 = (band - t).max(0);
                    let y1 = (band + t).min(cv.h);
                    for y in y0..y1 {
                        let d = (y - band).abs();
                        let a = ((t - d) * max / t.max(1)) as u32;
                        let i = (y * cv.w + x) as usize;
                        cv.buf[i] = blend(cv.buf[i], color, a);
                    }
                }
            }
            stars(cv, 900, 7, 0xFFFFFF);
        }
        2 => {
            // Nebula
            vgrad(cv, 0x07060F, 0x030308);
            glow(cv, w * 0.3, h * 0.4, w * 0.16, 0x7A3CFF, 0.75);
            glow(cv, w * 0.62, h * 0.55, w * 0.18, accent, 0.7);
            glow(cv, w * 0.8, h * 0.25, w * 0.09, 0xFF4D9A, 0.5);
            stars(cv, 1600, 99, 0xFFFFFF);
        }
        3 => {
            // Horizon grid
            vgrad(cv, 0x04060C, 0x0B1220);
            let horizon = h * 0.58;
            glow(cv, w * 0.5, horizon, w * 0.25, accent, 0.65);
            for y in horizon as i32..cv.h {
                let t = (y as f32 - horizon) / (h - horizon);
                let s = (y * cv.w) as usize;
                for p in &mut cv.buf[s..s + cv.w as usize] {
                    *p = blend(*p, 0x02030A, (t * 160.0) as u32);
                }
            }
            // horizontal lines get denser toward the horizon
            let mut k = 1.0f32;
            while k < 40.0 {
                let y = horizon + (h - horizon) / k;
                let a = (90.0 / k.sqrt_approx()) as u32 + 20;
                cv.fill_a(super::Rect::new(0, y as i32, cv.w, 1), accent, a.min(160));
                k *= 1.35;
            }
            for i in -24..=24 {
                let xb = w * 0.5 + i as f32 * w * 0.06;
                cv.line(w * 0.5 + i as f32 * w * 0.004, horizon, xb, h, 1.0, blend(0x02030A, accent, 120));
            }
            stars(cv, 500, 3, 0xFFFFFF);
        }
        4 => {
            vgrad(cv, 0x060810, 0x020306);
            glow(cv, w * 0.85, h * 0.15, w * 0.12, accent, 0.3);
            stars(cv, 400, 11, 0xCFEFFF);
        }
        5 => {
            vgrad(cv, blend(0x07090D, accent, 22), blend(0x07090D, accent, 8));
        }
        _ => spectral(cv, accent, true),
    }
}

/// Spectral (default): deep blue-black, cyan/violet glows, star dust, light streaks and (on the
/// desktop) the name in big letters.
fn spectral(cv: &mut Canvas, accent: Color, with_title: bool) {
    let (w, h) = (cv.w as f32, cv.h as f32);
    {
        {
            vgrad(cv, 0x081019, 0x03050A);
            glow(cv, w * 0.18, h * 0.22, w * 0.2, accent, 0.55);
            glow(cv, w * 0.82, h * 0.78, w * 0.22, 0x5B3CFF, 0.45);
            glow(cv, w * 0.6, h * 0.35, w * 0.1, accent, 0.3);
            stars(cv, 1100, 42, 0xDFF6FF);
            // faint diagonal light streaks, kept clear of the title
            let (tb, _) = title_box(cv);
            let mut rng = Rng(5);
            let mut drawn = 0;
            for _ in 0..40 {
                if drawn == 6 {
                    break;
                }
                let x0 = rng.f() * w;
                let y0 = rng.f() * h * 0.6;
                let len = 120.0 + rng.f() * 260.0;
                let r = Rect::new(x0 as i32, y0 as i32, len as i32, (len * 0.35) as i32 + 1);
                if !r.intersect(&tb).is_empty() {
                    continue;
                }
                cv.line(x0, y0, x0 + len, y0 + len * 0.35, 1.0, blend(0x081019, accent, 70));
                drawn += 1;
            }
            if with_title {
                title(cv, accent);
            }
        }
    }
}

trait SqrtApprox {
    fn sqrt_approx(self) -> f32;
}
impl SqrtApprox for f32 {
    fn sqrt_approx(self) -> f32 {
        libm::sqrtf(self)
    }
}
