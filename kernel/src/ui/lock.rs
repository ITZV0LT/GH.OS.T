//! Lock screen: shown at startup (and from Home > Power > Lock) when the account has a password.

use super::theme::Theme;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::input::{Key, KeyEvent};
use alloc::string::String;

pub struct Lock {
    conf: String,
    input: String,
    wrong: u32,
}

impl Lock {
    pub fn new(conf: String) -> Self {
        Lock { conf, input: String::new(), wrong: 0 }
    }

    /// Returns true when the password was accepted.
    pub fn key(&mut self, k: KeyEvent) -> bool {
        match k.key {
            Key::Enter => {
                if crate::install::verify(&self.conf, &self.input) {
                    crate::klog!("lock: unlocked");
                    return true;
                }
                self.wrong += 1;
                self.input.clear();
                crate::klog!("lock: wrong password");
            }
            Key::Escape => self.input.clear(),
            key => {
                crate::ui::widgets::edit_line(&mut self.input, key);
            }
        }
        false
    }

    pub fn draw(&self, cv: &mut Canvas, th: &Theme, name: &str, blink: bool) {
        let full = cv.bounds();
        cv.fill_a(full, 0x000000, 120);
        let (w, h) = (cv.w, cv.h);
        let t = crate::ui::local_time();
        let clock = alloc::format!("{:02}:{:02}", t.hour, t.minute);
        // Big clock, drawn with the largest font scaled by repetition for weight.
        font::draw_center(cv, 0, w, h / 2 - 250, &clock, th.text, Style::Huge);
        font::draw_center(cv, 0, w, h / 2 - 200, &crate::ui::format_date(&t), th.dim, Style::Body);
        let cx = (w / 2) as f32;
        let cy = (h / 2 - 70) as f32;
        cv.circle(cx, cy, 56.0, th.accent_soft(), 255);
        cv.ring(cx, cy, 56.0, 2.0, th.accent);
        icons::draw(cv, Icon::Ghost, Rect::new(w / 2 - 32, h / 2 - 102, 64, 64), th.accent);
        font::draw_center(cv, 0, w, h / 2 + 2, name, th.text, Style::Title);
        let field = Rect::new(w / 2 - 170, h / 2 + 44, 340, 42);
        let dots: String = "*".repeat(self.input.chars().count());
        crate::ui::widgets::text_field(cv, th, field, &dots, "Password", true, blink);
        let hint = if self.wrong > 0 { "That password isn't right. Try again." } else { "Type your password and press Enter" };
        font::draw_center(cv, 0, w, field.bottom() + 16, hint, if self.wrong > 0 { th.bad } else { th.faint }, Style::Body);
    }
}
