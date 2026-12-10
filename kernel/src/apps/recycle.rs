//! The Recycle Bin. With Settings > Files > "When you delete files" set to the bin, deleted
//! items move to a hidden folder on their own drive (a rename: instant, even for big files) and
//! are deleted for good after 30 days. The Recycle Bin window lists every drive's bin; items can
//! be put back or deleted for good, or the bin emptied.

use super::{App, AppId, Level, Mouse, Sys};
use crate::fs::{self, FsResult};
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::input::KeyEvent;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// The bin's folder at the root of each drive (hidden: it starts with a dot).
pub const BIN: &str = ".GHOST-Recycle";
pub const KEEP_DAYS: u64 = 30;
const ORIGIN: &str = ".origin";

/// Deleting moves things to the bin (the setting), rather than deleting them for good.
pub fn enabled() -> bool {
    crate::settings::get("delete_to_bin") == 1
}

fn now() -> u64 {
    crate::drivers::rtc::epoch_now().max(0) as u64
}

/// The bin for a path: on the same mount, so moving there is a rename.
pub fn bin_for(sys: &Sys, path: &str) -> String {
    let (_, _, point) = sys.vfs.fs_info(path);
    fs::join(&point, BIN)
}

/// What a delete prompt says will happen to `what` ("They", "\"photo.jpg\"").
pub fn fate(what: &str) -> String {
    if enabled() {
        format!("{what} will go to the Recycle Bin (kept for {KEEP_DAYS} days).")
    } else {
        format!("{what} will be permanently deleted.")
    }
}

fn in_bin(path: &str) -> bool {
    path.split('/').any(|p| p == BIN)
}

/// Delete `path`: into its drive's bin when the setting says so (things already in a bin, and
/// drives that can't hold a bin, are deleted for good).
pub fn delete(sys: &mut Sys, path: &str) -> FsResult<()> {
    if !enabled() || in_bin(path) {
        return sys.vfs.remove_all(path);
    }
    let bin = bin_for(sys, path);
    sys.vfs.mkdir_all(&bin);
    // each item gets its own folder: "<deletion time>-<n>", holding the item and where it was
    let t = now();
    let mut n = 0;
    let slot = loop {
        let s = fs::join(&bin, &format!("{t}-{n}"));
        if !sys.vfs.exists(&s) {
            break s;
        }
        n += 1;
    };
    sys.vfs.mkdir(&slot)?;
    sys.vfs.write(&fs::join(&slot, ORIGIN), fs::normalize(path).as_bytes())?;
    match sys.vfs.rename(path, &fs::join(&slot, fs::file_name(path))) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = sys.vfs.remove_all(&slot);
            Err(e)
        }
    }
}

#[derive(Clone)]
pub struct Item {
    pub name: String,
    pub origin: String,
    pub deleted: u64,
    pub size: u64,
    pub is_dir: bool,
    /// The folder holding it in the bin.
    pub slot: String,
}

/// Everything in every mounted drive's bin, newest first.
pub fn items(sys: &Sys) -> Vec<Item> {
    let mut out = Vec::new();
    let points: Vec<String> = sys.vfs.mounts.iter().filter(|m| !m.fs.read_only()).map(|m| m.point.clone()).collect();
    for p in points {
        let bin = fs::join(&p, BIN);
        for s in sys.vfs.list(&bin).unwrap_or_default().into_iter().filter(|e| e.is_dir) {
            let slot = fs::join(&bin, &s.name);
            let deleted = s.name.split('-').next().and_then(|t| t.parse().ok()).unwrap_or(0);
            let origin = sys.vfs.read_string(&fs::join(&slot, ORIGIN)).unwrap_or_default().trim().to_string();
            if let Some(e) = sys.vfs.list(&slot).unwrap_or_default().into_iter().find(|e| e.name != ORIGIN) {
                let size = if e.is_dir { tree_size(sys, &fs::join(&slot, &e.name)) } else { e.size };
                out.push(Item { name: e.name, origin, deleted, size, is_dir: e.is_dir, slot });
            }
        }
    }
    out.sort_by(|a, b| b.deleted.cmp(&a.deleted));
    out
}

fn tree_size(sys: &Sys, dir: &str) -> u64 {
    sys.vfs.list(dir).unwrap_or_default().iter().map(|e| if e.is_dir { tree_size(sys, &fs::join(dir, &e.name)) } else { e.size }).sum()
}

/// Put an item back where it was (under a new name if that place is taken).
pub fn restore(sys: &mut Sys, it: &Item) -> FsResult<String> {
    let dir = fs::parent(&it.origin);
    sys.vfs.mkdir_all(&dir);
    let name = super::fileops::unique_name(sys, &dir, fs::file_name(&it.origin));
    let dest = fs::join(&dir, &name);
    sys.vfs.rename(&fs::join(&it.slot, &it.name), &dest)?;
    let _ = sys.vfs.remove_all(&it.slot);
    Ok(dest)
}

/// Delete for good what has been in a bin longer than 30 days. Returns how many went.
pub fn purge(sys: &mut Sys) -> usize {
    let cutoff = now().saturating_sub(KEEP_DAYS * 86400);
    let old: Vec<Item> = items(sys).into_iter().filter(|i| i.deleted != 0 && i.deleted < cutoff).collect();
    let mut n = 0;
    for it in &old {
        if sys.vfs.remove_all(&it.slot).is_ok() {
            n += 1;
        }
    }
    n
}

