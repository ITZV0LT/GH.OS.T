//! File Explorer: simple layout, content-aware details, Watchdog-checked opening.

use super::{Action, App, AppId, AskThen, Clip, Level, Mouse, Sys, fileops};
use crate::ui::menu::MenuItem;
use crate::fs::{self, magic};
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::input::{Key, KeyEvent};
use crate::settings;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

const T_BACK: u32 = 1;
const T_FWD: u32 = 2;
const T_UP: u32 = 3;
const T_REFRESH: u32 = 4;
const T_FILTER: u32 = 5;
const T_CMD: u32 = 10;
const T_CRUMB: u32 = 50;
const T_COL: u32 = 70;
const T_SIDE: u32 = 100;
const T_ROW: u32 = 1000;

const COMMANDS: &[&str] = &["New folder", "New file", "Cut", "Copy", "Paste", "Rename", "Delete", "Compress to ZIP"];

const SIDEBAR: &[(&str, &str, Icon)] = &[
    ("Home", "/home/ghost", Icon::Home),
    ("Desktop", "/home/ghost/Desktop", Icon::Monitor),
    ("Documents", "/home/ghost/Documents", Icon::Text),
    ("Downloads", "/home/ghost/Downloads", Icon::Folder),
    ("Pictures", "/home/ghost/Pictures", Icon::Image),
    ("Music", "/home/ghost/Music", Icon::Folder),
    ("", "", Icon::Folder),
    ("This PC", "/", Icon::Monitor),
    ("Drives", "/mnt", Icon::Disk),
    ("System", "/system", Icon::Chip),
    ("Quarantine", "/system/watchdog/quarantine", Icon::Shield),
];

struct Row {
    name: String,
    is_dir: bool,
    size: u64,
    modified: u64,
    kind: String,
    category: magic::Category,
    warn: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
enum EditMode {
    NewFolder,
    NewFile,
    Rename(String),
}

pub struct Explorer {
    path: String,
    back: Vec<String>,
    fwd: Vec<String>,
    rows: Vec<Row>,
    sel: Option<usize>,
    scroll: i32,
    hits: Hits,
    hover: Option<u32>,
    filter: String,
    filter_focus: bool,
    edit: Option<(EditMode, String)>,
    seen_gen: u64,
    seen_settings: u64,
    list_rect: Rect,
    row_h: i32,
    /// Mounted drives shown under "Drives" in the sidebar.
    drives: Vec<(String, String)>,
}

pub fn category_icon(c: magic::Category, is_dir: bool) -> Icon {
    use magic::Category::*;
    if is_dir {
        return Icon::Folder;
    }
    match c {
        Folder => Icon::Folder,
        Text | Document => Icon::Text,
        Image => Icon::Image,
        Archive => Icon::Archive,
        Executable => Icon::Chip,
        DiskImage | Filesystem => Icon::Disk,
        Encrypted => Icon::Lock,
        _ => Icon::File,
    }
}

/// Format a file timestamp (seconds since 1970, hardware-clock time).
pub fn fmt_time(secs: u64) -> String {
    if secs == 0 {
        return "-".into();
    }
    let off = crate::tz::display_offset();
    let t = crate::drivers::rtc::from_epoch(secs as i64, off);
    format!("{} {:02}:{:02}", crate::ui::format_date(&t), t.hour, t.minute)
}

/// Format a moment given as milliseconds of uptime.
pub fn fmt_uptime(ms: u64) -> String {
    let off = crate::tz::display_offset();
    let t = crate::drivers::rtc::at(ms, off);
    format!("{} {:02}:{:02}", crate::ui::format_date(&t), t.hour, t.minute)
}

impl Explorer {
    pub fn new(arg: Option<String>, sys: &mut Sys) -> Self {
        let start = arg.unwrap_or_else(|| match settings::get("explorer_start") {
            1 => "/".into(),
            2 if !sys.last_explorer_dir.is_empty() => sys.last_explorer_dir.clone(),
            _ => "/home/ghost".into(),
        });
        let mut e = Explorer {
            path: fs::normalize(&start),
            back: Vec::new(),
            fwd: Vec::new(),
            rows: Vec::new(),
            sel: None,
            scroll: 0,
            hits: Hits::default(),
            hover: None,
            filter: String::new(),
            filter_focus: false,
            edit: None,
            seen_gen: u64::MAX,
            seen_settings: 0,
            list_rect: Rect::default(),
            row_h: 30,
            drives: Vec::new(),
        };
        e.reload(sys);
        e
    }

