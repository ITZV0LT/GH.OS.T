//! Notification center + calendar (opened from the clock, like Windows).

use super::theme::Theme;
use super::{Desktop, local_time, widgets};
use crate::apps::Level;
use crate::drivers::rtc;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::Rect;
use crate::settings;
use alloc::format;
use alloc::string::String;

pub const T_CENTER: u32 = 41;
pub const T_CAL_PREV: u32 = 46;
pub const T_CAL_NEXT: u32 = 47;
pub const T_CLEAR: u32 = 48;
pub const T_DND: u32 = 49;
pub const T_CAL_TODAY: u32 = 50;
pub const T_NOTE_X: u32 = 2000;

pub struct HistoryItem {
    pub title: String,
    pub body: String,
    pub level: Level,
    pub ms: u64,
}

fn ago(ms: u64) -> String {
    let s = (crate::time::uptime_ms().saturating_sub(ms)) / 1000;
    match s {
        0..=59 => "now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        _ => {
            let t = rtc::at(ms, crate::tz::display_offset());
            format!("{:02}:{:02}", t.hour, t.minute)
        }
    }
}

impl Desktop {
    /// Returns true if the click was handled by the center.
    pub(super) fn center_click(&mut self, tag: u32) -> bool {
        match tag {
            T_CENTER => {}
            T_CAL_PREV => self.cal_offset -= 1,
            T_CAL_NEXT => self.cal_offset += 1,
            T_CAL_TODAY => self.cal_offset = 0,
            T_CLEAR => self.history.clear(),
            T_DND => {
                settings::set("notif_dnd", !settings::on("notif_dnd") as i32);
                super::save_settings(&mut self.sys);
            }
            t if t >= T_NOTE_X && t < T_NOTE_X + 100 => {
                let i = (t - T_NOTE_X) as usize;
                if i < self.history.len() {
                    self.history.remove(i);
                }
            }
            _ => return false,
        }
        self.dirty = true;
        true
    }

