//! Animations: windows zoom out of the icon you launched them from and back into the taskbar
//! when minimized; closing fades and shrinks; menus, Home and flyouts fade and slide in.
//! Integer math only (the kernel has no hardware floating point). "Reduce motion" turns it off.

use super::Desktop;
use super::theme::Theme;
use crate::gfx::{Canvas, Rect, blend};
use crate::settings;
use alloc::vec::Vec;

pub const WINDOW_MS: u64 = 160;
pub const POPUP_MS: u64 = 130;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Stay open (open / restore).
    Show,
    /// Becomes minimized when done.
    Minimize,
    /// Window is removed when done.
    Remove,
}

#[derive(Clone, Copy)]
pub struct WinAnim {
    pub start: u64,
    pub from: Rect,
    pub to: Rect,
    /// true: fades in (open/restore); false: fades out (minimize/close)
    pub fade_in: bool,
    pub end: End,
}

/// Duration in ms, stretched 10x by the "slow-motion animations" developer setting.
pub fn dur(ms: u64) -> u64 {
    if settings::on("dev_slow_anim") { ms * 10 } else { ms }
}

pub fn enabled() -> bool {
    !settings::on("reduce_motion")
}

/// Progress 0..=1024 with an ease-out cubic curve.
pub fn eased(start: u64, d: u64) -> i64 {
    let d = dur(d);
    let t = ((crate::time::uptime_ms().saturating_sub(start)) * 1024 / d.max(1)).min(1024) as i64;
    let inv = 1024 - t;
    1024 - inv * inv * inv / (1024 * 1024)
}

pub fn done(start: u64, d: u64) -> bool {
    crate::time::uptime_ms().saturating_sub(start) >= dur(d)
}

fn lerp(a: i32, b: i32, e: i64) -> i32 {
    a + ((b - a) as i64 * e / 1024) as i32
}

pub fn lerp_rect(a: Rect, b: Rect, e: i64) -> Rect {
    Rect::new(lerp(a.x, b.x, e), lerp(a.y, b.y, e), lerp(a.w, b.w, e).max(1), lerp(a.h, b.h, e).max(1))
}

/// A slightly smaller rectangle with the same center (where closing windows shrink to).
pub fn shrink(r: Rect, permille: i32) -> Rect {
    let w = r.w * permille / 1000;
    let h = r.h * permille / 1000;
    Rect::new(r.x + (r.w - w) / 2, r.y + (r.h - h) / 2, w, h)
}

pub fn copy_region(cv: &Canvas, r: Rect) -> Vec<u32> {
    let mut v = Vec::with_capacity((r.w * r.h).max(0) as usize);
    for y in r.y..r.bottom() {
        let s = (y * cv.w + r.x) as usize;
        v.extend_from_slice(&cv.buf[s..s + r.w as usize]);
    }
    v
}

pub fn paste_region(cv: &mut Canvas, r: Rect, px: &[u32]) {
    for (k, y) in (r.y..r.bottom()).enumerate() {
        let s = (y * cv.w + r.x) as usize;
        cv.buf[s..s + r.w as usize].copy_from_slice(&px[k * r.w as usize..(k + 1) * r.w as usize]);
    }
}

/// Draw `src` (sw x sh) scaled into `dst` with uniform alpha (nearest neighbour, 16.16 fixed point).
pub fn blit_scaled(cv: &mut Canvas, src: &[u32], sw: i32, sh: i32, dst: Rect, alpha: u32) {
    if dst.w <= 0 || dst.h <= 0 || sw <= 0 || sh <= 0 || alpha == 0 {
        return;
    }
    let vis = dst.intersect(&cv.clip());
    let sx_step = ((sw as i64) << 16) / dst.w as i64;
    let sy_step = ((sh as i64) << 16) / dst.h as i64;
    for y in vis.y..vis.bottom() {
        let sy = (((y - dst.y) as i64 * sy_step) >> 16).min(sh as i64 - 1) as usize;
        let row = sy * sw as usize;
        let d = (y * cv.w) as usize;
        for x in vis.x..vis.right() {
            let sx = (((x - dst.x) as i64 * sx_step) >> 16).min(sw as i64 - 1) as usize;
            let p = src[row + sx];
            let i = d + x as usize;
            cv.buf[i] = blend(cv.buf[i], p, alpha);
        }
    }
}

