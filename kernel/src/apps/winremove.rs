//! "Remove Windows": pick what to keep from a drive with Windows on it, then delete the rest
//! (crate::winremove does the work). Opened from Disk Manager's "More" menu on that drive.

use super::{Action, App, AppId, Level, Mouse, Sys};
use crate::fs::human_size;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect, blend};
use crate::input::{Key, KeyEvent};
use crate::storage::volumes;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use crate::winremove::{self, Item, Job, STEPS};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

const T_GO: u32 = 1;
const T_SURE: u32 = 2;
const T_RECOVERY: u32 = 3;
const T_DISKS: u32 = 4;
const T_ITEM: u32 = 100;
const T_DRIVE: u32 = 10_000;

/// Looking at what's on a Windows drive (a background task; the installer uses it too).
pub struct Scan {
    pub volume: String,
    /// Records looked at, of all.
    pub progress: (u64, u64),
    pub result: Option<Result<Vec<Item>, String>>,
}

/// Start looking. `into_home`: kept profile folders will move into GH.OS.T's home.
pub fn start_scan(volume: &str, into_home: bool) -> Arc<Mutex<Scan>> {
    let scan = Arc::new(Mutex::new(Scan { volume: volume.to_string(), progress: (0, 0), result: None }));
    let (shared, id) = (scan.clone(), volume.to_string());
    crate::task::spawn("windows files", move || {
        let r = volumes::with_fs(&id, false, |fs| {
            winremove::find_items(fs, into_home, &mut |a, b| {
                shared.lock().progress = (a, b);
                crate::task::maybe_yield();
            })
        });
        match &r {
            Ok(items) => crate::klog!("winremove: {} items of the user's found", items.len()),
            Err(e) => crate::klog!("winremove: looking at the Windows drive failed: {e}"),
        }
        shared.lock().result = Some(r);
    });
    scan
}

/// "Looking at what's on C:... 40%" with a bar.
pub fn draw_scanning(cv: &mut Canvas, th: &Theme, x: i32, y: i32, w: i32, name: &str, progress: (u64, u64)) {
    let pct = (progress.0 * 100).checked_div(progress.1).unwrap_or(0);
    font::draw_fit(cv, x, y, &format!("Looking at what's on {name}... {pct}%"), th.text, Style::Body, w);
    draw_bar(cv, th, Rect::new(x, y + 34, w, 10), pct);
    font::draw_wrapped(cv, x, y + 60, "GH.OS.T reads the drive's file table once to find your folders and their sizes. Nothing is changed yet.", th.faint, Style::Body, w);
}

fn draw_bar(cv: &mut Canvas, th: &Theme, bar: Rect, pct: u64) {
    cv.round_rect(bar, 5, th.bg, 255);
    cv.round_rect(Rect::new(bar.x, bar.y, (bar.w as u64 * pct.min(100) / 100) as i32, bar.h), 5, th.accent, 255);
}

pub fn draw_tick(cv: &mut Canvas, th: &Theme, x: i32, y: i32, on: bool) -> Rect {
    let b = Rect::new(x, y, 18, 18);
    cv.round_stroke(b, 4, if on { th.accent } else { th.dim }, 255);
    if on {
        cv.round_rect(b.inset(3), 2, th.accent, 255);
    }
    b
}

/// Height of an item's row (with its note about files that are only online).
pub fn item_height(it: &Item) -> i32 {
    if it.keep && it.online_only > 0 { 60 } else { 38 }
}