    fn reload(&mut self, sys: &mut Sys) {
        let selected_name = self.sel.and_then(|i| self.rows.get(i)).map(|r| r.name.clone());
        self.seen_gen = sys.vfs.version;
        self.seen_settings = settings::generation();
        let list = match sys.vfs.list(&self.path) {
            Ok(l) => l,
            Err(_) => {
                self.path = "/".into();
                sys.vfs.list("/").unwrap_or_default()
            }
        };
        let show_hidden = settings::on("show_hidden");
        let by_content = settings::on("content_type");
        let mut rows: Vec<Row> = Vec::new();
        for e in list {
            if !show_hidden && e.name.starts_with('.') {
                continue;
            }
            let p = fs::join(&self.path, &e.name);
            let (kind, category, warn) = if e.is_dir {
                ("Folder".to_string(), magic::Category::Folder, None)
            } else if by_content {
                let data = sys.vfs.read(&p).unwrap_or_default();
                let head = &data[..data.len().min(70_000)];
                let t = magic::identify_named(&e.name, head);
                let warn = if settings::on("wd_mismatch") { magic::mismatch(&e.name, &t) } else { None };
                (t.name.to_string(), t.category, warn)
            } else {
                let k = fs::extension(&e.name).map(|x| format!("{} file", x.to_uppercase())).unwrap_or_else(|| "File".into());
                (k, magic::Category::Data, None)
            };
            rows.push(Row { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.modified, kind, category, warn });
        }
        let desc = settings::on("sort_desc");
        let sort = settings::get("sort_by");
        rows.sort_by(|a, b| {
            let o = match sort {
                1 => a.size.cmp(&b.size),
                2 => a.kind.cmp(&b.kind),
                3 => a.modified.cmp(&b.modified),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            if desc { o.reverse() } else { o }
        });
        if settings::on("folders_first") {
            rows.sort_by(|a, b| b.is_dir.cmp(&a.is_dir));
        }
        self.rows = rows;
        self.sel = selected_name.and_then(|n| self.rows.iter().position(|r| r.name == n));
    }

    fn visible(&self) -> Vec<usize> {
        let f = self.filter.to_lowercase();
        (0..self.rows.len()).filter(|&i| f.is_empty() || self.rows[i].name.to_lowercase().contains(&f)).collect()
    }

    fn navigate(&mut self, path: &str, sys: &mut Sys) {
        let p = fs::normalize(path);
        if !sys.vfs.is_dir(&p) {
            sys.notify("Folder not found", &p, Level::Warning);
            return;
        }
        if p != self.path {
            self.back.push(core::mem::replace(&mut self.path, p));
            self.fwd.clear();
        }
        sys.last_explorer_dir = self.path.clone();
        self.after_nav(sys);
    }

    fn after_nav(&mut self, sys: &mut Sys) {
        self.sel = None;
        self.scroll = 0;
        self.filter.clear();
        self.edit = None;
        self.reload(sys);
    }

    fn item_menu(&self, i: usize, sys: &Sys) -> Vec<MenuItem> {
        use crate::fs::magic::Category;
        let rw = &self.rows[i];
        let p = fs::join(&self.path, &rw.name);
        let (_, ro, _) = sys.vfs.fs_info(&self.path);
        let mut v = Vec::new();
        if rw.is_dir {
            v.push(MenuItem::new("Open", Action::Open(AppId::Explorer, Some(p.clone()))).icon(Icon::Folder).hint("Enter"));
            v.push(MenuItem::new("Open in Terminal", Action::Open(AppId::Terminal, Some(p.clone()))).icon(Icon::Terminal));
            v.push(MenuItem::new("Paste into folder", Action::Paste(p.clone())).enabled(sys.clipboard.is_some() && !ro));
        } else {
            v.push(MenuItem::new("Open", Action::OpenPath(p.clone())).icon(category_icon(rw.category, false)).hint("Enter"));
            v.push(MenuItem::sub("Open with", alloc::vec![
                MenuItem::new("Text Editor", Action::Open(AppId::Editor, Some(p.clone()))).icon(Icon::Text),
                MenuItem::new("Image Viewer", Action::Open(AppId::ImageViewer, Some(p.clone()))).icon(Icon::Image),
                MenuItem::new("Archive Manager", Action::Open(AppId::ArchiveManager, Some(p.clone()))).icon(Icon::Archive),
            ]));
            if rw.category == Category::Archive {
                v.push(MenuItem::new("Extract here", Action::ExtractHere(p.clone())).icon(Icon::Archive).enabled(!ro));
            }
            if rw.category == Category::Image {
                v.push(MenuItem::new("Set as desktop background", Action::SetWallpaper(p.clone())).icon(Icon::Image));
            }
        }
        v.push(MenuItem::sep());
        v.push(MenuItem::new("Cut", Action::Clipboard(p.clone(), true)).hint("Ctrl+X").enabled(!ro));
        v.push(MenuItem::new("Copy", Action::Clipboard(p.clone(), false)).hint("Ctrl+C"));
        v.push(MenuItem::new("Rename", Action::Ask { title: "Rename".into(), body: "New name:".into(), initial: rw.name.clone(), ok: "Rename".into(), then: AskThen::Rename(p.clone()) }).hint("F2").enabled(!ro));
        v.push(MenuItem::new("Delete", Action::Prompt {
            title: "Delete this item?".into(),
            body: format!("\"{}\" will be permanently deleted.", rw.name),
            buttons: alloc::vec![("Delete".into(), Action::DeletePaths(alloc::vec![p.clone()])), ("Cancel".into(), Action::Nothing)],
        }).hint("Del").enabled(!ro));
        v.push(MenuItem::sep());
        v.push(MenuItem::new("Compress to ZIP", Action::Compress(p.clone())).icon(Icon::Archive).enabled(!ro));
        let mut send = alloc::vec![MenuItem::new("Desktop (create shortcut)", Action::CreateLink { target: p.clone(), dir: fileops::DESKTOP.into() }).icon(Icon::Monitor)];
        if !rw.is_dir {
            send.push(MenuItem::new("Desktop (copy the file)", Action::SendToDesktop(p.clone())).icon(Icon::File));
        }
        send.push(MenuItem::new("Compressed (zipped) folder", Action::Compress(p.clone())).icon(Icon::Archive).enabled(!ro));
        v.push(MenuItem::sub("Send to", send));
        v.push(MenuItem::new("Scan with Watchdog", Action::Scan(p)).icon(Icon::Shield));
        v
    }

    fn background_menu(&self, sys: &Sys) -> Vec<MenuItem> {
        let (_, ro, _) = sys.vfs.fs_info(&self.path);
        let view = settings::get("explorer_view");
        let sort = settings::get("sort_by");
        let dir = self.path.clone();
        alloc::vec![
            MenuItem::sub("View", alloc::vec![
                MenuItem::new("Details", Action::SetSetting("explorer_view", 0)).checked(view == 0),
                MenuItem::new("List", Action::SetSetting("explorer_view", 1)).checked(view == 1),
                MenuItem::sep(),
                MenuItem::new("Hidden files", Action::SetSetting("show_hidden", !settings::on("show_hidden") as i32)).checked(settings::on("show_hidden")),
                MenuItem::new("File extensions", Action::SetSetting("show_ext", !settings::on("show_ext") as i32)).checked(settings::on("show_ext")),
            ]),
            MenuItem::sub("Sort by", alloc::vec![
                MenuItem::new("Name", Action::SetSetting("sort_by", 0)).checked(sort == 0),
                MenuItem::new("Size", Action::SetSetting("sort_by", 1)).checked(sort == 1),
                MenuItem::new("Type", Action::SetSetting("sort_by", 2)).checked(sort == 2),
                MenuItem::new("Date modified", Action::SetSetting("sort_by", 3)).checked(sort == 3),
                MenuItem::sep(),
                MenuItem::new("Descending", Action::SetSetting("sort_desc", !settings::on("sort_desc") as i32)).checked(settings::on("sort_desc")),
                MenuItem::new("Folders first", Action::SetSetting("folders_first", !settings::on("folders_first") as i32)).checked(settings::on("folders_first")),
            ]),
            MenuItem::new("Refresh", Action::SetSetting("sort_by", sort)).icon(Icon::Restart).hint("F5"),
            MenuItem::sep(),
            MenuItem::sub("New", alloc::vec![
                MenuItem::new("Folder", Action::Ask { title: "New folder".into(), body: "Name of the new folder:".into(), initial: "New folder".into(), ok: "Create".into(), then: AskThen::NewFolder(dir.clone()) }).icon(Icon::Folder).enabled(!ro),
                MenuItem::new("Text document", Action::Ask { title: "New text document".into(), body: "Name of the new file:".into(), initial: "New text document.txt".into(), ok: "Create".into(), then: AskThen::NewFile(dir.clone()) }).icon(Icon::Text).enabled(!ro),
            ]),
            MenuItem::new("Paste", Action::Paste(dir.clone())).hint("Ctrl+V").enabled(sys.clipboard.is_some() && !ro),
            MenuItem::sep(),
            MenuItem::new("Open in Terminal", Action::Open(AppId::Terminal, Some(dir.clone()))).icon(Icon::Terminal),
            MenuItem::new("Add this folder to desktop", Action::CreateLink { target: dir.clone(), dir: fileops::DESKTOP.into() }).icon(Icon::Monitor),
            MenuItem::new("Scan folder with Watchdog", Action::Scan(dir)).icon(Icon::Shield),
        ]
    }

    fn selected_path(&self) -> Option<String> {
        self.sel.map(|i| fs::join(&self.path, &self.rows[i].name))
    }

    fn open_row(&mut self, i: usize, sys: &mut Sys) {
        let p = fs::join(&self.path, &self.rows[i].name);
        if self.rows[i].is_dir {
            self.navigate(&p, sys);
        } else {
            sys.open_file(&p);
        }
    }

    fn unique_name(sys: &Sys, dir: &str, name: &str) -> String {
        if !sys.vfs.exists(&fs::join(dir, name)) {
            return name.into();
        }
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name, ""),
        };
        for n in 2..1000 {
            let cand = format!("{stem} ({n}){ext}");
            if !sys.vfs.exists(&fs::join(dir, &cand)) {
                return cand;
            }
        }
        name.into()
    }

