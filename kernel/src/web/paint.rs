//! Painting a laid-out page: runs of text, boxes, pictures and form controls.

use super::layout::{FOR, FieldKind, ImageSlot, Item, Page};
use crate::gfx::font::{self, Style};
use crate::gfx::{Canvas, Rect};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

/// Pictures scaled to the size they're shown at: (image, width, height) -> pixels.
pub type Scaled = BTreeMap<(usize, i32, i32), Vec<u32>>;

/// What changes about a page while it's open.
pub struct Look<'a> {
    pub scroll: i32,
    /// The form field being typed in.
    pub focus: Option<usize>,
    /// Its caret, and the selected characters.
    pub caret: usize,
    pub sel: (usize, usize),
    /// Edited values and ticks of form fields, by field.
    pub values: &'a BTreeMap<usize, String>,
    pub checks: &'a BTreeMap<usize, bool>,
    pub scaled: &'a mut Scaled,
}

/// Draw the part of `page` that shows in `view`.
pub fn page(cv: &mut Canvas, view: Rect, page: &Page, images: &[ImageSlot], background: u32, look: &mut Look) {
    cv.fill(view, background);
    let old = cv.set_clip(view.intersect(&cv.clip()));
    let ox = view.x;
    let oy = view.y - look.scroll;
    let visible = |r: &Rect| r.y + oy < view.bottom() && r.bottom() + oy > view.y;
    for it in &page.items {
        match it {
            Item::Fill { r, color, radius } => {
                if visible(r) {
                    let rr = Rect::new(r.x + ox, r.y + oy, r.w, r.h);
                    if *radius > 0 { cv.round_rect(rr, *radius, *color, 255) } else { cv.fill(rr, *color) }
                }
            }
            Item::Border { r, w, color } => {
                if visible(r) {
                    let rr = Rect::new(r.x + ox, r.y + oy, r.w, r.h);
                    cv.fill(Rect::new(rr.x, rr.y, rr.w, w[0]), *color);
                    cv.fill(Rect::new(rr.x, rr.bottom() - w[2], rr.w, w[2]), *color);
                    cv.fill(Rect::new(rr.x, rr.y, w[3], rr.h), *color);
                    cv.fill(Rect::new(rr.right() - w[1], rr.y, w[1], rr.h), *color);
                }
            }
            Item::Text { x, y, text, color, font: f, underline, strike } => {
                let r = Rect::new(*x, *y, 1, f.line_height());
                if visible(&r) {
                    let w = font::draw(cv, x + ox, y + oy, text, *color, *f);
                    if *underline {
                        cv.fill(Rect::new(x + ox, y + oy + f.height() + 1, w, 1), *color);
                    }
                    if *strike {
                        cv.fill(Rect::new(x + ox, y + oy + f.height() / 2 + 1, w, 1), *color);
                    }
                }
            }
            Item::Image { r, img } => {
                if !visible(r) {
                    continue;
                }
                let rr = Rect::new(r.x + ox, r.y + oy, r.w, r.h);
                let slot = &images[*img];
                match &slot.px {
                    Some(px) if slot.w > 0 && slot.h > 0 => {
                        let key = (*img, r.w, r.h);
                        if !look.scaled.contains_key(&key) {
                            let out = crate::formats::image::resize_px(px, slot.w as usize, slot.h as usize, r.w.max(0) as u32, r.h.max(0) as u32);
                            look.scaled.insert(key, out);
                        }
                        let buf = &look.scaled[&key];
                        let clip = rr.intersect(&cv.clip());
                        for yy in clip.y..clip.bottom() {
                            let srow = ((yy - rr.y) * r.w) as usize;
                            for xx in clip.x..clip.right() {
                                let p = buf[srow + (xx - rr.x) as usize];
                                let a = p >> 24;
                                if a >= 250 {
                                    cv.put_a(xx, yy, p & 0xFFFFFF, 255);
                                } else if a > 0 {
                                    cv.put_a(xx, yy, p & 0xFFFFFF, a);
                                }
                            }
                        }
                    }
                    _ if slot.blocked => {}
                    _ => {
                        cv.fill(rr, 0xEDEDED);
                        if !slot.alt.is_empty() {
                            font::draw_fit(cv, rr.x + 4, rr.y + 4, &slot.alt, 0x777777, Style::Small, rr.w - 8);
                        }
                    }
                }
            }
            Item::Field { r, field } => {
                if !visible(r) {
                    continue;
                }
                let rr = Rect::new(r.x + ox, r.y + oy, r.w, r.h);
                let f = &page.fields[*field];
                let value = look.values.get(field).cloned().unwrap_or_else(|| f.value.clone());
                let checked = look.checks.get(field).copied().unwrap_or(f.checked);
                let focused = look.focus == Some(*field);
                match f.kind {
                    FieldKind::Submit | FieldKind::Button => {
                        cv.round_rect(rr, 6, 0xE9EEF3, 255);
                        cv.round_stroke(rr, 6, 0xB8C2CC, 255);
                        font::draw_center(cv, rr.x, rr.w, rr.y + (rr.h - 15) / 2, &f.label, 0x1A1A1A, Style::Body);
                    }
                    FieldKind::Checkbox | FieldKind::Radio => {
                        let rad = if f.kind == FieldKind::Radio { 9 } else { 3 };
                        cv.round_rect(rr, rad, 0xFFFFFF, 255);
                        cv.round_stroke(rr, rad, 0x8A96A3, 255);
                        if checked {
                            cv.round_rect(Rect::new(rr.x + 4, rr.y + 4, rr.w - 8, rr.h - 8), rad.min(5), 0x0B57D0, 255);
                        }
                    }
                    _ => {
                        cv.round_rect(rr, 5, 0xFFFFFF, 255);
                        cv.round_stroke(rr, 5, if focused { 0x0B57D0 } else { 0x9AA5B1 }, 255);
                        let shown = match f.kind {
                            FieldKind::Password => "\u{2022}".repeat(value.chars().count()),
                            FieldKind::Select => f.options.iter().find(|o| o.0 == value).map(|o| o.1.clone()).unwrap_or(value.clone()),
                            _ => value.clone(),
                        };
                        let ty = rr.y + if f.kind == FieldKind::TextArea { 8 } else { (rr.h - 15) / 2 };
                        if shown.is_empty() && !focused {
                            font::draw_fit(cv, rr.x + 8, ty, &f.placeholder, 0x9A9A9A, Style::Body, rr.w - 16);
                        } else {
                            let inside = cv.set_clip(rr.inset(2).intersect(&cv.clip()));
                            let chars: Vec<char> = shown.chars().collect();
                            let w = |a: usize, b: usize| font::width(&chars[a.min(b)..b].iter().collect::<String>(), Style::Body);
                            let caret = if focused { look.caret.min(chars.len()) } else { 0 };
                            // keep the caret in view
                            let mut first = 0;
                            while first < caret && w(first, caret) > rr.w - 20 {
                                first += 1;
                            }
                            if focused && look.sel.0 < look.sel.1 {
                                let (a, b) = (look.sel.0.max(first), look.sel.1.min(chars.len()));
                                cv.fill(Rect::new(rr.x + 8 + w(first, a), ty - 2, w(a, b), 19), 0xB3D4FF);
                            }
                            font::draw(cv, rr.x + 8, ty, &chars[first..].iter().take(400).collect::<String>(), 0x1A1A1A, Style::Body);
                            if focused {
                                cv.fill(Rect::new(rr.x + 8 + w(first, caret), ty - 1, 2, 18), 0x0B57D0);
                            }
                            cv.set_clip(inside);
                        }
                        if f.kind == FieldKind::Select {
                            let (ax, ay) = ((rr.right() - 14) as f32, (rr.y + rr.h / 2) as f32);
                            cv.line(ax - 4.0, ay - 2.0, ax, ay + 2.0, 1.6, 0x555555);
                            cv.line(ax, ay + 2.0, ax + 4.0, ay - 2.0, 1.6, 0x555555);
                        }
                    }
                }
            }
        }
    }
    // ticked boxes that only their label shows
    for (i, f) in page.fields.iter().enumerate().filter(|(_, f)| !f.shown && matches!(f.kind, FieldKind::Checkbox | FieldKind::Radio)) {
        if !look.checks.get(&i).copied().unwrap_or(f.checked) {
            continue;
        }
        let name = alloc::format!("{FOR}{}", f.node);
        for (r, _) in page.links.iter().filter(|(r, l)| *l == name && visible(r)) {
            let r = r.offset(ox, oy);
            for k in 0..3 {
                cv.round_stroke(r.inset(k), 6, 0x0B57D0, 255);
            }
            if r.w > 40 && r.h > 40 {
                cv.circle(r.x as f32 + 15.0, r.y as f32 + 15.0, 10.0, 0x0B57D0, 255);
                cv.line(r.x as f32 + 10.0, r.y as f32 + 15.0, r.x as f32 + 14.0, r.y as f32 + 19.0, 2.0, 0xFFFFFF);
                cv.line(r.x as f32 + 14.0, r.y as f32 + 19.0, r.x as f32 + 20.0, r.y as f32 + 11.0, 2.0, 0xFFFFFF);
            }
        }
    }
    cv.set_clip(old);
}