fn ago(t: u64) -> String {
    let d = now().saturating_sub(t);
    match d {
        0..=119 => "just now".into(),
        120..=7199 => format!("{} minutes ago", d / 60),
        7200..=172_799 => format!("{} hours ago", d / 3600),
        _ => format!("{} days ago", d / 86400),
    }
}

const T_EMPTY: u32 = 1;
const T_RESTORE: u32 = 1000; // + row
const T_DELETE: u32 = 5000; // + row

/// The Recycle Bin window.
pub struct RecycleBin {
    hits: Hits,
    hover: Option<u32>,
    scroll: i32,
    rows: Vec<Item>,
    at: Option<u64>,
}

impl RecycleBin {
    pub fn new() -> Self {
        RecycleBin { hits: Hits::default(), hover: None, scroll: 0, rows: Vec::new(), at: None }
    }
}

impl App for RecycleBin {
    fn id(&self) -> AppId {
        AppId::RecycleBin
    }
    fn default_size(&self) -> (i32, i32) {
        (820, 560)
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        if self.at != Some(sys.vfs.version) {
            self.rows = items(sys);
            self.at = Some(sys.vfs.version);
        }
        cv.fill(r, th.surface);
        let x = r.x + 20;
        let w = r.w - 40;
        let total: u64 = self.rows.iter().map(|i| i.size).sum();
        let head = match self.rows.len() {
            0 => "The Recycle Bin is empty".to_string(),
            1 => format!("1 item  ·  {}", fs::human_size(total)),
            n => format!("{n} items  ·  {}", fs::human_size(total)),
        };
        font::draw(cv, x, r.y + 18, &head, th.text, Style::Title);
        let note = if enabled() {
            format!("Deleted files stay here for {KEEP_DAYS} days on the drive they were on, then they're deleted for good.")
        } else {
            "Files you delete are deleted permanently. Settings > Files > When you delete files can send them here instead.".into()
        };
        font::draw_fit(cv, x, r.y + 52, &note, th.dim, Style::Body, w);
        if !self.rows.is_empty() {
            let b = Rect::new(r.right() - 20 - 170, r.y + 14, 170, 34);
            self.hits.add(b, T_EMPTY);
            widgets::button(cv, th, b, "Empty Recycle Bin", false, self.hover == Some(T_EMPTY));
        }
        let list = Rect::new(r.x, r.y + 84, r.w, r.h - 84);
        let old = cv.clip();
        cv.set_clip(list.intersect(&old));
        let mut y = list.y + 6 - self.scroll;
        for (i, it) in self.rows.iter().enumerate() {
            let row = Rect::new(x, y, w, 56);
            cv.round_rect(row, th.radius.min(8), th.surface2, 255);
            icons::draw(cv, if it.is_dir { Icon::Folder } else { Icon::File }, Rect::new(row.x + 12, row.y + 14, 28, 28), if it.is_dir { 0xF5C451 } else { th.accent });
            let left = KEEP_DAYS.saturating_sub(now().saturating_sub(it.deleted) / 86400);
            let bw = 92 + 8 + 160;
            font::draw_fit(cv, row.x + 52, row.y + 8, &it.name, th.text, Style::Bold, row.w - 52 - bw - 20);
            let sub = format!("From {}  ·  deleted {}  ·  {}  ·  gone in {left} days", fs::parent(&it.origin), ago(it.deleted), fs::human_size(it.size));
            font::draw_fit(cv, row.x + 52, row.y + 30, &sub, th.dim, Style::Small, row.w - 52 - bw - 20);
            let b1 = Rect::new(row.right() - 12 - 160 - 8 - 92, row.y + 12, 92, 32);
            let b2 = Rect::new(row.right() - 12 - 160, row.y + 12, 160, 32);
            self.hits.add(b1, T_RESTORE + i as u32);
            self.hits.add(b2, T_DELETE + i as u32);
            widgets::button(cv, th, b1, "Restore", true, self.hover == Some(T_RESTORE + i as u32));
            widgets::button(cv, th, b2, "Delete for good", false, self.hover == Some(T_DELETE + i as u32));
            y += 64;
        }
        let content = (self.rows.len() as i32) * 64 + 12;
        cv.set_clip(old);
        self.scroll = self.scroll.clamp(0, (content - list.h).max(0));
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Wheel { lines, .. } => {
                self.scroll -= lines * 32;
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
                    Some(T_EMPTY) => {
                        let n = self.rows.len();
                        sys.actions.push(super::Action::Prompt {
                            title: "Empty the Recycle Bin?".into(),
                            body: format!("{n} item(s) will be deleted for good. This can't be undone."),
                            buttons: alloc::vec![("Empty".into(), super::Action::EmptyRecycleBin), ("Cancel".into(), super::Action::Nothing)],
                        });
                    }
                    Some(t) if (T_RESTORE..T_DELETE).contains(&t) => {
                        if let Some(it) = self.rows.get((t - T_RESTORE) as usize).cloned() {
                            match restore(sys, &it) {
                                Ok(dest) => sys.notify("Restored", &dest, Level::Success),
                                Err(e) => sys.notify("Couldn't restore", &e.msg(), Level::Warning),
                            }
                        }
                    }
                    Some(t) if t >= T_DELETE => {
                        if let Some(it) = self.rows.get((t - T_DELETE) as usize).cloned() {
                            if let Err(e) = sys.vfs.remove_all(&it.slot) {
                                sys.notify("Couldn't delete", &e.msg(), Level::Warning);
                            }
                        }
                    }
                    _ => {}
                }
                true
            }
            _ => false,
        }
    }

    fn key(&mut self, _k: KeyEvent, _sys: &mut Sys) -> bool {
        false
    }
}
