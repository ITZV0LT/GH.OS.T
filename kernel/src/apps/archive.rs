//! Archive Manager: browse and safely extract archives.

use super::{App, AppId, Level, Mouse, Sys};
use crate::formats::{self, ArchiveReader};
use crate::fs;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::input::{Key, KeyEvent};
use crate::settings;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

const T_EXTRACT_ALL: u32 = 1;
const T_EXTRACT_SEL: u32 = 2;
const T_ROW: u32 = 100;

pub fn supported(data: &[u8]) -> bool {
    formats::ARCHIVE_HANDLERS.iter().any(|h| (h.detect)(data))
}

pub struct ArchiveManager {
    path: Option<String>,
    arc: Option<Box<dyn ArchiveReader>>,
    error: Option<String>,
    sel: Option<usize>,
    scroll: i32,
    hits: Hits,
    hover: Option<u32>,
    packed_size: u64,
}

impl ArchiveManager {
    pub fn new(path: Option<String>, sys: &mut Sys) -> Self {
        let mut a = ArchiveManager { path: None, arc: None, error: None, sel: None, scroll: 0, hits: Hits::default(), hover: None, packed_size: 0 };
        if let Some(p) = path {
            match sys.vfs.read(&p) {
                Ok(d) => {
                    a.packed_size = d.len() as u64;
                    match formats::open_archive(d) {
                        Ok(arc) => a.arc = Some(arc),
                        Err(e) => a.error = Some(e),
                    }
                }
                Err(e) => a.error = Some(e.msg()),
            }
            a.path = Some(p);
        }
        a
    }

    fn extract(&mut self, only: Option<usize>, sys: &mut Sys) {
        let (Some(arc), Some(path)) = (&self.arc, &self.path) else { return };
        let base_dir = fs::parent(path);
        let stem = {
            let n = fs::file_name(path);
            let n = n.strip_suffix(".gz").unwrap_or(n);
            match n.rfind('.') {
                Some(i) if i > 0 => String::from(&n[..i]),
                _ => format!("{n} (extracted)"),
            }
        };
        // If everything sits under one top-level folder, don't nest it inside another one.
        let roots: Vec<String> = arc.entries().iter().filter_map(|e| formats::safe_path(&e.path)).map(|p| String::from(p.split('/').next().unwrap_or(""))).collect();
        let single_root = !roots.is_empty() && roots.iter().all(|r| *r == roots[0]) && arc.entries().iter().any(|e| e.is_dir);
        let dest = if settings::get("arc_extract_to") == 1 || single_root { base_dir } else { fs::join(&base_dir, &stem) };
        let (_, ro, _) = sys.vfs.fs_info(&dest);
        if ro {
            return sys.notify("Can't extract here", "The destination is read-only.", Level::Warning);
        }
        let ratio = settings::get("arc_bomb_ratio") as u64;
        let budget = (self.packed_size.max(1) * ratio).max(1 << 20) as usize;
        let mut written = 0usize;
        let (mut ok, mut skipped, mut blocked) = (0, 0, 0);
        let preserve = settings::on("arc_preserve_paths");
        for (i, e) in arc.entries().iter().enumerate() {
            if only.is_some_and(|o| o != i) {
                continue;
            }
            let Some(rel) = formats::safe_path(&e.path) else {
                if settings::on("arc_path_traversal") {
                    crate::klog!("archive: blocked unsafe path {}", e.path);
                    blocked += 1;
                    continue;
                }
                skipped += 1;
                continue;
            };
            let rel = if preserve { rel } else { String::from(fs::file_name(&rel)) };
            let target = fs::join(&dest, &rel);
            if e.is_dir {
                sys.vfs.mkdir_all(&target);
                continue;
            }
            if e.method == "symlink" || e.method == "hardlink" {
                skipped += 1;
                continue;
            }
            let data = match arc.read(i, budget.saturating_sub(written)) {
                Ok(d) => d,
                Err(err) => {
                    sys.notify("Extraction stopped", &format!("{}: {err}", e.path), Level::Warning);
                    break;
                }
            };
            written += data.len();
            if settings::on("arc_scan") && !crate::watchdog::scan(&target, &data).is_empty() {
                let f = &crate::watchdog::scan(&target, &data)[0];
                if f.severity >= crate::watchdog::Severity::Medium {
                    crate::watchdog::STATS.lock().threats += 1;
                    sys.notify("Watchdog blocked a file", &format!("{}: {}", e.path, f.rule), Level::Danger);
                    blocked += 1;
                    continue;
                }
            }
            sys.vfs.mkdir_all(&fs::parent(&target));
            let mut final_target = target.clone();
            if sys.vfs.exists(&target) {
                match settings::get("arc_overwrite") {
                    1 => {
                        skipped += 1;
                        continue;
                    }
                    2 => {}
                    _ => {
                        let mut n = 2;
                        while sys.vfs.exists(&final_target) {
                            final_target = format!("{target} ({n})");
                            n += 1;
                        }
                    }
                }
            }
            match sys.vfs.write(&final_target, &data) {
                Ok(()) => ok += 1,
                Err(err) => {
                    sys.notify("Write failed", &err.msg(), Level::Warning);
                    break;
                }
            }
        }
        let msg = format!("{ok} extracted, {skipped} skipped, {blocked} blocked -> {dest}");
        sys.notify("Extraction finished", &msg, if blocked > 0 { Level::Warning } else { Level::Success });
        sys.actions.push(super::Action::Open(AppId::Explorer, Some(dest)));
    }
}

