//! Lock screen: shown at startup (and from Home > Power > Lock) when the account has a password.
//! Deliberately bare: the Spectral background (without the desktop's title), the ghost, the
//! account name and the password box.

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
        let (w, h) = (cv.w, cv.h);
        let cx = (w / 2) as f32;
        let cy = (h / 2 - 70) as f32;
        cv.circle(cx, cy, 56.0, th.accent_soft(), 255);
        cv.ring(cx, cy, 56.0, 2.0, th.accent);
        icons::draw(cv, Icon::Ghost, Rect::new(w / 2 - 32, h / 2 - 102, 64, 64), th.accent);
        font::draw_center(cv, 0, w, h / 2 + 2, name, th.text, Style::Title);
        let field = Rect::new(w / 2 - 170, h / 2 + 44, 340, 42);
        let dots: String = "\u{2022}".repeat(self.input.chars().count());
        // a wrong password shows up inside the box, nothing else is written on the screen
        let placeholder = if self.wrong > 0 { "Wrong password" } else { "Password" };
        crate::ui::widgets::text_field(cv, th, field, &dots, placeholder, true, blink);
        if self.wrong > 0 && self.input.is_empty() {
            cv.round_stroke(field, th.radius.min(8), th.bad, 255);
        }
    }
}