    fn command(&mut self, i: usize, sys: &mut Sys) {
        let (ro, _) = {
            let (_, ro, mp) = sys.vfs.fs_info(&self.path);
            (ro, mp)
        };
        let needs_write = matches!(i, 0 | 1 | 2 | 4 | 5 | 6 | 7);
        if ro && needs_write {
            sys.notify("Read-only location", "This filesystem is mounted read-only.", Level::Warning);
            return;
        }
        match i {
            0 => self.edit = Some((EditMode::NewFolder, "New folder".into())),
            1 => self.edit = Some((EditMode::NewFile, "New text file.txt".into())),
            2 | 3 => {
                if let Some(p) = self.selected_path() {
                    sys.clipboard = Some(if i == 2 { Clip::Cut(p) } else { Clip::Copy(p) });
                }
            }
            4 => self.paste(sys),
            5 => {
                if let Some(s) = self.sel {
                    let n = self.rows[s].name.clone();
                    self.edit = Some((EditMode::Rename(n.clone()), n));
                }
            }
            6 => self.delete(sys),
            7 => self.compress(sys),
            _ => {}
        }
    }

    /// Pack the selected file or folder into "<name>.zip" next to it.
    fn compress(&mut self, sys: &mut Sys) {
        let Some(src) = self.selected_path() else { return };
        let base = fs::file_name(&src).to_string();
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let mut stack = alloc::vec![(src.clone(), base.clone())];
        while let Some((path, rel)) = stack.pop() {
            if sys.vfs.is_dir(&path) {
                files.push((format!("{rel}/"), Vec::new()));
                for e in sys.vfs.list(&path).unwrap_or_default() {
                    stack.push((fs::join(&path, &e.name), format!("{rel}/{}", e.name)));
                }
            } else if let Ok(d) = sys.vfs.read(&path) {
                files.push((rel, d));
            }
        }
        let zip = crate::formats::zip::write(&files);
        let name = Self::unique_name(sys, &self.path, &format!("{base}.zip"));
        match sys.vfs.write(&fs::join(&self.path, &name), &zip) {
            Ok(()) => sys.notify("Compressed", &format!("{name} ({})", fs::human_size(zip.len() as u64)), Level::Success),
            Err(e) => sys.notify("Compress failed", &e.msg(), Level::Warning),
        }
    }

