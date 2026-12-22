//! Disk Manager: real disks and partitions (GPT/MBR/APM), mount/unmount, formatting, new and
//! deleted partitions, erasing whole disks, plus partition tables inside disk-image files.

use super::{Action, App, AppId, Mouse, Sys};
use crate::fs::{self, magic};
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect, blend};
use crate::input::KeyEvent;
use crate::storage::parted::{self, FsKind, Op};
use crate::storage::volumes::{self, Choice};
use crate::storage::Bus;
use crate::ui::menu::MenuItem;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

const T_RESCAN: u32 = 1;
const T_DETACH: u32 = 100; // + disk id
const T_ERASE: u32 = 300; // + disk id
const T_IMAGE: u32 = 500; // + image index
const T_BTN: u32 = 1000; // + volume index * 8 + button
const T_FREE: u32 = 20000; // + free-space index
/// The volume row's menu button.
const B_MORE: u32 = 4;
const B_UNLOCK: u32 = 5;
const B_LOCK: u32 = 6;

type Found = Vec<(String, Vec<crate::partition::Partition>, &'static str)>;

pub struct DiskManager {
    hits: Hits,
    hover: Option<u32>,
    scroll: i32,
    /// Volume ids in display order, for mapping button tags.
    ids: Vec<String>,
    /// Free space in display order: (disk, first LBA, last LBA).
    free: Vec<(u32, u64, u64)>,
    /// Disk images in the home folder, found again only when files change.
    images: Found,
    images_at: Option<u64>,
}

impl DiskManager {
    pub fn new() -> Self {
        DiskManager { hits: Hits::default(), hover: None, scroll: 0, ids: Vec::new(), free: Vec::new(), images: Vec::new(), images_at: None }
    }
}

/// "Format as / New partition as / Erase as" + one entry per filesystem.
fn fs_menu(title: &str, op: Op, why_not: Option<&str>) -> Vec<MenuItem> {
    let mut v = alloc::vec![MenuItem::header(title)];
    for k in FsKind::ALL {
        // a new partition asks for its size first
        let a = match op {
            Op::NewPartition { disk, first, last } => Action::PartSize { disk, first, last, kind: k },
            _ => Action::DiskOp(op.clone(), k),
        };
        v.push(MenuItem::new(k.name(), a).hint(k.about()).enabled(why_not.is_none()));
    }
    if let Some(w) = why_not {
        v.push(MenuItem::sep());
        v.push(MenuItem::header(w));
    }
    v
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
        self.free.clear();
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
            let mut bx = x + w;
            if d.bus == Bus::Image {
                bx -= 96;
                let b = Rect::new(bx, y, 96, 32);
                self.hits.add(b, T_DETACH + d.id);
                widgets::button(cv, th, b, "Detach", false, self.hover == Some(T_DETACH + d.id));
                bx -= 10;
                name_w -= 106;
            }
            // (an unlocked BitLocker volume is one volume: it can be formatted, not partitioned)
            if !d.write_protected && !matches!(d.bus, Bus::Unlocked | Bus::Lvm) && parted::disk_protected(d.id).is_none() {
                bx -= 110;
                let b = Rect::new(bx, y, 110, 32);
                self.hits.add(b, T_ERASE + d.id);
                widgets::button(cv, th, b, "Erase...", false, self.hover == Some(T_ERASE + d.id));
                name_w -= 120;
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
            for &(first, last) in &d.free {
                let total = d.bytes.max(1) as f64;
                let ss = d.sector_size as f64;
                let px = bar.x + (first as f64 * ss / total * bar.w as f64) as i32;
                let pw = (((last - first + 1) as f64 * ss / total * bar.w as f64) as i32).max(4);
                cv.round_stroke(Rect::new(px + 1, bar.y + 3, pw - 2, bar.h - 6), 4, th.faint, 160);
            }
            y += 40;
            for (k, v) in vols.iter().enumerate() {
                let vi = self.ids.len() as u32;
                self.ids.push(v.id.clone());
                // a volume GH.OS.T refuses to write gets a third line saying why
                let row = Rect::new(x, y, w, if v.write_refusal.is_some() { 74 } else { 52 });
                cv.round_rect(row, th.radius.min(8), th.surface2, 255);
                cv.round_rect(Rect::new(row.x + 12, row.y + 21, 10, 10), 2, palette[k % palette.len()], 255);
                let unlocked = crate::storage::unlock::unlocked_disk(&v.id);
                let mut buttons: Vec<(&str, u32, bool)> = if v.encryption().is_some() {
                    if unlocked.is_some() { alloc::vec![("Lock", B_LOCK, false)] } else { alloc::vec![("Unlock", B_UNLOCK, true)] }
                } else if v.mount.is_some() {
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
                // a Mac drive with FileVault volumes: unlocked in place
                let inside = crate::storage::volumes::unlocked_inside(&v.id);
                if v.encryption().is_none() && !v.locked.is_empty() {
                    if v.mount.is_none() {
                        buttons.clear();
                    }
                    for b in buttons.iter_mut() {
                        b.2 = false;
                    }
                    buttons.push(("Unlock", B_UNLOCK, true));
                } else if inside {
                    buttons.push(("Lock", B_LOCK, false));
                }
                // the right-most button: format, delete
                if !v.is_boot && !d.write_protected {
                    buttons.insert(0, ("More", B_MORE, false));
                }
                // the text gets whatever the buttons leave
                let buttons_w: i32 = buttons.iter().map(|b| font::width(b.0, Style::Bold) + 34).sum();
                let text_w = row.w - 34 - 16 - buttons_w;
                let fs_name = v.encryption().or(v.lvm.as_ref().map(|_| "LVM")).unwrap_or_else(|| v.fs_type.or(v.part.fs).unwrap_or("Unknown / raw"));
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
                    _ if v.encryption().is_some() => match (unlocked, &v.bitlocker, &v.luks) {
                        (Some(d), _, _) => status.push_str(&format!("  ·  unlocked: its files are on disk{d} below")),
                        (None, Some(b), _) if b.suspended() => status.push_str("  ·  encrypted, BitLocker suspended (no password needed)"),
                        (None, Some(b), _) => status.push_str(&format!("  ·  locked ({})", b.method_name())),
                        (None, _, Some(l)) => status.push_str(&format!("  ·  locked (LUKS{}, {}, {})", l.version, l.cipher, l.kdf)),
                        _ => {}
                    },
                    _ if v.lvm.is_some() => match v.lvm.as_ref().unwrap() {
                        Ok(g) => {
                            let names: Vec<&str> = g.lvs.iter().map(|l| l.name.as_str()).collect();
                            status.push_str(&format!("  ·  volume group {}: {} (drives of their own below)", g.name, names.join(", ")));
                        }
                        Err(e) => status.push_str(&format!("  ·  LVM: {e}")),
                    },
                    Some(m) => status.push_str(&format!("  ·  mounted at {m} ({})", if v.read_only { "read-only" } else { "read-write" })),
                    None if v.fs_type.is_none() => status.push_str("  ·  no driver yet"),
                    None => status.push_str("  ·  not mounted"),
                }
                if !v.locked.is_empty() {
                    status.push_str(&format!("  ·  locked (FileVault): {}", v.locked.join(", ")));
                } else if inside {
                    status.push_str("  ·  FileVault unlocked");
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
                    let tag = T_BTN + vi * 8 + code;
                    self.hits.add(b, tag);
                    widgets::button(cv, th, b, label, primary, self.hover == Some(tag));
                    bx -= 8;
                }
                y += row.h + 8;
            }
            for &(first, last) in &d.free {
                let fi = self.free.len() as u32;
                self.free.push((d.id, first, last));
                let row = Rect::new(x, y, w, 44);
                cv.round_stroke(row, th.radius.min(8), th.faint, 140);
                let size = (last - first + 1) * d.sector_size as u64;
                let what = if vols.is_empty() && d.scheme == "Unknown" { "Empty disk" } else { "Free space" };
                font::draw_fit(cv, row.x + 34, row.y + 13, &format!("{what}  ·  {}", fs::human_size(size)), th.dim, Style::Body, row.w - 200);
                if !d.write_protected {
                    let label = "New partition...";
                    let bw = font::width(label, Style::Bold) + 26;
                    let b = Rect::new(row.right() - 12 - bw, row.y + 6, bw, 32);
                    self.hits.add(b, T_FREE + fi);
                    widgets::button(cv, th, b, label, false, self.hover == Some(T_FREE + fi));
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
                    Some(t) if t >= T_FREE => {
                        if let Some(&(disk, first, last)) = self.free.get((t - T_FREE) as usize) {
                            sys.actions.push(Action::ContextMenu(fs_menu("New partition as", Op::NewPartition { disk, first, last }, None)));
                        }
                    }
                    Some(t) if (T_ERASE..T_IMAGE).contains(&t) => {
                        let disk = t - T_ERASE;
                        sys.actions.push(Action::ContextMenu(fs_menu("Erase the whole disk as", Op::Erase { disk }, parted::disk_protected(disk))));
                    }
                    Some(t) if (T_IMAGE..T_BTN).contains(&t) => {
                        if let Some((p, _, _)) = self.images.get((t - T_IMAGE) as usize) {
                            sys.actions.push(Action::AttachImage(p.clone()));
                        }
                    }
                    Some(t) if (T_DETACH..T_ERASE).contains(&t) => sys.actions.push(Action::DetachImage(t - T_DETACH)),
                    Some(t) if t >= T_BTN => {
                        let vi = ((t - T_BTN) / 8) as usize;
                        let code = (t - T_BTN) % 8;
                        if let Some(id) = self.ids.get(vi).cloned() {
                            match code {
                                0 => {
                                    if let Some(m) = volumes::find(&id).and_then(|v| v.mount) {
                                        sys.actions.push(Action::Open(AppId::Explorer, Some(m)));
                                    }
                                }
                                1 => sys.actions.push(Action::MountVolume { id, choice: Choice::Open, remember: false }),
                                2 => sys.actions.push(Action::MountVolume { id, choice: Choice::ReadOnly, remember: false }),
                                B_UNLOCK => sys.actions.push(Action::Unlock(id)),
                                B_LOCK => sys.actions.push(Action::LockDrive(id)),
                                B_MORE => {
                                    if let Some(v) = volumes::find(&id) {
                                        let why = parted::protected(&v);
                                        let mut items = Vec::new();
                                        if v.fs_type.is_some_and(volumes::can_check) {
                                            items.push(MenuItem::new("Check for problems", Action::CheckVolume { id: id.clone(), fix: false }));
                                            items.push(MenuItem::sep());
                                        }
                                        if v.fs_type == Some("NTFS") && volumes::with_fs(&id, false, |fs| Ok(crate::winremove::has_windows(fs))).unwrap_or(false) {
                                            items.push(MenuItem::new("Remove Windows...", Action::Open(AppId::RemoveWindows, Some(id.clone()))));
                                            items.push(MenuItem::sep());
                                        }
                                        items.extend(fs_menu("Format as", Op::Format { id: id.clone() }, why));
                                        if why.is_none() && v.part.type_name != "Whole disk" {
                                            items.push(MenuItem::sep());
                                            let name = v.display_name();
                                            items.push(MenuItem::new(
                                                "Delete partition",
                                                Action::Prompt {
                                                    title: format!("Delete \"{name}\"?"),
                                                    body: "The partition and everything on it will be gone. Its space becomes free for a new partition.".into(),
                                                    buttons: alloc::vec![("Delete".into(), Action::DeletePartition(id)), ("Cancel".into(), Action::Nothing)],
                                                },
                                            ));
                                        }
                                        sys.actions.push(Action::ContextMenu(items));
                                    }
                                }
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