impl App for ArchiveManager {
    fn id(&self) -> AppId {
        AppId::ArchiveManager
    }
    fn title(&self) -> String {
        match &self.path {
            Some(p) => format!("{} - Archive Manager", fs::file_name(p)),
            None => "Archive Manager".into(),
        }
    }
    fn default_size(&self) -> (i32, i32) {
        (920, 620)
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, _sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        let x = r.x + 20;
        let w = r.w - 40;
        let Some(arc) = &self.arc else {
            let mut y = r.y + 24;
            icons::draw(cv, Icon::Archive, Rect::new(x, y, 48, 48), th.accent);
            font::draw_fit(cv, x + 64, y + 4, "Archive Manager", th.text, Style::Title, w - 64);
            font::draw_fit(cv, x + 64, y + 30, "Open an archive from File Explorer to browse or extract it.", th.dim, Style::Body, w - 64);
            y += 80;
            if let Some(e) = &self.error {
                y += font::draw_wrapped(cv, x, y, e, th.warn, Style::Bold, w) + 14;
            }
            font::draw(cv, x, y, "Installed format handlers", th.text, Style::Bold);
            y += 28;
            for h in formats::ARCHIVE_HANDLERS {
                widgets::pill(cv, x, y, "installed", th.on_accent, th.ok);
                font::draw_fit(cv, x + 100, y + 2, h.name, th.text, Style::Body, w - 100);
                y += 28;
            }
            for p in formats::PLANNED_ARCHIVES {
                widgets::pill(cv, x, y, "planned", th.text, th.hover);
                font::draw_fit(cv, x + 100, y + 2, p, th.dim, Style::Body, w - 100);
                y += 28;
            }
            return;
        };
        // header
        let total: u64 = arc.entries().iter().map(|e| e.size).sum();
        let files = arc.entries().iter().filter(|e| !e.is_dir).count();
        font::draw_fit(cv, x, r.y + 16, &format!("{} archive  ·  {} files  ·  {} unpacked", arc.format(), files, fs::human_size(total)), th.text, Style::Bold, w);
        let ratio = if self.packed_size > 0 { total as f64 / self.packed_size as f64 } else { 0.0 };
        font::draw_fit(cv, x, r.y + 38, &format!("Packed {}  ·  ratio {:.1}x", fs::human_size(self.packed_size), ratio), th.dim, Style::Body, w);
        let mut bx = r.right() - 20;
        for (tag, label, primary) in [(T_EXTRACT_SEL, "Extract selected", false), (T_EXTRACT_ALL, "Extract all", true)] {
            let bw = font::width(label, Style::Bold) + 30;
            bx -= bw;
            let b = Rect::new(bx, r.y + 14, bw, 36);
            self.hits.add(b, tag);
            widgets::button(cv, th, b, label, primary, self.hover == Some(tag));
            bx -= 8;
        }
        let hy = r.y + 64;
        cv.hline(r.x, hy, r.w, th.border);
        for (k, h) in ["Name", "Size", "Packed", "Method"].iter().enumerate() {
            font::draw(cv, x + [32, w - 380, w - 260, w - 140][k], hy + 8, h, th.dim, Style::Bold);
        }
        let list = Rect::new(r.x, hy + 34, r.w, r.bottom() - hy - 34);
        let old = cv.set_clip(list.intersect(&cv.clip()));
        let n = arc.entries().len() as i32;
        self.scroll = self.scroll.clamp(0, (n * 30 - list.h).max(0));
        for (i, e) in arc.entries().iter().enumerate() {
            let y = list.y + i as i32 * 30 - self.scroll;
            if y + 30 < list.y || y > list.bottom() {
                continue;
            }
            let row = Rect::new(r.x + 8, y, r.w - 16, 28);
            let tag = T_ROW + i as u32;
            self.hits.add(row.intersect(&list), tag);
            if self.sel == Some(i) || self.hover == Some(tag) {
                cv.round_rect(row, 6, if self.sel == Some(i) { th.accent_soft() } else { th.hover }, 255);
            }
            let unsafe_path = formats::safe_path(&e.path).is_none();
            let icon = if e.is_dir { Icon::Folder } else { Icon::File };
            icons::draw(cv, icon, Rect::new(x + 4, y + 5, 18, 18), if unsafe_path { th.bad } else if e.is_dir { th.accent } else { th.dim });
            let ty = widgets::text_y(row, Style::Body);
            font::draw_fit(cv, x + 32, ty, &e.path, if unsafe_path { th.bad } else { th.text }, Style::Body, w - 420);
            if !e.is_dir {
                font::draw(cv, x + w - 380, ty, &fs::human_size(e.size), th.dim, Style::Body);
                font::draw(cv, x + w - 260, ty, &fs::human_size(e.packed), th.dim, Style::Body);
            }
            font::draw(cv, x + w - 140, ty, if unsafe_path { "UNSAFE PATH" } else { e.method }, if unsafe_path { th.bad } else { th.dim }, Style::Body);
        }
        cv.set_clip(old);
        widgets::scrollbar(cv, th, list, self.scroll, n * 30);
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Wheel { lines, .. } => {
                self.scroll -= lines * 30;
                true
            }
            Mouse::Down { x, y, double, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    Some(T_EXTRACT_ALL) => self.extract(None, sys),
                    Some(T_EXTRACT_SEL) => {
                        if let Some(s) = self.sel {
                            self.extract(Some(s), sys);
                        }
                    }
                    Some(t) if t >= T_ROW => {
                        let i = (t - T_ROW) as usize;
                        self.sel = Some(i);
                        if double {
                            self.extract(Some(i), sys);
                        }
                    }
                    _ => {}
                }
                true
            }
            Mouse::Up { .. } => false,
        }
    }

    fn key(&mut self, k: KeyEvent, _sys: &mut Sys) -> bool {
        let n = self.arc.as_ref().map(|a| a.entries().len()).unwrap_or(0);
        match k.key {
            Key::Down if n > 0 => self.sel = Some(self.sel.map(|s| (s + 1).min(n - 1)).unwrap_or(0)),
            Key::Up if n > 0 => self.sel = Some(self.sel.map(|s| s.saturating_sub(1)).unwrap_or(0)),
            _ => return false,
        }
        true
    }
}
