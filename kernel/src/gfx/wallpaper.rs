//! Procedural wallpapers. Image wallpapers (PNG/JPEG/BMP) plug in once the image decoders land.

use super::{Canvas, Color, blend, lerp};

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

fn glow(cv: &mut Canvas, cx: f32, cy: f32, radius: f32, c: Color, strength: f32) {
    let r2 = radius * radius;
    let x0 = ((cx - radius * 2.5) as i32).max(0);
    let x1 = ((cx + radius * 2.5) as i32).min(cv.w);
    let y0 = ((cy - radius * 2.5) as i32).max(0);
    let y1 = ((cy + radius * 2.5) as i32).min(cv.h);
    for y in y0..y1 {
        let dy = y as f32 - cy;
        for x in x0..x1 {
            let dx = x as f32 - cx;
            let f = strength / (1.0 + (dx * dx + dy * dy) / r2 * 1.6);
            let f = f * f;
            if f > 0.004 {
                let i = (y * cv.w + x) as usize;
                cv.buf[i] = blend(cv.buf[i], c, (f.min(1.0) * 255.0) as u32);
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

/// Render wallpaper `index` (see NAMES) using the given accent.
pub fn render(cv: &mut Canvas, index: usize, accent: Color) {
    let (w, h) = (cv.w as f32, cv.h as f32);
    match index {
        1 => {
            // Aurora: flowing bands
            vgrad(cv, 0x050812, 0x02040A);
            for y in 0..cv.h {
                let fy = y as f32 / h;
                for x in 0..cv.w {
                    let fx = x as f32 / w;
                    let band = libm::sinf(fx * 6.0 + libm::sinf(fx * 2.3) * 2.0) * 0.12 + 0.38;
                    let d = (fy - band).abs();
                    let band2 = libm::sinf(fx * 4.0 + 1.7) * 0.1 + 0.5;
                    let d2 = (fy - band2).abs();
                    let i = (y * cv.w + x) as usize;
                    let a = ((0.09 - d).max(0.0) / 0.09 * 150.0) as u32;
                    let a2 = ((0.07 - d2).max(0.0) / 0.07 * 90.0) as u32;
                    let mut p = cv.buf[i];
                    if a > 0 {
                        p = blend(p, accent, a);
                    }
                    if a2 > 0 {
                        p = blend(p, 0x8A5CFF, a2);
                    }
                    cv.buf[i] = p;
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
        _ => {
            // Spectral (default): deep blue-black, cyan/violet glows, star dust, ghost haze
            vgrad(cv, 0x081019, 0x03050A);
            glow(cv, w * 0.18, h * 0.22, w * 0.2, accent, 0.55);
            glow(cv, w * 0.82, h * 0.78, w * 0.22, 0x5B3CFF, 0.45);
            glow(cv, w * 0.6, h * 0.35, w * 0.1, accent, 0.3);
            stars(cv, 1100, 42, 0xDFF6FF);
            // faint diagonal light streaks
            let mut rng = Rng(5);
            for _ in 0..6 {
                let x0 = rng.f() * w;
                let y0 = rng.f() * h * 0.6;
                let len = 120.0 + rng.f() * 260.0;
                cv.line(x0, y0, x0 + len, y0 + len * 0.35, 1.0, blend(0x081019, accent, 70));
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