    fn paste(&mut self, sys: &mut Sys) {
        let Some(clip) = sys.clipboard.clone() else { return };
        let (src, cut) = match clip {
            Clip::Copy(p) => (p, false),
            Clip::Cut(p) => (p, true),
        };
        let name = Self::unique_name(sys, &self.path, fs::file_name(&src));
        let dest = fs::join(&self.path, &name);
        if dest.starts_with(&format!("{src}/")) {
            return sys.notify("Can't paste", "A folder can't be pasted inside itself.", Level::Warning);
        }
        let r = if cut { sys.vfs.rename(&src, &dest) } else { sys.vfs.copy(&src, &dest) };
        match r {
            Ok(()) => {
                if cut {
                    sys.clipboard = None;
                }
                if settings::on("notif_files") {
                    sys.notify(if cut { "Moved" } else { "Copied" }, &name, Level::Success);
                }
            }
            Err(e) => sys.notify("Paste failed", &e.msg(), Level::Warning),
        }
    }

    fn delete(&mut self, sys: &mut Sys) {
        let Some(p) = self.selected_path() else { return };
        if settings::on("confirm_delete") {
            sys.actions.push(Action::Prompt {
                title: "Delete this item?".into(),
                body: format!("\"{}\" will be permanently deleted.", fs::file_name(&p)),
                buttons: alloc::vec![("Delete".into(), Action::DeletePaths(alloc::vec![p])), ("Cancel".into(), Action::Nothing)],
            });
        } else {
            sys.actions.push(Action::DeletePaths(alloc::vec![p]));
        }
    }

    fn commit_edit(&mut self, sys: &mut Sys) {
        let Some((mode, text)) = self.edit.take() else { return };
        let name = text.trim();
        if name.is_empty() || name.contains('/') {
            return sys.notify("Invalid name", "Names can't be empty or contain '/'.", Level::Warning);
        }
        let target = fs::join(&self.path, name);
        let r = match &mode {
            EditMode::NewFolder => sys.vfs.mkdir(&target),
            EditMode::NewFile => sys.vfs.write(&target, b""),
            EditMode::Rename(old) => {
                if old == name {
                    return;
                }
                sys.vfs.rename(&fs::join(&self.path, old), &target)
            }
        };
        if let Err(e) = r {
            sys.notify("Couldn't do that", &e.msg(), Level::Warning);
        }
        self.reload(sys);
        self.sel = self.rows.iter().position(|r| r.name == name);
    }

    fn ensure_visible(&mut self) {
        let Some(s) = self.sel else { return };
        let vis = self.visible();
        let Some(pos) = vis.iter().position(|&i| i == s) else { return };
        let y = pos as i32 * self.row_h;
        let h = self.list_rect.h - 34;
        if y < self.scroll {
            self.scroll = y;
        } else if y + self.row_h > self.scroll + h {
            self.scroll = y + self.row_h - h;
        }
    }
}