    pub(super) fn draw_center(&mut self, th: &Theme) {
        let w = 380;
        let x = self.w - w - 10;
        let bottom = self.h - self.taskbar_h() - 10;
        // ---- calendar card (bottom)
        let cal_h = 372;
        let cal = Rect::new(x, bottom - cal_h, w, cal_h);
        widgets::panel(&mut self.back, th, cal);
        self.hits.add(cal, T_CENTER);
        let now = local_time();
        let (mut year, mut month) = (now.year, now.month as i64 + self.cal_offset as i64);
        year += (month - 1).div_euclid(12);
        month = (month - 1).rem_euclid(12) + 1;
        let title = format!("{} {}", ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"][(month - 1) as usize], year);
        let tr = Rect::new(cal.x + 16, cal.y + 12, 220, 30);
        self.hits.add(tr, T_CAL_TODAY);
        font::draw(&mut self.back, tr.x + 4, tr.y + 5, &title, if self.hover == Some(T_CAL_TODAY) { th.accent } else { th.text }, Style::Bold);
        for (k, tag) in [(0, T_CAL_PREV), (1, T_CAL_NEXT)] {
            let b = Rect::new(cal.right() - 84 + k * 38, cal.y + 10, 34, 34);
            self.hits.add(b, tag);
            if self.hover == Some(tag) {
                self.back.round_rect(b, 6, th.hover, 255);
            }
            // chevron up (previous month) or down (next month)
            let (cx, cy) = ((b.x + 17) as f32, (b.y + 17) as f32);
            let d = if k == 1 { 1.0 } else { -1.0 };
            self.back.line(cx - 5.0, cy - 2.5 * d, cx, cy + 2.5 * d, 1.6, th.text);
            self.back.line(cx, cy + 2.5 * d, cx + 5.0, cy - 2.5 * d, 1.6, th.text);
        }
        let gy = cal.y + 56;
        let cw = (w - 32) / 7;
        for (i, d) in ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"].iter().enumerate() {
            font::draw_center(&mut self.back, cal.x + 16 + i as i32 * cw, cw, gy, d, th.dim, Style::Small);
        }
        let first = rtc::days_from_civil(year, month, 1);
        let start_wd = (first + 4).rem_euclid(7) as i32;
        let next = if month == 12 { rtc::days_from_civil(year + 1, 1, 1) } else { rtc::days_from_civil(year, month + 1, 1) };
        for d in 0..(next - first) as i32 {
            let cell = start_wd + d;
            let cx = cal.x + 16 + (cell % 7) * cw;
            let cy = gy + 28 + (cell / 7) * 44;
            let today = self.cal_offset == 0 && d + 1 == now.day as i32;
            if today {
                self.back.circle((cx + cw / 2) as f32, (cy + 9) as f32, 17.0, th.accent, 255);
            }
            font::draw_center(&mut self.back, cx, cw, cy + 1, &format!("{}", d + 1), if today { th.on_accent } else { th.text }, Style::Body);
        }
        // ---- notifications card (above)
        let top_limit = 10;
        let avail = cal.y - 10 - top_limit;
        let n_h = (62 + self.history.len() as i32 * 78).min(avail).max(110);
        let nr = Rect::new(x, cal.y - 10 - n_h, w, n_h);
        widgets::panel(&mut self.back, th, nr);
        self.hits.add(nr, T_CENTER);
        font::draw(&mut self.back, nr.x + 20, nr.y + 16, "Notifications", th.text, Style::Bold);
        let dnd = settings::on("notif_dnd");
        let db = Rect::new(nr.right() - 196, nr.y + 10, 92, 30);
        self.hits.add(db, T_DND);
        widgets::button(&mut self.back, th, db, if dnd { "DND on" } else { "Focus" }, dnd, self.hover == Some(T_DND));
        let cb = Rect::new(nr.right() - 96, nr.y + 10, 80, 30);
        if !self.history.is_empty() {
            self.hits.add(cb, T_CLEAR);
            widgets::button(&mut self.back, th, cb, "Clear all", false, self.hover == Some(T_CLEAR));
        }
        let mut y = nr.y + 54;
        if self.history.is_empty() {
            font::draw_center(&mut self.back, nr.x, nr.w, y + 12, "No new notifications", th.faint, Style::Body);
        }
        for (i, h) in self.history.iter().enumerate() {
            if y + 70 > nr.bottom() - 6 {
                break;
            }
            let card = Rect::new(nr.x + 12, y, nr.w - 24, 70);
            self.back.round_rect(card, 8, th.surface2, 255);
            let color = match h.level {
                Level::Info => th.accent,
                Level::Success => th.ok,
                Level::Warning => th.warn,
                Level::Danger => th.bad,
            };
            let icon = match h.level {
                Level::Danger | Level::Warning => Icon::Shield,
                Level::Success => Icon::Info,
                Level::Info => Icon::Bell,
            };
            icons::draw(&mut self.back, icon, Rect::new(card.x + 12, card.y + 12, 20, 20), color);
            font::draw_fit(&mut self.back, card.x + 42, card.y + 10, &h.title, th.text, Style::Bold, card.w - 130);
            let t = ago(h.ms);
            let tw = font::width(&t, Style::Small);
            font::draw(&mut self.back, card.right() - tw - 40, card.y + 11, &t, th.faint, Style::Small);
            let lines = font::wrap(&h.body, card.w - 56, Style::Small);
            for (j, l) in lines.iter().take(2).enumerate() {
                // more than fits: end the second line with an ellipsis
                let l = if j == 1 && lines.len() > 2 { alloc::format!("{l} ...") } else { l.clone() };
                font::draw_fit(&mut self.back, card.x + 42, card.y + 32 + j as i32 * 17, &l, th.dim, Style::Small, card.w - 56);
            }
            let xb = Rect::new(card.right() - 32, card.y + 6, 26, 26);
            let tag = T_NOTE_X + i as u32;
            self.hits.add(xb, tag);
            if self.hover == Some(tag) {
                self.back.round_rect(xb, 5, th.hover, 255);
            }
            let (cx, cy) = ((xb.x + 13) as f32, (xb.y + 13) as f32);
            self.back.line(cx - 4.0, cy - 4.0, cx + 4.0, cy + 4.0, 1.2, th.dim);
            self.back.line(cx + 4.0, cy - 4.0, cx - 4.0, cy + 4.0, 1.2, th.dim);
            y += 78;
        }
    }
}
