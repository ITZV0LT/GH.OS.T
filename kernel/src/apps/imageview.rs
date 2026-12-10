//! Image Viewer: every format GH.OS.T decodes (animated GIF and WebP play), fit or actual size,
//! rotate, save a copy as JPEG, browse the folder, set as wallpaper.

use super::{Action, App, AppId, Level, Mouse, Sys};
use crate::formats::image::{self, Image};
use crate::fs;
use crate::gfx::font::{self, Style};
use crate::gfx::{Canvas, Rect};
use crate::input::{Key, KeyEvent};
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

const T_PREV: u32 = 1;
const T_NEXT: u32 = 2;
const T_FIT: u32 = 3;
const T_WALL: u32 = 4;
const T_LEFT: u32 = 5;
const T_RIGHT: u32 = 6;
const T_JPEG: u32 = 7;

pub fn supported(data: &[u8]) -> bool {
    image::can_decode(data)
}

/// The picture: its frames (one for stills) and where playback is.
struct Pic {
    w: u32,
    h: u32,
    frames: Vec<(Vec<u32>, u32)>,
    loops: u32,
    frame: usize,
    played: u32,
    next_at: u64,
}

impl Pic {
    fn current(&self) -> Image {
        Image { w: self.w, h: self.h, px: self.frames[self.frame].0.clone() }
    }
    fn animated(&self) -> bool {
        self.frames.len() > 1
    }
}

pub struct ImageViewer {
    path: Option<String>,
    pic: Option<Pic>,
    error: Option<String>,
    fit: bool,
    /// (width, height, fit, frame, rotation) the scaled pixels were made for
    cache: Option<(i32, i32, bool, usize, Vec<u32>)>,
    hits: Hits,
    hover: Option<u32>,
}

impl ImageViewer {
    pub fn new(path: Option<String>, sys: &mut Sys) -> Self {
        let mut v = ImageViewer { path: None, pic: None, error: None, fit: true, cache: None, hits: Hits::default(), hover: None };
        if let Some(p) = path {
            v.load(&p, sys);
        }
        v
    }

    fn load(&mut self, p: &str, sys: &mut Sys) {
        self.cache = None;
        self.path = Some(p.into());
        match sys.vfs.read(p).map_err(|e| e.msg()).and_then(|d| image::decode_anim(&d)) {
            Ok(a) => {
                let first = a.frames.first().map(|f| f.1).unwrap_or(0) as u64;
                self.pic = Some(Pic { w: a.w, h: a.h, frames: a.frames, loops: a.loops, frame: 0, played: 0, next_at: crate::time::uptime_ms() + first });
                self.error = None;
            }
            Err(e) => {
                self.pic = None;
                self.error = Some(e);
            }
        }
    }

    fn step(&mut self, dir: i32, sys: &mut Sys) {
        let Some(p) = self.path.clone() else { return };
        let folder = fs::parent(&p);
        let imgs: Vec<String> = sys
            .vfs
            .list(&folder)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| !e.is_dir)
            .map(|e| fs::join(&folder, &e.name))
            .filter(|f| sys.vfs.read_head(f, 64).map(|d| image::can_decode(&d)).unwrap_or(false))
            .collect();
        if let Some(i) = imgs.iter().position(|f| *f == p) {
            let n = imgs.len() as i32;
            let next = imgs[((i as i32 + dir).rem_euclid(n)) as usize].clone();
            self.load(&next, sys);
        }
    }

    /// Turn every frame a quarter turn (clockwise or not); the file isn't changed.
    fn rotate(&mut self, clockwise: bool) {
        let Some(pic) = self.pic.as_mut() else { return };
        for f in pic.frames.iter_mut() {
            let img = image::orient(Image { w: pic.w, h: pic.h, px: core::mem::take(&mut f.0) }, if clockwise { 6 } else { 8 });
            f.0 = img.px;
        }
        core::mem::swap(&mut pic.w, &mut pic.h);
        self.cache = None;
    }

    /// Save what's on screen (rotation included) as "<name>.jpg" next to the picture.
    fn save_jpeg(&mut self, sys: &mut Sys) {
        let (Some(pic), Some(path)) = (self.pic.as_ref(), self.path.as_ref()) else { return };
        let folder = fs::parent(path);
        let name = fs::file_name(path);
        let stem = name.rsplit_once('.').map(|s| s.0).unwrap_or(&name);
        let mut target = fs::join(&folder, &format!("{stem}.jpg"));
        let mut n = 2;
        while sys.vfs.read(&target).is_ok() || target == *path {
            target = fs::join(&folder, &format!("{stem} ({n}).jpg"));
            n += 1;
        }
        let data = crate::formats::jpegenc::encode(&pic.current(), 90);
        match sys.vfs.write(&target, &data) {
            Ok(()) => sys.notify("Saved as JPEG", &format!("{} ({})", fs::file_name(&target), fs::human_size(data.len() as u64)), Level::Success),
            Err(e) => sys.notify("Couldn't save the JPEG", &e.msg(), Level::Warning),
        }
    }
}