/// One thing to keep or not: tick, name (and whose), size, where it goes.
pub fn draw_item(cv: &mut Canvas, th: &Theme, row: Rect, it: &Item) {
    let b = draw_tick(cv, th, row.x + 6, row.y + 9, it.keep);
    let label = if it.owner.is_empty() { it.label.clone() } else { format!("{}  ({})", it.label, it.owner) };
    let left = b.right() + 12;
    let (c2, c3) = (row.x + row.w * 45 / 100, row.x + row.w * 68 / 100);
    font::draw_fit(cv, left, row.y + 8, &label, if it.keep { th.text } else { th.dim }, Style::Bold, c2 - left - 12);
    let size = format!("{}, {} file{}", human_size(it.bytes), it.files, if it.files == 1 { "" } else { "s" });
    font::draw_fit(cv, c2, row.y + 8, &size, th.dim, Style::Body, c3 - c2 - 12);
    let to = if it.keep { it.where_to() } else { "deleted".into() };
    font::draw_fit(cv, c3, row.y + 8, &to, if it.keep { th.faint } else { th.warn }, Style::Body, row.right() - c3 - 8);
    if it.keep && it.online_only > 0 {
        let note = format!("{} of these are only in OneDrive's cloud: they can't come along (they stay in OneDrive online).", it.online_only);
        font::draw_fit(cv, left, row.y + 32, &note, th.warn, Style::Small, row.right() - left - 8);
    }
}

/// The removal running in the background.
#[derive(Default)]
struct Work {
    step: usize,
    percent: u64,
    done: Option<Result<Vec<String>, String>>,
}

pub struct RemoveWindows {
    hits: Hits,
    hover: Option<u32>,
    scroll: i32,
    /// Drives with Windows: (volume id, name and size).
    drives: Vec<(String, String)>,
    volume: Option<String>,
    name: String,
    /// Why this drive can't be changed now.
    refusal: Option<String>,
    /// GH.OS.T's home is on this drive: kept folders move into it.
    into_home: bool,
    scan: Option<Arc<Mutex<Scan>>>,
    items: Option<Vec<Item>>,
    recovery: u64,
    drop_recovery: bool,
    sure: bool,
    other: Option<String>,
    work: Option<Arc<Mutex<Work>>>,
    seen: (usize, u64),
    result: Option<Result<Vec<String>, String>>,
    /// Mount the drive again once the new partition table has been read.
    remount: bool,
}

impl RemoveWindows {
    /// `volume`: the drive to remove Windows from (None: look for one).
    pub fn new(volume: Option<String>) -> Self {
        let drives: Vec<(String, String)> = volumes::volumes()
            .iter()
            .filter(|v| v.fs_type == Some("NTFS") && volumes::with_fs(&v.id, false, |fs| Ok(winremove::has_windows(fs))).unwrap_or(false))
            .map(|v| (v.id.clone(), format!("{} ({}, {})", v.display_name(), human_size(v.part.byte_len()), v.disk_model.trim())))
            .collect();
        let mut s = RemoveWindows {
            hits: Hits::default(),
            hover: None,
            scroll: 0,
            drives,
            volume: None,
            name: String::new(),
            refusal: None,
            into_home: false,
            scan: None,
            items: None,
            recovery: 0,
            drop_recovery: true,
            sure: false,
            other: None,
            work: None,
            seen: (usize::MAX, 0),
            result: None,
            remount: false,
        };
        let pick = volume.filter(|v| s.drives.iter().any(|d| d.0 == *v)).or_else(|| if s.drives.len() == 1 { Some(s.drives[0].0.clone()) } else { None });
        if let Some(id) = pick {
            s.choose(&id);
        }
        s
    }

    fn choose(&mut self, id: &str) {
        let Some(v) = volumes::find(id) else { return };
        self.volume = Some(v.id.clone());
        self.name = v.display_name();
        self.into_home = volumes::is_data_drive(&v);
        self.refusal = v.write_refusal.clone().or_else(|| (!v.can_write).then(|| "This drive is write-protected.".to_string()));
        self.recovery = winremove::recovery_partitions(v.disk_id).iter().map(|r| r.2).sum();
        self.other = winremove::other_windows(id);
        if self.refusal.is_none() {
            self.scan = Some(start_scan(id, self.into_home));
        }
    }

    fn ready(&self) -> bool {
        self.sure && self.items.is_some() && self.work.is_none() && self.result.is_none()
    }