impl App for Explorer {
    fn id(&self) -> AppId {
        AppId::Explorer
    }
    fn title(&self) -> String {
        let name = if self.path == "/" { "This PC" } else { fs::file_name(&self.path) };
        format!("{name} - File Explorer")
    }
    fn default_size(&self) -> (i32, i32) {
        (1100, 680)
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        if sys.vfs.version != self.seen_gen || settings::generation() != self.seen_settings {
            self.reload(sys);
            return true;
        }
        false
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        let hov = |t: u32| self.hover == Some(t);

        // ---- toolbar
        let tb = Rect::new(r.x, r.y, r.w, 48);
        let mut x = r.x + 8;
        for (tag, icon, enabled) in [
            (T_BACK, Icon::Back, !self.back.is_empty()),
            (T_FWD, Icon::Back, !self.fwd.is_empty()),
            (T_UP, Icon::Up, self.path != "/"),
            (T_REFRESH, Icon::Restart, true),
        ] {
            let b = Rect::new(x, tb.y + 8, 32, 32);
            self.hits.add(b, tag);
            if hov(tag) && enabled {
                cv.round_rect(b, 6, th.hover, 255);
            }
            let c = if enabled { th.text } else { th.faint };
            if tag == T_FWD {
                // mirrored back arrow
                let (cx, cy) = ((b.x + 16) as f32, (b.y + 16) as f32);
                cv.line(cx - 8.0, cy, cx + 8.0, cy, 1.6, c);
                cv.line(cx + 8.0, cy, cx + 1.0, cy - 7.0, 1.6, c);
                cv.line(cx + 8.0, cy, cx + 1.0, cy + 7.0, 1.6, c);
            } else {
                icons::draw(cv, icon, b.inset(7), c);
            }
            x += 36;
        }
        // breadcrumb path bar
        let filter_w = 220;
        let pb = Rect::new(x + 6, tb.y + 8, r.right() - x - filter_w - 26, 32);
        cv.round_rect(pb, th.radius.min(6), th.bg, 230);
        cv.round_stroke(pb, th.radius.min(6), th.border, 255);
        let mut cx = pb.x + 10;
        let mut parts: Vec<(String, String)> = alloc::vec![("This PC".into(), "/".into())];
        let mut acc = String::new();
        for seg in self.path.split('/').filter(|s| !s.is_empty()) {
            acc.push('/');
            acc.push_str(seg);
            parts.push((seg.into(), acc.clone()));
        }
        // keep the tail visible if the path is long
        let total: i32 = parts.iter().map(|(n, _)| font::width(n, Style::Body) + 26).sum();
        let skip = if total > pb.w - 20 { parts.len().saturating_sub(3) } else { 0 };
        if skip > 0 {
            cx += font::draw(cv, cx, widgets::text_y(pb, Style::Body), "... >", th.faint, Style::Body) + 6;
        }
        for (k, (name, _)) in parts.iter().enumerate().skip(skip) {
            let w = font::width(name, Style::Body) + 8;
            let cr = Rect::new(cx - 4, pb.y + 4, w, pb.h - 8);
            let tag = T_CRUMB + k as u32;
            self.hits.add(cr, tag);
            if hov(tag) {
                cv.round_rect(cr, 4, th.hover, 255);
            }
            font::draw(cv, cx, widgets::text_y(pb, Style::Body), name, th.text, Style::Body);
            cx += w;
            if k + 1 < parts.len() {
                cx += font::draw(cv, cx, widgets::text_y(pb, Style::Body), "›", th.faint, Style::Body) + 8;
            }
        }
        let fr = Rect::new(r.right() - filter_w - 12, tb.y + 8, filter_w, 32);
        self.hits.add(fr, T_FILTER);
        widgets::text_field(cv, th, fr, &self.filter, "Filter this folder", self.filter_focus, sys.blink);

        // ---- command bar
        let cb = Rect::new(r.x, tb.bottom(), r.w, 40);
        cv.hline(r.x, cb.y, r.w, th.border);
        let mut x = r.x + 10;
        for (i, label) in COMMANDS.iter().enumerate() {
            let w = font::width(label, Style::Body) + 22;
            let b = Rect::new(x, cb.y + 5, w, 30);
            let tag = T_CMD + i as u32;
            self.hits.add(b, tag);
            let enabled = match i {
                2 | 3 | 5 | 6 | 7 => self.sel.is_some(),
                4 => sys.clipboard.is_some(),
                _ => true,
            };
            if hov(tag) && enabled {
                cv.round_rect(b, 6, th.hover, 255);
            }
            font::draw(cv, b.x + 11, widgets::text_y(b, Style::Body), label, if enabled { th.text } else { th.faint }, Style::Body);
            x += w + 2;
        }
        cv.hline(r.x, cb.bottom(), r.w, th.border);

        // ---- body
        let status_h = 28;
        let edit_h = if self.edit.is_some() { 48 } else { 0 };
        let body = Rect::new(r.x, cb.bottom() + 1, r.w, r.h - 48 - 41 - status_h - edit_h);
        let side_w = 190;
        let show_details = r.w >= 900;
        let det_w = if show_details { 270 } else { 0 };

        // sidebar
        let sb = Rect::new(body.x, body.y, side_w, body.h);
        cv.fill(sb, th.bg);
        let mut y = sb.y + 8;
        for (i, (name, path, icon)) in SIDEBAR.iter().enumerate() {
            if name.is_empty() {
                cv.hline(sb.x + 12, y + 6, sb.w - 24, th.border);
                y += 14;
                continue;
            }
            let row = Rect::new(sb.x + 6, y, sb.w - 12, 32);
            let tag = T_SIDE + i as u32;
            self.hits.add(row, tag);
            let active = self.path == *path;
            if active || hov(tag) {
                cv.round_rect(row, 6, if active { th.accent_soft() } else { th.hover }, 255);
            }
            if active {
                cv.round_rect(Rect::new(row.x, row.y + 8, 3, 16), 1, th.accent, 255);
            }
            icons::draw(cv, *icon, Rect::new(row.x + 12, row.y + 7, 18, 18), if active { th.accent } else { th.dim });
            font::draw(cv, row.x + 40, widgets::text_y(row, Style::Body), name, th.text, Style::Body);
            y += 34;
            if *path == "/mnt" {
                // Mounted drives, indented under "Drives".
                self.drives = sys.vfs.mounts.iter().filter(|m| m.point.starts_with("/mnt/")).map(|m| (m.label.clone(), m.point.clone())).collect();
                for (j, (label, point)) in self.drives.iter().enumerate() {
                    let row = Rect::new(sb.x + 18, y, sb.w - 24, 30);
                    let tag = T_SIDE + 50 + j as u32;
                    self.hits.add(row, tag);
                    let active = self.path == *point || self.path.starts_with(&format!("{point}/"));
                    if active || hov(tag) {
                        cv.round_rect(row, 6, if active { th.accent_soft() } else { th.hover }, 255);
                    }
                    icons::draw(cv, Icon::Usb, Rect::new(row.x + 10, row.y + 7, 16, 16), if active { th.accent } else { th.dim });
                    font::draw_fit(cv, row.x + 34, widgets::text_y(row, Style::Body), label, th.text, Style::Body, row.w - 40);
                    y += 32;
                }
            }
        }
        cv.vline(sb.right(), sb.y, sb.h, th.border);

        // file list
        let list = Rect::new(sb.right() + 1, body.y, body.w - side_w - 1 - det_w, body.h);
        self.list_rect = list;
        let details_view = settings::get("explorer_view") == 0;
        let type_w = if list.w > 900 { 230 } else { 190 };
        let name_w = if details_view { (list.w - 40 - type_w - 100 - 150).max(140) } else { list.w - 60 };
        let cols = [("Name", name_w), ("Type", type_w), ("Size", 100), ("Modified", 150)];
        let hy = list.y;
        let mut cx = list.x + 40;
        let sort = settings::get("sort_by");
        for (k, (label, w)) in cols.iter().enumerate() {
            if k > 0 && !details_view {
                break;
            }
            let hr = Rect::new(cx - 8, hy, *w, 32);
            let sort_idx = [0, 2, 1, 3][k];
            let tag = T_COL + sort_idx as u32;
            self.hits.add(hr, tag);
            if hov(tag) {
                cv.fill(hr, th.hover);
            }
            let active = sort == sort_idx;
            font::draw(cv, cx, hy + 8, label, if active { th.accent } else { th.dim }, Style::Bold);
            if active {
                let ax = (cx + font::width(label, Style::Bold) + 8) as f32;
                let (a, b) = if settings::on("sort_desc") { (13.0, 19.0) } else { (19.0, 13.0) };
                cv.line(ax, hy as f32 + a, ax + 4.0, hy as f32 + b, 1.4, th.accent);
                cv.line(ax + 4.0, hy as f32 + b, ax + 8.0, hy as f32 + a, 1.4, th.accent);
            }
            cx += w;
        }
        cv.hline(list.x, hy + 32, list.w, th.border);
        let rows_area = Rect::new(list.x, list.y + 33, list.w, list.h - 33);
        let vis = self.visible();
        let content_h = vis.len() as i32 * self.row_h;
        self.scroll = self.scroll.clamp(0, (content_h - rows_area.h).max(0));
        let old = cv.set_clip(rows_area.intersect(&cv.clip()));
        for (pos, &i) in vis.iter().enumerate() {
            let ry = rows_area.y + pos as i32 * self.row_h - self.scroll;
            if ry + self.row_h < rows_area.y || ry > rows_area.bottom() {
                continue;
            }
            let row = Rect::new(list.x + 4, ry, list.w - 12, self.row_h - 2);
            let tag = T_ROW + i as u32;
            self.hits.add(row.intersect(&rows_area), tag);
            let selected = self.sel == Some(i);
            if selected || hov(tag) {
                cv.round_rect(row, 6, if selected { th.accent_soft() } else { th.hover }, 255);
            }
            let rw = &self.rows[i];
            let ic = category_icon(rw.category, rw.is_dir);
            let icol = if rw.warn.is_some() { th.warn } else if rw.is_dir { th.accent } else { th.dim };
            icons::draw(cv, ic, Rect::new(row.x + 10, row.y + 5, 18, 18), icol);
            let ty = widgets::text_y(row, Style::Body);
            let mut name = rw.name.clone();
            if !settings::on("show_ext") && !rw.is_dir {
                if let Some(d) = name.rfind('.') {
                    if d > 0 {
                        name.truncate(d);
                    }
                }
            }
            font::draw_fit(cv, list.x + 40, ty, &name, th.text, Style::Body, name_w - 16);
            if details_view {
                let mut x = list.x + 40 + name_w;
                let kind_c = if rw.warn.is_some() { th.warn } else { th.dim };
                font::draw_fit(cv, x, ty, &rw.kind, kind_c, Style::Body, type_w - 8);
                x += type_w;
                let size = if rw.is_dir { String::new() } else { fs::human_size(rw.size) };
                font::draw(cv, x, ty, &size, th.dim, Style::Body);
                x += 100;
                font::draw_fit(cv, x, ty, &fmt_time(rw.modified), th.dim, Style::Body, list.right() - x - 6);
            }
        }
        if vis.is_empty() {
            let msg = if self.filter.is_empty() { "This folder is empty." } else { "No items match the filter." };
            font::draw_center(cv, rows_area.x, rows_area.w, rows_area.y + 40, msg, th.faint, Style::Body);
        }
        cv.set_clip(old);
        widgets::scrollbar(cv, th, rows_area, self.scroll, content_h);

        // details pane
        if show_details {
            let dp = Rect::new(list.right(), body.y, det_w, body.h);
            cv.fill(dp, th.bg);
            cv.vline(dp.x, dp.y, dp.h, th.border);
            self.draw_details(cv, dp, th, sys);
        }

        // edit bar (rename / new)
        let mut sy = body.bottom();
        if let Some((mode, text)) = &self.edit {
            let er = Rect::new(r.x, sy, r.w, edit_h);
            cv.fill(er, th.surface2);
            cv.hline(r.x, er.y, r.w, th.border);
            let label = match mode {
                EditMode::NewFolder => "New folder name:",
                EditMode::NewFile => "New file name:",
                EditMode::Rename(_) => "Rename to:",
            };
            let lw = font::draw(cv, er.x + 16, widgets::text_y(er, Style::Bold), label, th.text, Style::Bold);
            let f = Rect::new(er.x + 28 + lw, er.y + 8, 420, 32);
            widgets::text_field(cv, th, f, text, "", true, sys.blink);
            font::draw(cv, f.right() + 14, widgets::text_y(er, Style::Body), "Enter to confirm · Esc to cancel", th.faint, Style::Body);
            sy += edit_h;
        }

        // status bar
        let st = Rect::new(r.x, sy, r.w, status_h);
        cv.fill(st, th.surface2);
        cv.hline(r.x, st.y, r.w, th.border);
        let (fstype, ro, mp) = sys.vfs.fs_info(&self.path);
        let left = format!(
            "{} items{}",
            vis.len(),
            if self.sel.is_some() { "  ·  1 selected" } else { "" }
        );
        font::draw(cv, st.x + 12, widgets::text_y(st, Style::Body), &left, th.dim, Style::Body);
        let right = format!("{fstype} on {mp}  ·  {}", if ro { "read-only" } else { "read-write" });
        let rw = font::width(&right, Style::Body);
        font::draw(cv, st.right() - rw - 14, widgets::text_y(st, Style::Body), &right, th.dim, Style::Body);
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let changed = h != self.hover;
                self.hover = h;
                changed
            }
            Mouse::Wheel { x, y, lines } => {
                if self.list_rect.contains(x, y) {
                    self.scroll -= lines * self.row_h;
                    return true;
                }
                false
            }
            Mouse::Down { x, y, double, right } => {
                let Some((tag, _)) = self.hits.at(x, y) else {
                    self.filter_focus = false;
                    if right && self.list_rect.contains(x, y) {
                        self.sel = None;
                        sys.actions.push(Action::ContextMenu(self.background_menu(sys)));
                    }
                    return true;
                };
                self.filter_focus = tag == T_FILTER;
                match tag {
                    T_BACK => {
                        if let Some(p) = self.back.pop() {
                            self.fwd.push(core::mem::replace(&mut self.path, p));
                            self.after_nav(sys);
                        }
                    }
                    T_FWD => {
                        if let Some(p) = self.fwd.pop() {
                            self.back.push(core::mem::replace(&mut self.path, p));
                            self.after_nav(sys);
                        }
                    }
                    T_UP => {
                        let p = fs::parent(&self.path);
                        self.navigate(&p, sys);
                    }
                    T_REFRESH => self.reload(sys),
                    t if (T_CMD..T_CRUMB).contains(&t) => self.command((t - T_CMD) as usize, sys),
                    t if (T_CRUMB..T_COL).contains(&t) => {
                        let k = (t - T_CRUMB) as usize;
                        let mut target = String::from("/");
                        for seg in self.path.split('/').filter(|s| !s.is_empty()).take(k) {
                            target = fs::join(&target, seg);
                        }
                        self.navigate(&target, sys);
                    }
                    t if (T_COL..T_SIDE).contains(&t) => {
                        let idx = (t - T_COL) as i32;
                        if settings::get("sort_by") == idx {
                            settings::set("sort_desc", !settings::on("sort_desc") as i32);
                        } else {
                            settings::set("sort_by", idx);
                        }
                        self.reload(sys);
                    }
                    t if (T_SIDE + 50..T_ROW).contains(&t) => {
                        if let Some((_, p)) = self.drives.get((t - T_SIDE - 50) as usize).cloned() {
                            self.navigate(&p, sys);
                        }
                    }
                    t if (T_SIDE..T_ROW).contains(&t) => {
                        let (_, path, _) = SIDEBAR[(t - T_SIDE) as usize];
                        sys.vfs.mkdir_all(path);
                        self.navigate(path, sys);
                    }
                    t if t >= T_ROW => {
                        let i = (t - T_ROW) as usize;
                        self.sel = Some(i);
                        if right {
                            sys.actions.push(Action::ContextMenu(self.item_menu(i, sys)));
                        } else if double || settings::on("single_click") {
                            self.open_row(i, sys);
                        }
                    }
                    _ => {}
                }
                true
            }
            Mouse::Up { .. } => false,
        }
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        if let Some((_, text)) = &mut self.edit {
            match k.key {
                Key::Enter => self.commit_edit(sys),
                Key::Escape => self.edit = None,
                key => {
                    widgets::edit_line(text, key);
                }
            }
            return true;
        }
        if self.filter_focus {
            match k.key {
                Key::Escape | Key::Enter => self.filter_focus = false,
                key => {
                    widgets::edit_line(&mut self.filter, key);
                    self.scroll = 0;
                }
            }
            return true;
        }
        let vis = self.visible();
        let pos = self.sel.and_then(|s| vis.iter().position(|&i| i == s));
        match (k.key, k.mods.ctrl) {
            (Key::Down, _) => {
                let n = pos.map(|p| (p + 1).min(vis.len().saturating_sub(1))).unwrap_or(0);
                self.sel = vis.get(n).copied();
                self.ensure_visible();
            }
            (Key::Up, _) => {
                let n = pos.map(|p| p.saturating_sub(1)).unwrap_or(0);
                self.sel = vis.get(n).copied();
                self.ensure_visible();
            }
            (Key::Enter, _) => {
                if let Some(s) = self.sel {
                    self.open_row(s, sys);
                }
            }
            (Key::Backspace, _) => {
                let p = fs::parent(&self.path);
                self.navigate(&p, sys);
            }
            (Key::Delete, _) => self.delete(sys),
            (Key::F(2), _) => self.command(5, sys),
            (Key::F(5), _) => self.reload(sys),
            (Key::Char('c'), true) => self.command(3, sys),
            (Key::Char('x'), true) => self.command(2, sys),
            (Key::Char('v'), true) => self.command(4, sys),
            (Key::Char('f'), true) => self.filter_focus = true,
            (Key::Char('n'), true) => self.command(if k.mods.shift { 0 } else { 1 }, sys),
            _ => return false,
        }
        true
    }
}

