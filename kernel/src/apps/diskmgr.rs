//! Disk Manager: real disks and partitions (GPT/MBR/APM), mount/unmount, plus partition
//! tables inside disk-image files.

use super::{Action, App, AppId, Mouse, Sys};
use crate::fs::{self, magic};
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect, blend};
use crate::input::KeyEvent;
use crate::storage::volumes::{self, Choice};
use crate::storage::Bus;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

const T_RESCAN: u32 = 1;
const T_DETACH: u32 = 100; // + disk id
const T_IMAGE: u32 = 500; // + image index
const T_BTN: u32 = 1000; // + volume index * 4 + button

type Found = Vec<(String, Vec<crate::partition::Partition>, &'static str)>;

pub struct DiskManager {
    hits: Hits,
    hover: Option<u32>,
    scroll: i32,
    /// Volume ids in display order, for mapping button tags.
    ids: Vec<String>,
    /// Disk images in the home folder, found again only when files change.
    images: Found,
    images_at: Option<u64>,
}

impl DiskManager {
    pub fn new() -> Self {
        DiskManager { hits: Hits::default(), hover: None, scroll: 0, ids: Vec::new(), images: Vec::new(), images_at: None }
    }
}

/// Disk images found in the home folder, with their parsed partition tables.
fn find_images(sys: &Sys) -> Vec<(String, Vec<crate::partition::Partition>, &'static str)> {
    let mut out = Vec::new();
    let mut stack = alloc::vec![String::from("/home/ghost")];
    while let Some(d) = stack.pop() {
        for e in sys.vfs.list(&d).unwrap_or_default() {
            let p = fs::join(&d, &e.name);
            if e.is_dir {
                stack.push(p);
                continue;
            }
            if !matches!(fs::extension(&p).as_deref(), Some("img" | "iso" | "vhd" | "vhdx" | "dmg" | "raw" | "bin" | "dd")) && e.size > 64 << 20 {
                continue;
            }
            if let Ok(data) = sys.vfs.read_head(&p, 1 << 20) {
                let t = magic::identify(&data);
                let dmg_or_vhd = matches!(fs::extension(&p).as_deref(), Some("dmg" | "vhd"));
                if matches!(t.category, magic::Category::DiskImage | magic::Category::Filesystem) || dmg_or_vhd {
                    let (scheme, parts) = crate::partition::parse(&data);
                    out.push((p, parts, scheme));
                }
            }
        }
    }
    out
}

impl App for DiskManager {
    fn id(&self) -> AppId {
        AppId::DiskManager
    }
    fn default_size(&self) -> (i32, i32) {
        (1080, 700)
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        self.ids.clear();
        cv.fill(r, th.surface);
        let x = r.x + 24;
        let w = r.w - 48;
        let old = cv.set_clip(r.intersect(&cv.clip()));
        let mut y = r.y + 20 - self.scroll;
        font::draw(cv, x, y, "Disks", th.text, Style::Title);
        let rb = Rect::new(r.right() - 140, y - 4, 116, 32);
        self.hits.add(rb, T_RESCAN);
        widgets::button(cv, th, rb, "Rescan", false, self.hover == Some(T_RESCAN));
        y += 40;
        let palette = [th.accent, 0xA97CFF, 0x3DFFB0, 0xFFB547, 0xFF6B9A, 0x7FB2FF];
        let disks = volumes::disks();
        if disks.is_empty() {
            y += font::draw_wrapped(cv, x, y, "No disks found. The storage drivers are in Settings > Drivers.", th.dim, Style::Body, w) + 10;
        }
        for (d, vols) in &disks {
            let icon = match d.bus {
                Bus::Usb | Bus::Sd => Icon::Usb,
                _ => Icon::Disk,
            };
            icons::draw(cv, icon, Rect::new(x, y, 30, 30), th.accent);
            let mut name_w = w - 42;
            if d.bus == Bus::Image {
                let b = Rect::new(x + w - 96, y, 96, 32);
                self.hits.add(b, T_DETACH + d.id);
                widgets::button(cv, th, b, "Detach", false, self.hover == Some(T_DETACH + d.id));
                name_w -= 110;
            }
            font::draw_fit(cv, x + 42, y, &d.model, th.text, Style::Bold, name_w);
            let sub = format!("disk{}  ·  {}  ·  {}  ·  {}  ·  {} B sectors", d.id, d.bus.name(), fs::human_size(d.bytes), d.scheme, d.sector_size);
            font::draw_fit(cv, x + 42, y + 20, &sub, th.dim, Style::Body, w - 42);
            y += 48;
            let bar = Rect::new(x, y, w, 30);
            cv.round_rect(bar, 6, th.bg, 255);
            for (k, v) in vols.iter().enumerate() {
                let total = d.bytes.max(1) as f64;
                let px = bar.x + (v.part.byte_start() as f64 / total * bar.w as f64) as i32;
                let pw = ((v.part.byte_len() as f64 / total * bar.w as f64) as i32).max(4);
                let col = palette[k % palette.len()];
                cv.round_rect(Rect::new(px + 1, bar.y + 3, pw - 2, bar.h - 6), 4, blend(th.bg, col, if v.mount.is_some() { 200 } else { 110 }), 255);
            }
            y += 40;
            for (k, v) in vols.iter().enumerate() {
                let vi = self.ids.len() as u32;
                self.ids.push(v.id.clone());
                // a volume GH.OS.T refuses to write gets a third line saying why
                let row = Rect::new(x, y, w, if v.write_refusal.is_some() { 74 } else { 52 });
                cv.round_rect(row, th.radius.min(8), th.surface2, 255);
                cv.round_rect(Rect::new(row.x + 12, row.y + 21, 10, 10), 2, palette[k % palette.len()], 255);
                let buttons: Vec<(&str, u32, bool)> = if v.mount.is_some() {
                    if v.is_boot { alloc::vec![("Open", 0, true)] } else { alloc::vec![("Unmount", 3, false), ("Open", 0, true)] }
                } else if v.fs_type.is_some() {
                    let mut b = alloc::vec![("Read-only", 2, false)];
                    if v.can_write {
                        b.push(("Mount", 1, true));
                    }
                    b
                } else {
                    Vec::new()
                };
                // the text gets whatever the buttons leave
                let buttons_w: i32 = buttons.iter().map(|b| font::width(b.0, Style::Bold) + 34).sum();
                let text_w = row.w - 34 - 16 - buttons_w;
                let fs_name = v.fs_type.or(v.part.fs).unwrap_or("Unknown / raw");
                let title = format!("{}  ·  {}  ·  {}", v.display_name(), fs_name, fs::human_size(v.part.byte_len()));
                font::draw_fit(cv, row.x + 34, row.y + 8, &title, th.text, Style::Bold, text_w);
                let mut status = format!("#{} {}", v.part.index, v.part.type_name);
                if v.part.system {
                    status.push_str("  ·  system partition");
                }
                if v.is_boot {
                    status.push_str("  ·  GH.OS.T boot drive");
                }
                match &v.mount {
                    Some(m) => status.push_str(&format!("  ·  mounted at {m} ({})", if v.read_only { "read-only" } else { "read-write" })),
                    None if v.fs_type.is_none() => status.push_str("  ·  no driver yet"),
                    None => status.push_str("  ·  not mounted"),
                }
                let sc = if v.mount.is_some() { th.ok } else { th.dim };
                font::draw_fit(cv, row.x + 34, row.y + 29, &status, sc, Style::Body, text_w);
                if let Some(why) = &v.write_refusal {
                    font::draw_fit(cv, row.x + 34, row.y + 50, &format!("Read-only: {why}"), th.warn, Style::Small, row.w - 34 - 16);
                }
                let mut bx = row.right() - 12;
                for (label, code, primary) in buttons {
                    let bw = font::width(label, Style::Bold) + 26;
                    bx -= bw;
                    let b = Rect::new(bx, row.y + 10, bw, 32);
                    let tag = T_BTN + vi * 4 + code;
                    self.hits.add(b, tag);
                    widgets::button(cv, th, b, label, primary, self.hover == Some(tag));
                    bx -= 8;
                }
                y += row.h + 8;
            }
            y += 16;
        }

        if self.images_at != Some(sys.vfs.version) {
            self.images = find_images(sys);
            self.images_at = Some(sys.vfs.version);
        }
        let images = self.images.clone();
        if !images.is_empty() {
            font::draw(cv, x, y, "Disk images in your files", th.text, Style::Title);
            y += 36;
        }
        for (ii, (path, parts, scheme)) in images.into_iter().enumerate() {
            let attached = crate::storage::image::attached_id(&path).is_some();
            let label = if attached { "Attached" } else { "Attach" };
            let b = Rect::new(x + w - 96, y - 4, 96, 30);
            if !attached {
                self.hits.add(b, T_IMAGE + ii as u32);
            }
            widgets::button(cv, th, b, label, !attached, self.hover == Some(T_IMAGE + ii as u32));
            font::draw_fit(cv, x, y, &format!("{}  -  {}", fs::file_name(&path), scheme), th.text, Style::Bold, w - 110);
            y += 30;
            let bar = Rect::new(x, y, w, 26);
            cv.round_rect(bar, 6, th.bg, 255);
            let total = parts.iter().map(|p| p.byte_start() + p.byte_len()).max().unwrap_or(1).max(1);
            for (k, p) in parts.iter().enumerate() {
                let px = bar.x + (p.byte_start() as f64 / total as f64 * bar.w as f64) as i32;
                let pw = ((p.byte_len() as f64 / total as f64 * bar.w as f64) as i32).max(3);
                cv.round_rect(Rect::new(px + 1, bar.y + 3, pw - 2, bar.h - 6), 4, blend(th.bg, palette[k % palette.len()], 120), 255);
            }
            y += 34;
            for (k, p) in parts.iter().enumerate() {
                cv.round_rect(Rect::new(x, y + 4, 10, 10), 2, palette[k % palette.len()], 255);
                let line = format!("#{}  {:<24} {:<18} {:>10}  {}", p.index, p.type_name, p.fs.unwrap_or("-"), fs::human_size(p.byte_len()), p.name);
                font::draw_fit(cv, x + 20, y, &line, th.dim, Style::Body, w - 20);
                y += 22;
            }
            y += 16;
        }
        let content_h = y + self.scroll - r.y + 30;
        cv.set_clip(old);
        self.scroll = self.scroll.clamp(0, (content_h - r.h).max(0));
        widgets::scrollbar(cv, th, r, self.scroll, content_h);
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Wheel { lines, .. } => {
                self.scroll -= lines * 24;
                true
            }
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Down { x, y, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    Some(T_RESCAN) => {
                        volumes::mark_dirty();
                        self.images_at = None;
                    }
                    Some(t) if (T_IMAGE..T_BTN).contains(&t) => {
                        if let Some((p, _, _)) = self.images.get((t - T_IMAGE) as usize) {
                            sys.actions.push(Action::AttachImage(p.clone()));
                        }
                    }
                    Some(t) if (T_DETACH..T_IMAGE).contains(&t) => sys.actions.push(Action::DetachImage(t - T_DETACH)),
                    Some(t) if t >= T_BTN => {
                        let vi = ((t - T_BTN) / 4) as usize;
                        let code = (t - T_BTN) % 4;
                        if let Some(id) = self.ids.get(vi).cloned() {
                            match code {
                                0 => {
                                    if let Some(m) = volumes::find(&id).and_then(|v| v.mount) {
                                        sys.actions.push(Action::Open(AppId::Explorer, Some(m)));
                                    }
                                }
                                1 => sys.actions.push(Action::MountVolume { id, choice: Choice::Open, remember: false }),
                                2 => sys.actions.push(Action::MountVolume { id, choice: Choice::ReadOnly, remember: false }),
                                _ => sys.actions.push(Action::Unmount(id)),
                            }
                        }
                    }
                    _ => {}
                }
                true
            }
            Mouse::Up { .. } => false,
        }
    }

    fn key(&mut self, _k: KeyEvent, _sys: &mut Sys) -> bool {
        false
    }
}