    fn start(&mut self, sys: &mut Sys) {
        let (Some(id), Some(items)) = (self.volume.clone(), self.items.clone()) else { return };
        if !self.ready() {
            return;
        }
        // a drive GH.OS.T doesn't live on is unmounted meanwhile (and may then grow)
        if !self.into_home && volumes::in_use(&id) {
            if let Err(e) = volumes::unmount(&mut sys.vfs, &id) {
                self.result = Some(Err(e));
                return;
            }
            self.remount = true;
        }
        crate::klog!("winremove: removing Windows from {}", self.name);
        let work = Arc::new(Mutex::new(Work::default()));
        let shared = work.clone();
        let job = Job { volume: id, items, drop_recovery: self.drop_recovery && self.recovery > 0 };
        crate::task::spawn("remove windows", move || {
            let r = winremove::run(&job, &mut |step, percent| {
                let mut w = shared.lock();
                w.step = step;
                w.percent = percent;
            });
            if let Err(e) = &r {
                crate::klog!("winremove: failed: {e}");
            }
            shared.lock().done = Some(r);
        });
        self.scroll = 0;
        self.work = Some(work);
    }

    fn tick_row(&mut self, cv: &mut Canvas, th: &Theme, x: i32, y: &mut i32, w: i32, label: &str, on: bool, tag: u32) {
        let row = Rect::new(x, *y, w, 34);
        if self.hover == Some(tag) {
            cv.round_rect(row, 6, th.hover, 255);
        }
        self.hits.add(row, tag);
        let b = draw_tick(cv, th, x + 6, *y + 8, on);
        font::draw_fit(cv, b.right() + 12, *y + 8, label, th.text, Style::Body, w - 40);
        *y += 38;
    }
}