impl Explorer {
    fn draw_details(&self, cv: &mut Canvas, dp: Rect, th: &Theme, sys: &mut Sys) {
        let x = dp.x + 18;
        let w = dp.w - 36;
        let Some(i) = self.sel else {
            icons::draw(cv, Icon::Folder, Rect::new(dp.x + (dp.w - 64) / 2, dp.y + 40, 64, 64), th.accent);
            font::draw_center(cv, dp.x, dp.w, dp.y + 120, fs::file_name(&self.path), th.text, Style::Bold);
            font::draw_center(cv, dp.x, dp.w, dp.y + 146, "Select an item to see", th.faint, Style::Body);
            font::draw_center(cv, dp.x, dp.w, dp.y + 166, "what it really is.", th.faint, Style::Body);
            return;
        };
        let row = &self.rows[i];
        let path = fs::join(&self.path, &row.name);
        let icol = if row.warn.is_some() { th.warn } else { th.accent };
        icons::draw(cv, category_icon(row.category, row.is_dir), Rect::new(dp.x + (dp.w - 64) / 2, dp.y + 28, 64, 64), icol);
        let mut y = dp.y + 108;
        for line in crate::gfx::font::wrap(&row.name, w, Style::Bold).iter().take(3) {
            font::draw_center(cv, dp.x, dp.w, y, line, th.text, Style::Bold);
            y += 20;
        }
        y += 14;
        let field = |cv: &mut Canvas, y: &mut i32, label: &str, value: &str, c: u32| {
            font::draw(cv, x, *y, label, th.faint, Style::Body);
            *y += 19;
            for l in widgets::wrap(value, w).iter().take(3) {
                font::draw(cv, x, *y, l, c, Style::Body);
                *y += 19;
            }
            *y += 8;
        };
        if row.is_dir {
            let n = sys.vfs.list(&path).map(|l| l.len()).unwrap_or(0);
            field(cv, &mut y, "Type", "Folder", th.text);
            field(cv, &mut y, "Contains", &format!("{n} items"), th.text);
        } else {
            let data = sys.vfs.read(&path).unwrap_or_default();
            let t = magic::identify_named(&row.name, &data);
            field(cv, &mut y, "Real type (by content)", t.name, th.text);
            field(cv, &mut y, "MIME", t.mime, th.dim);
            let ext = fs::extension(&row.name).map(|e| format!(".{e}")).unwrap_or_else(|| "(none)".into());
            field(cv, &mut y, "Extension", &ext, th.dim);
            field(cv, &mut y, "Size", &format!("{} ({} bytes)", fs::human_size(row.size), row.size), th.dim);
            field(cv, &mut y, "Modified", &fmt_time(row.modified), th.dim);
            if let Some(wn) = &row.warn {
                field(cv, &mut y, "Warning", wn, th.warn);
            }
            let findings = crate::watchdog::scan(&path, &data);
            if !settings::on("wd_enabled") {
                field(cv, &mut y, "Watchdog", "Protection is off", th.faint);
            } else if findings.is_empty() {
                field(cv, &mut y, "Watchdog", "No threats found", th.ok);
            } else {
                let f = &findings[0];
                field(cv, &mut y, "Watchdog", &format!("{} ({}) - {}", f.rule, f.severity.label(), f.detail), th.bad);
            }
        }
        let (fstype, ro, _) = sys.vfs.fs_info(&path);
        field(cv, &mut y, "Location", &format!("{} [{}{}]", fs::parent(&path), fstype, if ro { ", ro" } else { "" }), th.dim);
    }
}