impl Desktop {
    pub(super) fn animating(&self) -> bool {
        self.windows.iter().any(|w| w.anim.is_some())
            || [self.home_t, self.flyout_t, self.menu_t].iter().any(|&t| t != 0 && !done(t, POPUP_MS))
    }

    /// Start a window animation (no-op with reduce motion, except that the end state applies).
    pub(super) fn start_win_anim(&mut self, i: usize, from: Rect, to: Rect, fade_in: bool, end: End) {
        if !enabled() {
            match end {
                End::Show => {}
                End::Minimize => self.windows[i].minimized = true,
                End::Remove => self.close_now(i),
            }
            return;
        }
        self.windows[i].anim = Some(WinAnim { start: crate::time::uptime_ms(), from, to, fade_in, end });
        self.dirty = true;
    }

    /// Apply the end state of finished window animations.
    pub(super) fn finish_anims(&mut self) {
        let mut i = 0;
        while i < self.windows.len() {
            if let Some(a) = self.windows[i].anim {
                if done(a.start, WINDOW_MS) {
                    self.windows[i].anim = None;
                    self.dirty = true;
                    match a.end {
                        End::Show => {}
                        End::Minimize => self.windows[i].minimized = true,
                        End::Remove => {
                            self.close_now(i);
                            continue;
                        }
                    }
                }
            }
            i += 1;
        }
    }

    /// Where an app's taskbar button is (target for minimize, source for restore).
    pub(super) fn taskbar_icon_rect(&self, app: crate::apps::AppId) -> Rect {
        let k = self.taskbar_apps().iter().position(|&a| a == app).unwrap_or(0) as u32;
        self.hits.rect_of(super::T_TASK + k).unwrap_or(Rect::new(self.w / 2 - 20, self.h - self.taskbar_h(), 40, 40))
    }

    /// Draw window `i` mid-animation: render it once at full size, capture it, then blit the
    /// capture scaled and faded at the interpolated position.
    pub(super) fn draw_window_animated(&mut self, i: usize, focused: bool, th: &Theme) {
        let Some(a) = self.windows[i].anim else { return };
        let e = eased(a.start, WINDOW_MS);
        let full = self.windows[i].rect.intersect(&self.back.bounds());
        if full.is_empty() {
            return;
        }
        let bg = copy_region(&self.back, full);
        self.anim_draw = true;
        self.draw_window(i, focused, th);
        self.anim_draw = false;
        let fg = copy_region(&self.back, full);
        paste_region(&mut self.back, full, &bg);
        // `from`/`to` describe the whole window; map to the visible part we captured.
        let cur = lerp_rect(a.from, a.to, e);
        let alpha = if a.fade_in { (e * 255 / 1024) as u32 } else { ((1024 - e) * 255 / 1024) as u32 };
        blit_scaled(&mut self.back, &fg, full.w, full.h, cur, alpha.max(1));
    }

    /// Draw a popup layer with a fade + slide while it's opening.
    pub(super) fn fade_layer(&mut self, region: Rect, start: u64, slide: i32, draw: impl FnOnce(&mut Self)) {
        let region = region.intersect(&self.back.bounds()).intersect(&self.back.clip());
        if start == 0 || done(start, POPUP_MS) || !enabled() || region.is_empty() {
            return draw(self);
        }
        let e = eased(start, POPUP_MS);
        let off = (slide as i64 * (1024 - e) / 1024) as i32;
        let alpha = (e * 255 / 1024) as u32;
        let bg = copy_region(&self.back, region);
        draw(self);
        let fg = copy_region(&self.back, region);
        let w = region.w as usize;
        for (k, y) in (region.y..region.bottom()).enumerate() {
            let sy = k as i32 - off;
            let d = (y * self.back.w + region.x) as usize;
            for x in 0..w {
                let under = bg[k * w + x];
                let over = if sy >= 0 && sy < region.h {
                    let j = sy as usize * w + x;
                    if fg[j] != bg[j] { fg[j] } else { under }
                } else {
                    under
                };
                self.back.buf[d + x] = blend(under, over, alpha);
            }
        }
    }
}