impl App for RemoveWindows {
    fn id(&self) -> AppId {
        AppId::RemoveWindows
    }
    fn default_size(&self) -> (i32, i32) {
        (940, 720)
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        if self.items.is_none() {
            if let Some(scan) = &self.scan {
                match scan.lock().result.take() {
                    Some(Ok(items)) => self.items = Some(items),
                    Some(Err(e)) => {
                        self.refusal = Some(format!("GH.OS.T couldn't look at the drive: {e}"));
                    }
                    None => {}
                }
                if self.items.is_some() || self.refusal.is_some() {
                    self.scan = None;
                }
                return true;
            }
        }
        if let Some(work) = self.work.clone() {
            let mut w = work.lock();
            if let Some(r) = w.done.take() {
                sys.vfs.version += 1;
                match &r {
                    Ok(_) => sys.notify("Windows is removed", &format!("{} is a normal drive now.", self.name), Level::Success),
                    Err(e) => sys.notify("Windows wasn't fully removed", e, Level::Warning),
                }
                volumes::mark_dirty();
                self.result = Some(r);
                self.work = None;
                return true;
            }
            let now = (w.step, w.percent);
            let changed = now != self.seen;
            self.seen = now;
            return changed;
        }
        if self.remount && self.result.is_some() && !volumes::is_dirty() {
            self.remount = false;
            if let Some(id) = &self.volume {
                let _ = volumes::mount(&mut sys.vfs, id, true);
            }
            return true;
        }
        false
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, _sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        let x = r.x + 28;
        let w = r.w - 56;
        let foot = 70;
        let area = Rect::new(r.x, r.y, r.w, r.h - foot);
        let old = cv.set_clip(area.intersect(&cv.clip()));
        let mut y = r.y + 22 - self.scroll;
        let picking = self.items.is_some() && self.work.is_none() && self.result.is_none();
        let title = match (&self.result, &self.volume) {
            (Some(Ok(_)), _) => format!("Windows is gone from {}", self.name),
            (Some(Err(_)), _) => "Removing Windows stopped".to_string(),
            (None, Some(_)) => format!("Remove Windows from {}", self.name),
            _ => "Remove Windows".to_string(),
        };
        font::draw_fit(cv, x, y, &title, th.text, Style::Title, w);
        y += 42;
        if let Some(res) = &self.result {
            match res {
                Ok(notes) => {
                    for n in notes {
                        y += font::draw_wrapped(cv, x, y, n, th.dim, Style::Body, w) + 8;
                    }
                }
                Err(e) => {
                    y += font::draw_wrapped(cv, x, y, e, th.bad, Style::Bold, w) + 8;
                    y += font::draw_wrapped(cv, x, y, "What you kept is still there. You can close this and try again from Disk Manager.", th.dim, Style::Body, w) + 8;
                }
            }
        } else if let Some(work) = &self.work {
            let (step, pct) = {
                let k = work.lock();
                (k.step, k.percent)
            };
            for (i, s) in STEPS.iter().enumerate() {
                let (c, mark) = match i.cmp(&step) {
                    core::cmp::Ordering::Less => (th.ok, "done".to_string()),
                    core::cmp::Ordering::Equal if pct > 0 => (th.accent, format!("working... {pct}%")),
                    core::cmp::Ordering::Equal => (th.accent, "working...".to_string()),
                    core::cmp::Ordering::Greater => (th.faint, String::new()),
                };
                font::draw(cv, x, y, s, if i <= step { th.text } else { th.faint }, Style::Body);
                font::draw(cv, x + 380, y, &mark, c, Style::Body);
                y += 30;
            }
            draw_bar(cv, th, Rect::new(x, y + 8, w, 10), (step as u64 * 100 + pct) / STEPS.len() as u64);
            y += 34;
            y += font::draw_wrapped(cv, x, y, "Leave the computer on until this is done.", th.dim, Style::Body, w);
        } else if let Some(why) = self.refusal.clone() {
            y += font::draw_wrapped(cv, x, y, &why, th.warn, Style::Body, w);
        } else if self.volume.is_none() {
            let text = if self.drives.is_empty() { "No drive with Windows on it was found. A drive encrypted with BitLocker has to be unlocked in Disk Manager first." } else { "Windows is on more than one drive. Which one should go?" };
            y += font::draw_wrapped(cv, x, y, text, th.dim, Style::Body, w) + 14;
            for (k, (_, label)) in self.drives.iter().enumerate() {
                let row = Rect::new(x, y, w, 46);
                let tag = T_DRIVE + k as u32;
                self.hits.add(row, tag);
                cv.round_rect(row, th.radius.min(8), if self.hover == Some(tag) { th.hover } else { th.surface2 }, 255);
                icons::draw(cv, Icon::Disk, Rect::new(row.x + 14, row.y + 11, 24, 24), th.accent);
                font::draw_fit(cv, row.x + 52, row.y + 14, label, th.text, Style::Bold, row.w - 66);
                y += 54;
            }
        } else if let Some(items) = self.items.clone() {
            let what = if self.into_home { "Ticked folders move into your GH.OS.T home (it's on this drive, so that takes no time)." } else { "Ticked folders stay where they are on the drive." };
            y += font::draw_wrapped(cv, x, y, &format!("{what} Everything else is deleted for good: the Windows folder, programs, their settings, the page file, anything not ticked."), th.dim, Style::Body, w) + 14;
            if items.is_empty() {
                font::draw(cv, x, y, "No files of your own were found on this drive.", th.faint, Style::Body);
                y += 34;
            }
            for (k, it) in items.iter().enumerate() {
                let tag = T_ITEM + k as u32;
                let row = Rect::new(x, y, w, item_height(it) - 2);
                if self.hover == Some(tag) {
                    cv.round_rect(row, 6, th.hover, 255);
                }
                self.hits.add(row, tag);
                draw_item(cv, th, row, it);
                y += item_height(it);
            }
            y += 8;
            cv.hline(x, y, w, th.border);
            y += 10;
            if let Some(o) = self.other.clone() {
                y += font::draw_wrapped(cv, x, y, &format!("{o} has (or may have) Windows too: the start files, boot menu and recovery partition stay for it."), th.warn, Style::Body, w) + 8;
            } else if self.recovery > 0 {
                let label = format!("Also delete Windows' recovery partition ({})", human_size(self.recovery));
                self.tick_row(cv, th, x, &mut y, w, &label, self.drop_recovery, T_RECOVERY);
            }
            if volumes::install_value("data").is_none() {
                let note = Rect::new(x, y, w, 64);
                cv.round_rect(note, th.radius.min(8), blend(th.surface2, th.warn, 30), 255);
                icons::draw(cv, Icon::Shield, Rect::new(note.x + 14, note.y + 19, 26, 26), th.warn);
                font::draw_wrapped(cv, note.x + 54, note.y + 12, "GH.OS.T isn't installed on this PC: afterwards it won't start without this USB stick. \"Replace Windows\" in the installer does both.", th.text, Style::Body, note.w - 70);
                y += 74;
            }
            self.tick_row(cv, th, x, &mut y, w, "I understand that Windows and everything I didn't tick will be deleted", self.sure, T_SURE);
        } else {
            let p = self.scan.as_ref().map(|s| s.lock().progress).unwrap_or((0, 0));
            draw_scanning(cv, th, x, y, w, &self.name, p);
            y += 120;
        }
        cv.set_clip(old);
        let content = y + self.scroll - r.y + 16;
        self.scroll = self.scroll.clamp(0, (content - area.h).max(0));
        widgets::scrollbar(cv, th, area, self.scroll, content);

        // the footer covers rows scrolled under it
        let fy = area.bottom();
        cv.fill(Rect::new(r.x, fy, r.w, foot), th.surface);
        cv.hline(r.x, fy, r.w, th.border);
        self.hits.add(Rect::new(r.x, fy, r.w, foot), 0);
        if picking {
            let kept: u64 = self.items.iter().flatten().filter(|i| i.keep).map(|i| i.bytes).sum();
            font::draw_fit(cv, x, fy + 26, &format!("Keeping {} of your files", human_size(kept)), th.dim, Style::Body, w - 200);
            let b = Rect::new(r.right() - 28 - 170, fy + 16, 170, 38);
            self.hits.add(b, T_GO);
            widgets::button(cv, th, b, "Remove Windows", self.ready(), self.hover == Some(T_GO));
        } else if self.work.is_none() {
            let b = Rect::new(r.right() - 28 - 170, fy + 16, 170, 38);
            self.hits.add(b, T_DISKS);
            widgets::button(cv, th, b, "Disk Manager", false, self.hover == Some(T_DISKS));
        }
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Wheel { lines, .. } => {
                self.scroll -= lines * 40;
                true
            }
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Down { x, y, right: false, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    // (not confirmed yet: show the box to tick, at the end of the list)
                    Some(T_GO) if !self.sure => self.scroll = i32::MAX / 2,
                    Some(T_GO) => self.start(sys),
                    Some(T_SURE) => self.sure = !self.sure,
                    Some(T_RECOVERY) => self.drop_recovery = !self.drop_recovery,
                    Some(T_DISKS) => sys.actions.push(Action::Open(AppId::DiskManager, None)),
                    Some(t) if t >= T_DRIVE => {
                        if let Some((id, _)) = self.drives.get((t - T_DRIVE) as usize).cloned() {
                            self.choose(&id);
                        }
                    }
                    Some(t) if t >= T_ITEM => {
                        if let Some(i) = self.items.as_mut().and_then(|v| v.get_mut((t - T_ITEM) as usize)) {
                            i.keep = !i.keep;
                            self.sure = false; // what it confirms just changed
                        }
                    }
                    _ => return false,
                }
                true
            }
            _ => false,
        }
    }

    fn key(&mut self, k: KeyEvent, _sys: &mut Sys) -> bool {
        match k.key {
            Key::Down => self.scroll += 40,
            Key::Up => self.scroll -= 40,
            _ => return false,
        }
        true
    }
}