impl App for ImageViewer {
    fn id(&self) -> AppId {
        AppId::ImageViewer
    }
    fn title(&self) -> String {
        match &self.path {
            Some(p) => format!("{} - Image Viewer", fs::file_name(p)),
            None => "Image Viewer".into(),
        }
    }
    fn default_size(&self) -> (i32, i32) {
        (1040, 700)
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, _sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, 0x05070A);
        let bar = Rect::new(r.x, r.bottom() - 48, r.w, 48);
        let area = Rect::new(r.x, r.y, r.w, r.h - 48);
        if let Some(pic) = &self.pic {
            // fit shrinks big pictures to the window but doesn't blow small ones up
            let fits = pic.w as i32 <= area.w && pic.h as i32 <= area.h;
            let fit = self.fit && !fits;
            let (w, h) = if fit { (area.w, area.h) } else { (pic.w as i32, pic.h as i32) };
            let key = (w, h, fit, pic.frame);
            if self.cache.as_ref().map(|c| (c.0, c.1, c.2, c.3)) != Some(key) {
                let px = image::scale(&pic.current(), w, h, !fit, 0x05070A);
                self.cache = Some((w, h, fit, pic.frame, px));
            }
            let (cw, ch, _, _, px) = self.cache.as_ref().unwrap();
            let ox = area.x + (area.w - cw) / 2;
            let oy = area.y + (area.h - ch) / 2;
            let clip = area.intersect(&cv.clip());
            for y in 0..*ch {
                let sy = oy + y;
                if sy < clip.y || sy >= clip.bottom() {
                    continue;
                }
                for x in 0..*cw {
                    let sx = ox + x;
                    if sx >= clip.x && sx < clip.right() {
                        cv.buf[(sy * cv.w + sx) as usize] = px[(y * cw + x) as usize];
                    }
                }
            }
        } else {
            let msg = self.error.clone().unwrap_or_else(|| "Open an image from Files.".into());
            font::draw_center(cv, area.x, area.w, area.y + area.h / 2 - 20, &msg, th.dim, Style::Bold);
            let sup: Vec<&str> = image::DECODERS.iter().map(|d| d.0).collect();
            font::draw_center(cv, area.x, area.w, area.y + area.h / 2 + 10, &format!("Opens {}", sup.join(", ").to_uppercase()), th.faint, Style::Body);
            font::draw_center(cv, area.x, area.w, area.y + area.h / 2 + 32, &format!("Planned: {}", image::PLANNED_IMAGES.join(", ")), th.faint, Style::Body);
        }
        cv.fill(bar, th.surface);
        cv.hline(bar.x, bar.y, bar.w, th.border);
        let info = self.pic.as_ref().map(|p| if p.animated() { format!("{} x {}  ·  frame {} of {}", p.w, p.h, p.frame + 1, p.frames.len()) } else { format!("{} x {}", p.w, p.h) });
        let mut x = bar.x + 10;
        let buttons = [
            (T_PREV, "<  Prev"),
            (T_NEXT, "Next  >"),
            (T_FIT, if self.fit { "Actual size" } else { "Fit to window" }),
            (T_LEFT, "Rotate left"),
            (T_RIGHT, "Rotate right"),
            (T_JPEG, "Save as JPEG"),
            (T_WALL, "Set as wallpaper"),
        ];
        for (tag, label) in buttons {
            let w = font::width(label, Style::Body) + 24;
            if x + w > bar.right() - 10 {
                break; // narrow window: the rest don't fit
            }
            let b = Rect::new(x, bar.y + 8, w, 32);
            self.hits.add(b, tag);
            widgets::button(cv, th, b, label, tag == T_WALL, self.hover == Some(tag));
            x += w + 6;
        }
        // the size (and frame) goes in whatever room the buttons leave
        if let Some(info) = info {
            let iw = font::width(&info, Style::Body);
            if x + 16 + iw + 16 <= bar.right() {
                font::draw(cv, bar.right() - iw - 16, widgets::text_y(bar, Style::Body), &info, th.dim, Style::Body);
            }
        }
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Down { x, y, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    Some(T_PREV) => self.step(-1, sys),
                    Some(T_NEXT) => self.step(1, sys),
                    Some(T_FIT) => self.fit = !self.fit,
                    Some(T_LEFT) => self.rotate(false),
                    Some(T_RIGHT) => self.rotate(true),
                    Some(T_JPEG) => self.save_jpeg(sys),
                    Some(T_WALL) => {
                        if let Some(p) = &self.path {
                            sys.actions.push(Action::SetWallpaper(p.clone()));
                        }
                    }
                    _ => {}
                }
                true
            }
            _ => false,
        }
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        match k.key {
            Key::Left => self.step(-1, sys),
            Key::Right | Key::Char(' ') => self.step(1, sys),
            Key::Char('f') => self.fit = !self.fit,
            Key::Char('r') => self.rotate(true),
            Key::Char('R') => self.rotate(false),
            _ => return false,
        }
        true
    }

    /// Animations advance on their own clock.
    fn tick(&mut self, _sys: &mut Sys) -> bool {
        let Some(pic) = self.pic.as_mut() else { return false };
        if !pic.animated() {
            return false;
        }
        let now = crate::time::uptime_ms();
        if now < pic.next_at {
            return false;
        }
        let last = pic.frame + 1 == pic.frames.len();
        if last {
            pic.played += 1;
            if pic.loops != 0 && pic.played >= pic.loops {
                return false; // finished: stay on the last frame
            }
        }
        pic.frame = (pic.frame + 1) % pic.frames.len();
        // a long stall (a slow frame) doesn't make the animation race to catch up
        pic.next_at = now.max(pic.next_at) + pic.frames[pic.frame].1.max(20) as u64;
        true
    }
}
