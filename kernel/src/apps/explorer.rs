//! Files (the file explorer): tabs, Quick access, eight view modes, sorting and grouping, multi-select with
//! rubber-band selection, drag and drop, thumbnails, preview / details panes and Properties.

use super::{Action, App, AppCmd, AppId, AskThen, Clip, Level, Mouse, Sys, fileops};
use crate::fs::{self, magic};
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect, blend};
use crate::input::{Key, KeyEvent};
use crate::settings;
use crate::ui::menu::MenuItem;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

// hit tags
const T_BACK: u32 = 1;
const T_FWD: u32 = 2;
const T_UP: u32 = 3;
const T_REFRESH: u32 = 4;
const T_ADDR: u32 = 5;
const T_SEARCH: u32 = 6;
const T_NEWTAB: u32 = 7;
const T_NEW: u32 = 10;
const T_CUT: u32 = 11;
const T_COPY: u32 = 12;
const T_PASTE: u32 = 13;
const T_RENAME: u32 = 14;
const T_DELETE: u32 = 15;
const T_SORT: u32 = 16;
const T_VIEW: u32 = 17;
const T_MORE: u32 = 18;
const T_PANE: u32 = 19;
const T_VIEW_DETAILS: u32 = 20;
const T_VIEW_ICONS: u32 = 21;
const T_PROPS_CLOSE: u32 = 22;
const T_PROPS: u32 = 23;
const T_CRUMB: u32 = 50;
const T_COL: u32 = 80;
const T_COLDRAG: u32 = 90;
const T_TAB: u32 = 100;
const T_TABX: u32 = 150;
const T_SIDE: u32 = 200;
const T_CONTENT: u32 = 400;
const T_ITEM: u32 = 1000;

pub const LAYOUTS: &[&str] = &["Extra large icons", "Large icons", "Medium icons", "Small icons", "List", "Details", "Tiles", "Content"];
const L_XL: i32 = 0;
const L_LARGE: i32 = 1;
const L_MEDIUM: i32 = 2;
const L_SMALL: i32 = 3;
const L_LIST: i32 = 4;
const L_DETAILS: i32 = 5;
const L_TILES: i32 = 6;
const L_CONTENT: i32 = 7;

const QUICK_FILE: &str = "/system/config/quickaccess";

#[derive(Clone)]
struct Row {
    name: String,
    is_dir: bool,
    size: u64,
    modified: u64,
    kind: String,
    category: magic::Category,
    warn: Option<String>,
}

struct Tab {
    path: String,
    back: Vec<String>,
    fwd: Vec<String>,
    rows: Vec<Row>,
    sel: Vec<bool>,
    anchor: Option<usize>,
    focus: Option<usize>,
    scroll: i32,
    search: String,
    seen_gen: u64,
    seen_settings: u64,
}

impl Tab {
    fn new(path: &str) -> Tab {
        Tab { path: fs::normalize(path), back: Vec::new(), fwd: Vec::new(), rows: Vec::new(), sel: Vec::new(), anchor: None, focus: None, scroll: 0, search: String::new(), seen_gen: u64::MAX, seen_settings: 0 }
    }
    fn selected(&self) -> Vec<usize> {
        (0..self.rows.len()).filter(|&i| self.sel.get(i).copied().unwrap_or(false)).collect()
    }
    fn clear_sel(&mut self) {
        self.sel = alloc::vec![false; self.rows.len()];
    }
    fn select_only(&mut self, i: usize) {
        self.clear_sel();
        if i < self.sel.len() {
            self.sel[i] = true;
        }
        self.anchor = Some(i);
        self.focus = Some(i);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    /// Rubber-band selection from (x, y) in content coordinates.
    Band { x0: i32, y0: i32, x1: i32, y1: i32 },
    /// Dragging the selected items; `moved` once it travelled far enough.
    Items { x0: i32, y0: i32, x: i32, y: i32, moved: bool },
    /// Resizing a details column.
    Column { col: usize, x0: i32, w0: i32 },
}

/// The Properties dialog, worked out once when it opens.
struct Props {
    title: String,
    rows: Vec<(&'static str, String)>,
}

pub struct Explorer {
    tabs: Vec<Tab>,
    cur: usize,
    hits: Hits,
    hover: Option<u32>,
    addr_edit: Option<String>,
    search_focus: bool,
    /// Inline rename: (row, text).
    rename: Option<(usize, String)>,
    drag: Option<Drag>,
    drop_target: Option<String>,
    content: Rect,
    /// Item rectangles (content coordinates, scroll already applied) from the last draw.
    item_rects: Vec<(usize, Rect)>,
    col_w: [i32; 4],
    thumbs: BTreeMap<(String, i32), Option<(i32, i32, Vec<u32>)>>,
    thumbs_pending: bool,
    props: Option<Props>,
    quick: Vec<String>,
    drives: Vec<(String, String)>,
    last_click: (u64, Option<usize>),
    /// Closing the last tab closes the window.
    close: bool,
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

fn layout() -> i32 {
    settings::get("explorer_layout").clamp(0, 7)
}

/// A small "v" that marks drop-down buttons.
fn chevron_down(cv: &mut Canvas, cx: i32, cy: i32, c: u32) {
    let (x, y) = (cx as f32, cy as f32);
    cv.line(x - 4.0, y - 2.0, x, y + 2.0, 1.4, c);
    cv.line(x, y + 2.0, x + 4.0, y - 2.0, 1.4, c);
}

fn display_name(name: &str, is_dir: bool) -> String {
    if is_dir || settings::on("show_ext") {
        return name.to_string();
    }
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

/// "Today", "Yesterday", "Earlier this week", ... for grouping by date.
fn date_group(secs: u64) -> &'static str {
    let now = crate::drivers::rtc::epoch_now().max(0) as u64;
    if secs == 0 {
        return "Unknown date";
    }
    let days = now.saturating_sub(secs) / 86400;
    match days {
        0 => "Today",
        1 => "Yesterday",
        2..=6 => "Earlier this week",
        7..=30 => "Earlier this month",
        31..=365 => "Earlier this year",
        _ => "A long time ago",
    }
}

fn size_group(r: &Row) -> &'static str {
    if r.is_dir {
        return "Folders";
    }
    match r.size {
        0 => "Empty",
        1..=16_384 => "Tiny (0 - 16 KB)",
        16_385..=1_048_576 => "Small (16 KB - 1 MB)",
        1_048_577..=134_217_728 => "Medium (1 - 128 MB)",
        _ => "Large (over 128 MB)",
    }
}

impl Explorer {
    pub fn new(arg: Option<String>, sys: &mut Sys) -> Self {
        let start = arg.unwrap_or_else(|| match settings::get("explorer_start") {
            1 => "/".into(),
            2 if !sys.last_explorer_dir.is_empty() => sys.last_explorer_dir.clone(),
            _ => "/home/ghost".into(),
        });
        let quick = sys.vfs.read_string(QUICK_FILE).map(|t| t.lines().filter(|l| !l.is_empty()).map(String::from).collect()).unwrap_or_else(|_| {
            ["/home/ghost/Desktop", "/home/ghost/Downloads", "/home/ghost/Documents", "/home/ghost/Pictures"].iter().map(|s| s.to_string()).collect()
        });
        let mut e = Explorer {
            tabs: alloc::vec![Tab::new(&start)],
            cur: 0,
            hits: Hits::default(),
            hover: None,
            addr_edit: None,
            search_focus: false,
            rename: None,
            drag: None,
            drop_target: None,
            content: Rect::default(),
            item_rects: Vec::new(),
            col_w: [320, 170, 170, 110],
            thumbs: BTreeMap::new(),
            thumbs_pending: false,
            props: None,
            quick,
            drives: Vec::new(),
            last_click: (0, None),
            close: false,
        };
        e.reload(sys);
        e
    }

    fn t(&self) -> &Tab {
        &self.tabs[self.cur]
    }
    fn tm(&mut self) -> &mut Tab {
        &mut self.tabs[self.cur]
    }

    fn save_quick(&self, sys: &mut Sys) {
        let _ = sys.vfs.write(QUICK_FILE, self.quick.join("\n").as_bytes());
    }

    fn reload(&mut self, sys: &mut Sys) {
        let selected: Vec<String> = {
            let t = self.t();
            t.selected().iter().map(|&i| t.rows[i].name.clone()).collect()
        };
        let path = self.t().path.clone();
        let list = match sys.vfs.list(&path) {
            Ok(l) => l,
            Err(_) => {
                self.tm().path = "/".into();
                sys.vfs.list("/").unwrap_or_default()
            }
        };
        let path = self.t().path.clone();
        let show_hidden = settings::on("show_hidden");
        let by_content = settings::on("content_type");
        let mut rows: Vec<Row> = Vec::new();
        for e in list {
            if !show_hidden && e.name.starts_with('.') {
                continue;
            }
            let p = fs::join(&path, &e.name);
            let (kind, category, warn) = if e.is_dir {
                ("File folder".to_string(), magic::Category::Folder, None)
            } else if by_content {
                // the first 4 KiB are enough to recognise almost every format
                let head = sys.vfs.read_head(&p, 4096).unwrap_or_default();
                let t = magic::identify_named(&e.name, &head);
                let warn = if settings::on("wd_mismatch") { magic::mismatch(&e.name, &t) } else { None };
                (t.name.to_string(), t.category, warn)
            } else {
                let k = fs::extension(&e.name).map(|x| format!("{} File", x.to_uppercase())).unwrap_or_else(|| "File".into());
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
        // grouping sorts by group first (stable, so the sort above is kept inside each group)
        match settings::get("explorer_group") {
            1 => rows.sort_by(|a, b| a.kind.cmp(&b.kind)),
            2 => rows.sort_by_key(|r| core::cmp::Reverse(r.modified / 86400)),
            3 => rows.sort_by_key(|r| (if r.is_dir { 0 } else { 1 }, core::cmp::Reverse(r.size))),
            _ => {}
        }
        let vfs_gen = sys.vfs.version;
        let sg = settings::generation();
        let t = self.tm();
        t.seen_gen = vfs_gen;
        t.seen_settings = sg;
        t.sel = rows.iter().map(|r| selected.contains(&r.name)).collect();
        t.rows = rows;
        if t.focus.is_some_and(|f| f >= t.rows.len()) {
            t.focus = None;
        }
    }

    fn visible(&self) -> Vec<usize> {
        let t = self.t();
        let f = t.search.to_lowercase();
        (0..t.rows.len()).filter(|&i| f.is_empty() || t.rows[i].name.to_lowercase().contains(&f)).collect()
    }

    fn group_of(&self, r: &Row) -> String {
        match settings::get("explorer_group") {
            1 => r.kind.clone(),
            2 => date_group(r.modified).into(),
            3 => size_group(r).into(),
            _ => String::new(),
        }
    }

    fn navigate(&mut self, path: &str, sys: &mut Sys) {
        let p = fs::normalize(path);
        if !sys.vfs.is_dir(&p) {
            sys.notify("Folder not found", &p, Level::Warning);
            return;
        }
        let t = self.tm();
        if p != t.path {
            let old = core::mem::replace(&mut t.path, p);
            t.back.push(old);
            t.fwd.clear();
        }
        sys.last_explorer_dir = self.t().path.clone();
        self.after_nav(sys);
    }

    fn after_nav(&mut self, sys: &mut Sys) {
        let t = self.tm();
        t.sel.clear();
        t.anchor = None;
        t.focus = None;
        t.scroll = 0;
        t.search.clear();
        self.rename = None;
        self.addr_edit = None;
        self.reload(sys);
    }

    fn paths(&self, idx: &[usize]) -> Vec<String> {
        let t = self.t();
        idx.iter().map(|&i| fs::join(&t.path, &t.rows[i].name)).collect()
    }

    fn selected_paths(&self) -> Vec<String> {
        self.paths(&self.t().selected())
    }

    fn open_row(&mut self, i: usize, sys: &mut Sys) {
        let p = fs::join(&self.t().path, &self.t().rows[i].name);
        if self.t().rows[i].is_dir {
            self.navigate(&p, sys);
        } else {
            sys.recent.retain(|r| *r != p);
            sys.recent.push_front(p.clone());
            sys.recent.truncate(20);
            sys.open_file(&p);
        }
    }

    fn read_only(&self, sys: &Sys) -> bool {
        sys.vfs.fs_info(&self.t().path).1
    }

    fn set_clipboard(&self, sys: &mut Sys, cut: bool) {
        let p = self.selected_paths();
        if p.is_empty() {
            return;
        }
        let joined = p.join("\n");
        sys.clipboard = Some(if cut { Clip::Cut(joined) } else { Clip::Copy(joined) });
    }

    fn delete(&mut self, sys: &mut Sys) {
        let p = self.selected_paths();
        if p.is_empty() || self.read_only(sys) {
            return;
        }
        let what = if p.len() == 1 { format!("\"{}\"", fs::file_name(&p[0])) } else { format!("These {} items", p.len()) };
        if settings::on("confirm_delete") {
            sys.actions.push(Action::Prompt {
                title: if p.len() == 1 { "Delete this item?".into() } else { format!("Delete {} items?", p.len()) },
                body: crate::apps::recycle::fate(&what),
                buttons: alloc::vec![("Delete".into(), Action::DeletePaths(p)), ("Cancel".into(), Action::Nothing)],
            });
        } else {
            sys.actions.push(Action::DeletePaths(p));
        }
    }

    fn start_rename(&mut self) {
        let sel = self.t().selected();
        if let [i] = sel[..] {
            self.rename = Some((i, self.t().rows[i].name.clone()));
        }
    }

    fn commit_rename(&mut self, sys: &mut Sys) {
        let Some((i, text)) = self.rename.take() else { return };
        let Some(old) = self.t().rows.get(i).map(|r| r.name.clone()) else { return };
        let name = text.trim();
        if name == old || name.is_empty() {
            return;
        }
        if name.contains('/') {
            return sys.notify("Invalid name", "Names can't contain '/'.", Level::Warning);
        }
        let dir = self.t().path.clone();
        if let Err(e) = sys.vfs.rename(&fs::join(&dir, &old), &fs::join(&dir, name)) {
            sys.notify("Couldn't rename", &e.msg(), Level::Warning);
        }
        self.reload(sys);
        if let Some(j) = self.t().rows.iter().position(|r| r.name == name) {
            self.tm().select_only(j);
        }
    }

    fn compress(&mut self, sys: &mut Sys) {
        let srcs = self.selected_paths();
        if srcs.is_empty() {
            return;
        }
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for src in &srcs {
            let mut stack = alloc::vec![(src.clone(), fs::file_name(src).to_string())];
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
        }
        let base = if srcs.len() == 1 { fs::file_name(&srcs[0]).to_string() } else { "Archive".into() };
        let zip = crate::formats::zip::write(&files);
        let dir = self.t().path.clone();
        let name = fileops::unique_name(sys, &dir, &format!("{base}.zip"));
        match sys.vfs.write(&fs::join(&dir, &name), &zip) {
            Ok(()) => sys.notify("Compressed", &format!("{name} ({})", fs::human_size(zip.len() as u64)), Level::Success),
            Err(e) => sys.notify("Compress failed", &e.msg(), Level::Warning),
        }
    }

    fn new_folder(&mut self, sys: &mut Sys) {
        if self.read_only(sys) {
            return sys.notify("Read-only location", "This drive is mounted read-only.", Level::Warning);
        }
        let dir = self.t().path.clone();
        let name = fileops::unique_name(sys, &dir, "New folder");
        if sys.vfs.mkdir(&fs::join(&dir, &name)).is_ok() {
            self.reload(sys);
            if let Some(i) = self.t().rows.iter().position(|r| r.name == name) {
                self.tm().select_only(i);
                self.rename = Some((i, name));
            }
        }
    }

    fn new_file(&mut self, sys: &mut Sys) {
        if self.read_only(sys) {
            return sys.notify("Read-only location", "This drive is mounted read-only.", Level::Warning);
        }
        let dir = self.t().path.clone();
        let name = fileops::unique_name(sys, &dir, "New text document.txt");
        if sys.vfs.write(&fs::join(&dir, &name), b"").is_ok() {
            self.reload(sys);
            if let Some(i) = self.t().rows.iter().position(|r| r.name == name) {
                self.tm().select_only(i);
                self.rename = Some((i, name));
            }
        }
    }

    // ------------------------------------------------------------ menus

    fn item_menu(&self, i: usize, sys: &Sys) -> Vec<MenuItem> {
        use crate::fs::magic::Category;
        let sel = self.t().selected();
        let multi = sel.len() > 1;
        let rw = &self.t().rows[i];
        let p = fs::join(&self.t().path, &rw.name);
        let ro = self.read_only(sys);
        let all = self.selected_paths();
        let mut v = Vec::new();
        if multi {
            v.push(MenuItem::header(&format!("{} items selected", sel.len())));
        } else if rw.is_dir {
            v.push(MenuItem::new("Open", Action::Open(AppId::Explorer, Some(p.clone()))).icon(Icon::Folder).hint("Enter"));
            v.push(MenuItem::new("Open in Terminal", Action::Open(AppId::Terminal, Some(p.clone()))).icon(Icon::Terminal));
            v.push(MenuItem::new("Paste into folder", Action::Paste(p.clone())).enabled(sys.clipboard.is_some() && !ro));
        } else {
            v.push(MenuItem::new("Open", Action::OpenPath(p.clone())).icon(category_icon(rw.category, false)).hint("Enter"));
            v.push(MenuItem::sub("Open with", alloc::vec![
                MenuItem::new("Text Editor", Action::Open(AppId::Editor, Some(p.clone()))).icon(Icon::Text),
                MenuItem::new("Image Viewer", Action::Open(AppId::ImageViewer, Some(p.clone()))).icon(Icon::Image),
                MenuItem::new("Archive Manager", Action::Open(AppId::ArchiveManager, Some(p.clone()))).icon(Icon::Archive),
                MenuItem::new("Browser", Action::Open(AppId::Browser, Some(format!("file://{p}")))).icon(Icon::Globe),
            ]));
            if rw.category == Category::Archive {
                v.push(MenuItem::new("Extract here", Action::ExtractHere(p.clone())).icon(Icon::Archive).enabled(!ro));
            }
            if rw.category == Category::Image {
                v.push(MenuItem::new("Set as desktop background", Action::SetWallpaper(p.clone())).icon(Icon::Image));
            }
            if matches!(rw.category, Category::DiskImage | Category::Filesystem) {
                match crate::storage::image::attached_id(&p) {
                    Some(id) => v.push(MenuItem::new("Detach drive", Action::DetachImage(id)).icon(Icon::Disk)),
                    None => v.push(MenuItem::new("Attach as a drive", Action::AttachImage(p.clone())).icon(Icon::Disk)),
                }
            }
        }
        v.push(MenuItem::sep());
        v.push(MenuItem::new("Cut", Action::Clipboard(all.join("\n"), true)).hint("Ctrl+X").enabled(!ro));
        v.push(MenuItem::new("Copy", Action::Clipboard(all.join("\n"), false)).hint("Ctrl+C"));
        v.push(MenuItem::new("Copy as path", Action::CopyText(all.join("\n"))).hint("Ctrl+Shift+C"));
        if !multi {
            v.push(MenuItem::new("Rename", Action::Ask { title: "Rename".into(), body: "New name:".into(), initial: rw.name.clone(), ok: "Rename".into(), then: AskThen::Rename(p.clone()) }).hint("F2").enabled(!ro));
        }
        v.push(MenuItem::new("Delete", Action::Prompt {
            title: if multi { format!("Delete {} items?", all.len()) } else { "Delete this item?".into() },
            body: if multi { crate::apps::recycle::fate("They") } else { crate::apps::recycle::fate(&format!("\"{}\"", rw.name)) },
            buttons: alloc::vec![("Delete".into(), Action::DeletePaths(all.clone())), ("Cancel".into(), Action::Nothing)],
        }).hint("Del").enabled(!ro));
        v.push(MenuItem::sep());
        if !multi {
            v.push(MenuItem::new("Compress to ZIP", Action::Compress(p.clone())).icon(Icon::Archive).enabled(!ro));
            if rw.is_dir {
                let pinned = self.quick.contains(&p);
                v.push(MenuItem::new(if pinned { "Unpin from Quick access" } else { "Pin to Quick access" }, Action::App(AppCmd::Pin(p.clone(), !pinned))));
            }
            let mut send = alloc::vec![MenuItem::new("Desktop (create shortcut)", Action::CreateLink { target: p.clone(), dir: fileops::DESKTOP.into() }).icon(Icon::Monitor)];
            if !rw.is_dir {
                send.push(MenuItem::new("Desktop (copy the file)", Action::SendToDesktop(p.clone())).icon(Icon::File));
            }
            v.push(MenuItem::sub("Send to", send));
            v.push(MenuItem::new("Scan with Watchdog", Action::Scan(p)).icon(Icon::Shield));
        }
        v.push(MenuItem::new("Properties", Action::App(AppCmd::Properties)).hint("Alt+Enter"));
        v
    }

    fn view_items() -> Vec<MenuItem> {
        let l = layout();
        let mut v: Vec<MenuItem> = LAYOUTS.iter().enumerate().map(|(k, n)| MenuItem::new(*n, Action::SetSetting("explorer_layout", k as i32)).checked(l == k as i32)).collect();
        v.push(MenuItem::sep());
        let pane = settings::get("explorer_pane");
        v.push(MenuItem::new("Details pane", Action::SetSetting("explorer_pane", if pane == 2 { 0 } else { 2 })).checked(pane == 2));
        v.push(MenuItem::new("Preview pane", Action::SetSetting("explorer_pane", if pane == 1 { 0 } else { 1 })).checked(pane == 1));
        v.push(MenuItem::sep());
        v.push(MenuItem::new("Item check boxes", Action::SetSetting("item_checkboxes", !settings::on("item_checkboxes") as i32)).checked(settings::on("item_checkboxes")));
        v.push(MenuItem::new("File name extensions", Action::SetSetting("show_ext", !settings::on("show_ext") as i32)).checked(settings::on("show_ext")));
        v.push(MenuItem::new("Hidden items", Action::SetSetting("show_hidden", !settings::on("show_hidden") as i32)).checked(settings::on("show_hidden")));
        v
    }

    fn sort_items() -> Vec<MenuItem> {
        let sort = settings::get("sort_by");
        let group = settings::get("explorer_group");
        let mut v = alloc::vec![
            MenuItem::new("Name", Action::SetSetting("sort_by", 0)).checked(sort == 0),
            MenuItem::new("Date modified", Action::SetSetting("sort_by", 3)).checked(sort == 3),
            MenuItem::new("Type", Action::SetSetting("sort_by", 2)).checked(sort == 2),
            MenuItem::new("Size", Action::SetSetting("sort_by", 1)).checked(sort == 1),
            MenuItem::sep(),
            MenuItem::new("Ascending", Action::SetSetting("sort_desc", 0)).checked(!settings::on("sort_desc")),
            MenuItem::new("Descending", Action::SetSetting("sort_desc", 1)).checked(settings::on("sort_desc")),
            MenuItem::sep(),
            MenuItem::new("Folders first", Action::SetSetting("folders_first", !settings::on("folders_first") as i32)).checked(settings::on("folders_first")),
        ];
        v.push(MenuItem::sub("Group by", ["(None)", "Type", "Date modified", "Size"].iter().enumerate().map(|(k, n)| MenuItem::new(*n, Action::SetSetting("explorer_group", k as i32)).checked(group == k as i32)).collect()));
        v
    }

    fn background_menu(&self, sys: &Sys) -> Vec<MenuItem> {
        let ro = self.read_only(sys);
        let dir = self.t().path.clone();
        let pinned = self.quick.contains(&dir);
        alloc::vec![
            MenuItem::sub("View", Self::view_items()),
            MenuItem::sub("Sort by", Self::sort_items()),
            MenuItem::new("Refresh", Action::App(AppCmd::Refresh)).icon(Icon::Restart).hint("F5"),
            MenuItem::sep(),
            MenuItem::sub("New", alloc::vec![
                MenuItem::new("Folder", Action::Ask { title: "New folder".into(), body: "Name of the new folder:".into(), initial: "New folder".into(), ok: "Create".into(), then: AskThen::NewFolder(dir.clone()) }).icon(Icon::Folder).enabled(!ro).hint("Ctrl+Shift+N"),
                MenuItem::new("Text document", Action::Ask { title: "New text document".into(), body: "Name of the new file:".into(), initial: "New text document.txt".into(), ok: "Create".into(), then: AskThen::NewFile(dir.clone()) }).icon(Icon::Text).enabled(!ro),
            ]),
            MenuItem::new("Paste", Action::Paste(dir.clone())).hint("Ctrl+V").enabled(sys.clipboard.is_some() && !ro),
            MenuItem::new("Select all", Action::App(AppCmd::SelectAll)).hint("Ctrl+A"),
            MenuItem::sep(),
            MenuItem::new(if pinned { "Unpin from Quick access" } else { "Pin to Quick access" }, Action::App(AppCmd::Pin(dir.clone(), !pinned))),
            MenuItem::new("Open in Terminal", Action::Open(AppId::Terminal, Some(dir.clone()))).icon(Icon::Terminal),
            MenuItem::new("Add this folder to desktop", Action::CreateLink { target: dir.clone(), dir: fileops::DESKTOP.into() }).icon(Icon::Monitor),
            MenuItem::new("Scan folder with Watchdog", Action::Scan(dir)).icon(Icon::Shield),
            MenuItem::new("Properties", Action::App(AppCmd::Properties)),
        ]
    }

    fn more_menu(&self) -> Vec<MenuItem> {
        alloc::vec![
            MenuItem::new("Select all", Action::App(AppCmd::SelectAll)).hint("Ctrl+A"),
            MenuItem::new("Select none", Action::App(AppCmd::SelectNone)),
            MenuItem::new("Invert selection", Action::App(AppCmd::InvertSelection)),
            MenuItem::sep(),
            MenuItem::new("Compress to ZIP", Action::App(AppCmd::Compress)).icon(Icon::Archive),
            MenuItem::new("Copy path", Action::CopyText(self.selected_paths().join("\n"))),
            MenuItem::new("Properties", Action::App(AppCmd::Properties)).hint("Alt+Enter"),
            MenuItem::sep(),
            MenuItem::new("Options", Action::Open(AppId::Settings, Some("key:explorer_layout".into()))).icon(Icon::Gear),
        ]
    }

    /// Commands that this window's menus send back to it (via the desktop).
    fn run_cmd(&mut self, c: AppCmd, sys: &mut Sys) {
        match c {
            AppCmd::SelectAll => {
                let n = self.t().rows.len();
                self.tm().sel = alloc::vec![true; n];
            }
            AppCmd::SelectNone => self.tm().clear_sel(),
            AppCmd::InvertSelection => {
                let t = self.tm();
                for s in t.sel.iter_mut() {
                    *s = !*s;
                }
            }
            AppCmd::Compress => self.compress(sys),
            AppCmd::Refresh => self.reload(sys),
            AppCmd::Properties => {
                let mut p = self.selected_paths();
                if p.is_empty() {
                    p.push(self.t().path.clone());
                }
                self.props = Some(build_props(sys, &p));
            }
            AppCmd::Pin(path, pin) => {
                self.quick.retain(|q| *q != path);
                if pin {
                    self.quick.push(path);
                }
                self.save_quick(sys);
            }
            AppCmd::NewFolder => self.new_folder(sys),
            AppCmd::NewFile => self.new_file(sys),
            AppCmd::NewTab(p) => {
                self.tabs.push(Tab::new(&p));
                self.cur = self.tabs.len() - 1;
                self.reload(sys);
            }
            AppCmd::Enqueue(_) | AppCmd::Browser(..) => {}
        }
    }

    // ------------------------------------------------------------ thumbnails

    fn thumb(&mut self, sys: &mut Sys, path: &str, size: i32, budget: &mut i32) -> Option<&(i32, i32, Vec<u32>)> {
        let key = (path.to_string(), size);
        if !self.thumbs.contains_key(&key) {
            if *budget <= 0 {
                self.thumbs_pending = true;
                return None;
            }
            *budget -= 1;
            let made = (|| {
                let data = sys.vfs.read(path).ok()?;
                if data.len() > 12 << 20 {
                    return None;
                }
                let img = crate::formats::image::decode(&data).ok()?;
                let (w, h) = (img.w as i32, img.h as i32);
                // small pictures (icons) stay their own size; bigger ones shrink to fit
                let s = size.min(w.max(h)) as i64;
                let (tw, th) = if w >= h { (s as i32, ((h as i64 * s) / w.max(1) as i64).max(1) as i32) } else { (((w as i64 * s) / h.max(1) as i64).max(1) as i32, s as i32) };
                let t = crate::formats::image::resize(&img, tw as u32, th as u32);
                Some((tw, th, t.px))
            })();
            if self.thumbs.len() > 400 {
                self.thumbs.clear();
            }
            self.thumbs.insert(key.clone(), made);
        }
        self.thumbs.get(&key).and_then(|t| t.as_ref())
    }

    fn draw_icon(&mut self, cv: &mut Canvas, th: &Theme, sys: &mut Sys, i: usize, r: Rect, budget: &mut i32) {
        let row = self.t().rows[i].clone();
        if row.category == magic::Category::Image && r.w >= 40 && settings::on("explorer_thumbs") {
            let p = fs::join(&self.t().path, &row.name);
            if let Some((tw, tth, px)) = self.thumb(sys, &p, r.w.min(r.h), budget).cloned() {
                let ox = r.x + (r.w - tw) / 2;
                let oy = r.y + (r.h - tth) / 2;
                let clip = cv.clip();
                for y in 0..tth {
                    for x in 0..tw {
                        let (dx, dy) = (ox + x, oy + y);
                        if clip.contains(dx, dy) {
                            let p = px[(y * tw + x) as usize];
                            cv.put_a(dx, dy, p & 0xFFFFFF, (p >> 24).max(1));
                        }
                    }
                }
                return;
            }
        }
        let c = if row.warn.is_some() { th.warn } else if row.is_dir { 0xF5C451 } else { th.accent };
        icons::draw(cv, category_icon(row.category, row.is_dir), r, c);
    }
}

// ---------------------------------------------------------------- drawing

impl Explorer {
    fn draw_tabs(&mut self, cv: &mut Canvas, th: &Theme, r: Rect) {
        cv.fill(r, th.bg);
        let tw = ((r.w - 60) / self.tabs.len().max(1) as i32).clamp(90, 220);
        for i in 0..self.tabs.len() {
            let tr = Rect::new(r.x + 6 + i as i32 * tw, r.y + 4, tw - 4, r.h - 4);
            if tr.right() > r.right() - 40 {
                break;
            }
            let active = i == self.cur;
            self.hits.add(tr, T_TAB + i as u32);
            if active {
                cv.round_rect(Rect::new(tr.x, tr.y, tr.w, tr.h + 6), 7, th.surface, 255);
            } else if self.hover == Some(T_TAB + i as u32) {
                cv.round_rect(tr, 7, th.hover, 255);
            }
            icons::draw(cv, Icon::Folder, Rect::new(tr.x + 9, tr.y + 8, 15, 15), 0xF5C451);
            let p = &self.tabs[i].path;
            let name = if p == "/" { "This PC".to_string() } else { fs::file_name(p).to_string() };
            font::draw_fit(cv, tr.x + 31, tr.y + 7, &name, if active { th.text } else { th.dim }, Style::Small, tr.w - 60);
            let xb = Rect::new(tr.right() - 24, tr.y + 4, 20, 20);
            self.hits.add(xb, T_TABX + i as u32);
            if self.hover == Some(T_TABX + i as u32) {
                cv.round_rect(xb, 4, th.hover, 255);
            }
            font::draw_center(cv, xb.x, xb.w, xb.y + 2, "\u{00D7}", th.dim, Style::Body);
        }
        let nb = Rect::new((r.x + 6 + self.tabs.len() as i32 * tw).min(r.right() - 36), r.y + 5, 28, 24);
        self.hits.add(nb, T_NEWTAB);
        if self.hover == Some(T_NEWTAB) {
            cv.round_rect(nb, 5, th.hover, 255);
        }
        font::draw_center(cv, nb.x, nb.w, nb.y + 1, "+", th.text, Style::Title);
    }

    fn tool_button(&mut self, cv: &mut Canvas, th: &Theme, r: Rect, tag: u32, icon: Option<Icon>, label: &str, enabled: bool) {
        self.hits.add(r, tag);
        if self.hover == Some(tag) && enabled {
            cv.round_rect(r, 6, th.hover, 255);
        }
        let c = if enabled { th.text } else { th.faint };
        let mut x = r.x + 8;
        if let Some(i) = icon {
            icons::draw(cv, i, Rect::new(x, r.y + (r.h - 16) / 2, 16, 16), if enabled { th.accent } else { th.faint });
            x += 22;
        }
        if !label.is_empty() {
            font::draw_fit(cv, x, widgets::text_y(r, Style::Body), label, c, Style::Body, r.right() - x - 6);
        }
    }

    fn draw_address(&mut self, cv: &mut Canvas, th: &Theme, ar: Rect, sys: &Sys) {
        self.hits.add(ar, T_ADDR);
        if let Some(text) = &self.addr_edit {
            let t = text.clone();
            widgets::text_field(cv, th, ar, &t, "Type a path", true, sys.blink);
            return;
        }
        cv.round_rect(ar, 6, th.bg, 255);
        cv.round_stroke(ar, 6, th.border, 255);
        let path = self.t().path.clone();
        let mut parts: Vec<(String, String)> = alloc::vec![("This PC".into(), "/".into())];
        let mut acc = String::new();
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            acc.push('/');
            acc.push_str(seg);
            parts.push((seg.to_string(), acc.clone()));
        }
        // show the last crumbs that fit
        let widths: Vec<i32> = parts.iter().map(|(n, _)| font::width(n, Style::Body) + 26).collect();
        let mut start = 0;
        while start + 1 < parts.len() && widths[start..].iter().sum::<i32>() > ar.w - 30 {
            start += 1;
        }
        let mut x = ar.x + 8;
        if start > 0 {
            font::draw(cv, x, widgets::text_y(ar, Style::Body), "\u{2026}", th.dim, Style::Body);
            x += 18;
        }
        for (k, (name, _)) in parts.iter().enumerate().skip(start).take((T_COL - T_CRUMB) as usize) {
            let w = font::width(name, Style::Body).min(ar.right() - x - 20);
            if w <= 10 {
                break;
            }
            let cr = Rect::new(x - 4, ar.y + 3, w + 8, ar.h - 6);
            self.hits.add(cr, T_CRUMB + k as u32);
            if self.hover == Some(T_CRUMB + k as u32) {
                cv.round_rect(cr, 4, th.hover, 255);
            }
            font::draw_fit(cv, x, widgets::text_y(ar, Style::Body), name, th.text, Style::Body, w);
            x += w + 6;
            if k + 1 < parts.len() {
                font::draw(cv, x, widgets::text_y(ar, Style::Body), "\u{203A}", th.faint, Style::Body);
                x += 14;
            }
        }
    }

    fn draw_sidebar(&mut self, cv: &mut Canvas, th: &Theme, sb: Rect, sys: &Sys) {
        cv.fill(sb, th.bg);
        cv.vline(sb.right(), sb.y, sb.h, th.border);
        let old = cv.set_clip(sb.intersect(&cv.clip()));
        let mut y = sb.y + 8;
        let cur = self.t().path.clone();
        let mut entries: Vec<(String, String, Icon, bool)> = alloc::vec![("Home".into(), "/home/ghost".into(), Icon::Home, false)];
        entries.push(("Quick access".into(), String::new(), Icon::Folder, true));
        for q in &self.quick {
            let name = fs::file_name(q).to_string();
            let icon = match name.as_str() {
                "Desktop" => Icon::Monitor,
                "Documents" => Icon::Text,
                "Pictures" => Icon::Image,
                _ => Icon::Folder,
            };
            entries.push((name, q.clone(), icon, false));
        }
        entries.push(("This PC".into(), "/".into(), Icon::Monitor, true));
        for (label, p) in &self.drives {
            entries.push((label.clone(), p.clone(), Icon::Disk, false));
        }
        entries.push(("System".into(), "/system".into(), Icon::Chip, false));
        entries.push(("Quarantine".into(), crate::watchdog::QUARANTINE.into(), Icon::Shield, false));
        let _ = sys;
        for (k, (label, path, icon, header)) in entries.iter().enumerate() {
            if *header && path.is_empty() {
                y += 6;
                font::draw(cv, sb.x + 14, y + 4, label, th.faint, Style::Small);
                y += 24;
                continue;
            }
            let row = Rect::new(sb.x + 6, y, sb.w - 12, 30);
            let tag = T_SIDE + k as u32;
            self.hits.add(row, tag);
            let active = *path == cur;
            let dropping = self.drop_target.as_deref() == Some(path.as_str());
            if active || dropping || self.hover == Some(tag) {
                cv.round_rect(row, 6, if active || dropping { th.accent_soft() } else { th.hover }, 255);
            }
            let ix = if *header { 10 } else { 22 };
            icons::draw(cv, *icon, Rect::new(row.x + ix, row.y + 7, 16, 16), if *icon == Icon::Folder { 0xF5C451 } else { th.accent });
            font::draw_fit(cv, row.x + ix + 26, widgets::text_y(row, Style::Body), label, th.text, Style::Body, row.w - ix - 34);
            y += 32;
        }
        cv.set_clip(old);
    }

    /// Lay out and draw the items. Returns the content height.
    fn draw_items(&mut self, cv: &mut Canvas, th: &Theme, sys: &mut Sys, area: Rect) -> i32 {
        self.item_rects.clear();
        let vis = self.visible();
        let l = layout();
        let scroll = self.t().scroll;
        let checkboxes = settings::on("item_checkboxes");
        let grouping = settings::get("explorer_group") != 0;
        let mut budget = 1;
        let mut y = area.y + 6 - scroll;
        let x0 = area.x + 8;
        let w = area.w - 16;
        let outer = cv.set_clip(area.intersect(&cv.clip()));
        // details header
        if l == L_DETAILS {
            let hy = area.y;
            let labels = ["Name", "Date modified", "Type", "Size"];
            let sort = settings::get("sort_by");
            let sort_col = [0, 3, 2, 1];
            let mut cx = x0;
            for c in 0..4 {
                let cw = if c == 0 { (w - self.col_w[1] - self.col_w[2] - self.col_w[3]).max(140) } else { self.col_w[c] };
                let hr = Rect::new(cx, hy, cw, 30);
                self.hits.add(Rect::new(cx, hy, cw - 4, 30), T_COL + c as u32);
                if self.hover == Some(T_COL + c as u32) {
                    cv.fill(hr, th.hover);
                }
                font::draw_fit(cv, cx + 10, hy + 7, labels[c], if sort == sort_col[c] { th.accent } else { th.dim }, Style::Body, cw - 30);
                if sort == sort_col[c] {
                    font::draw(cv, cx + cw - 18, hy + 6, if settings::on("sort_desc") { "\u{2193}" } else { "\u{2191}" }, th.accent, Style::Body);
                }
                cv.fill_a(Rect::new(hr.right() - 1, hy + 6, 1, 18), th.border, 255);
                self.hits.add(Rect::new(hr.right() - 4, hy, 8, 30), T_COLDRAG + c as u32);
                cx += cw;
            }
            cv.hline(area.x, hy + 30, area.w, th.border);
            y += 30;
        }
        // items live below the details header
        let item_area = if l == L_DETAILS { Rect::new(area.x, area.y + 31, area.w, area.h - 31) } else { area };
        if vis.is_empty() {
            let msg = if self.t().search.is_empty() { "This folder is empty." } else { "No items match your search." };
            font::draw_center(cv, area.x, area.w, item_area.y + 40, msg, th.faint, Style::Body);
            cv.set_clip(outer);
            return 0;
        }
        let old = cv.set_clip(item_area.intersect(&cv.clip()));
        // geometry per layout
        let (cell_w, cell_h, icon) = match l {
            L_XL => (220, 250, 190),
            L_LARGE => (130, 150, 96),
            L_MEDIUM => (104, 104, 48),
            L_SMALL => (220, 26, 18),
            L_LIST => (w, 26, 18),
            L_TILES => (290, 72, 48),
            L_CONTENT => (w, 62, 36),
            _ => (w, 30, 18),
        };
        let cols = if matches!(l, L_DETAILS | L_LIST | L_CONTENT) { 1 } else { (w / cell_w).max(1) };
        let mut col = 0;
        let mut last_group = String::new();
        let name_w_details = (w - self.col_w[1] - self.col_w[2] - self.col_w[3]).max(140);
        for &i in &vis {
            if grouping {
                let g = self.group_of(&self.t().rows[i]);
                if g != last_group {
                    if col != 0 {
                        y += cell_h;
                        col = 0;
                    }
                    y += 6;
                    let tw = font::draw(cv, x0 + 4, y + 4, &g, th.accent, Style::Bold);
                    cv.fill_a(Rect::new(x0 + tw + 16, y + 13, w - tw - 24, 1), th.border, 255);
                    y += 30;
                    last_group = g;
                }
            }
            let r = Rect::new(x0 + col * cell_w, y, cell_w - 4, cell_h - 2);
            self.item_rects.push((i, r));
            let on_screen = r.bottom() >= item_area.y && r.y <= item_area.bottom();
            if on_screen {
                let selected = self.t().sel.get(i).copied().unwrap_or(false);
                let tag = T_ITEM + i as u32;
                self.hits.add(r.intersect(&item_area), tag);
                let focused = self.t().focus == Some(i);
                let dropping = self.drop_target.as_ref().is_some_and(|d| *d == fs::join(&self.t().path, &self.t().rows[i].name));
                if selected || dropping {
                    cv.round_rect(r, 5, th.accent_soft(), 255);
                } else if self.hover == Some(tag) {
                    cv.round_rect(r, 5, th.hover, 255);
                }
                if focused && selected {
                    cv.round_stroke(r, 5, blend(th.accent_soft(), th.accent, 120), 255);
                }
                let row = self.t().rows[i].clone();
                let mut name = display_name(&row.name, row.is_dir);
                if let Some((ri, text)) = &self.rename {
                    if *ri == i {
                        name = text.clone();
                    }
                }
                let renaming = self.rename.as_ref().is_some_and(|(ri, _)| *ri == i);
                let mut tx = r.x + 6;
                if checkboxes && (selected || self.hover == Some(tag)) {
                    let cb = Rect::new(r.x + 4, r.y + 4, 16, 16);
                    cv.round_rect(cb, 3, if selected { th.accent } else { th.surface2 }, 255);
                    cv.round_stroke(cb, 3, th.border, 255);
                    if selected {
                        font::draw(cv, cb.x + 2, cb.y - 1, "\u{2713}", th.on_accent, Style::Small);
                    }
                }
                match l {
                    L_XL | L_LARGE | L_MEDIUM => {
                        let ir = Rect::new(r.x + (r.w - icon) / 2, r.y + 6, icon, icon);
                        self.draw_icon(cv, th, sys, i, ir, &mut budget);
                        let ty = ir.bottom() + 6;
                        let lines = font::wrap(&name, r.w - 8, Style::Small);
                        for (k, line) in lines.iter().take(2).enumerate() {
                            let line = if k == 1 && lines.len() > 2 { format!("{line}\u{2026}") } else { line.clone() };
                            font::draw_fit(cv, r.x + 4 + ((r.w - 8) - font::width(&line, Style::Small).min(r.w - 8)) / 2, ty + k as i32 * 16, &line, th.text, Style::Small, r.w - 8);
                        }
                        if renaming {
                            cv.round_stroke(Rect::new(r.x + 2, ty - 3, r.w - 4, 36), 4, th.accent, 255);
                            if sys.blink {
                                let last = lines.len().clamp(1, 2) as i32 - 1;
                                let lw = lines.get(last as usize).map(|l| font::width(l, Style::Small)).unwrap_or(0).min(r.w - 8);
                                let cx = r.x + 4 + ((r.w - 8) - lw) / 2 + lw + 1;
                                cv.fill(Rect::new(cx.min(r.right() - 4), ty + last * 16, 1, 15), th.text);
                            }
                        }
                    }
                    L_TILES | L_CONTENT => {
                        let ir = Rect::new(r.x + 8 + if checkboxes { 18 } else { 0 }, r.y + (r.h - icon) / 2, icon, icon);
                        self.draw_icon(cv, th, sys, i, ir, &mut budget);
                        tx = ir.right() + 12;
                        let tw = r.right() - tx - 8;
                        font::draw_fit(cv, tx, r.y + 9, &name, th.text, Style::Body, tw);
                        let size = if row.is_dir { String::new() } else { fs::human_size(row.size) };
                        if l == L_TILES {
                            font::draw_fit(cv, tx, r.y + 29, &row.kind, th.dim, Style::Small, tw);
                            font::draw_fit(cv, tx, r.y + 46, &size, th.faint, Style::Small, tw);
                        } else {
                            font::draw_fit(cv, tx, r.y + 31, &format!("{}    {}", row.kind, fmt_time(row.modified)), th.dim, Style::Small, tw - 120);
                            let sw = font::width(&size, Style::Small);
                            font::draw(cv, r.right() - sw - 12, r.y + 31, &size, th.dim, Style::Small);
                        }
                        if renaming {
                            cv.round_stroke(Rect::new(tx - 4, r.y + 5, tw, 24), 4, th.accent, 255);
                            if sys.blink {
                                let cx = (tx + font::width(&name, Style::Body) + 1).min(tx + tw - 8);
                                cv.fill(Rect::new(cx, r.y + 9, 1, 16), th.text);
                            }
                        }
                    }
                    _ => {
                        // details, list, small icons: icon + name on one line
                        if checkboxes {
                            tx += 18;
                        }
                        let ir = Rect::new(tx, r.y + (r.h - icon) / 2, icon, icon);
                        self.draw_icon(cv, th, sys, i, ir, &mut budget);
                        let nx = ir.right() + 10;
                        let nw = if l == L_DETAILS { name_w_details - (nx - r.x) - 8 } else { r.right() - nx - 6 };
                        font::draw_fit(cv, nx, widgets::text_y(r, Style::Body), &name, if row.warn.is_some() { th.warn } else { th.text }, Style::Body, nw);
                        if renaming {
                            cv.round_stroke(Rect::new(nx - 4, r.y + 2, nw + 8, r.h - 4), 4, th.accent, 255);
                            if sys.blink {
                                let cx = (nx + font::width(&name, Style::Body) + 1).min(nx + nw);
                                cv.fill(Rect::new(cx, widgets::text_y(r, Style::Body), 1, 16), th.text);
                            }
                        }
                        if l == L_DETAILS {
                            let mut cx = r.x + name_w_details;
                            let cells = [fmt_time(row.modified), row.kind.clone(), if row.is_dir { String::new() } else { fs::human_size(row.size) }];
                            for (c, text) in cells.iter().enumerate() {
                                let cw = self.col_w[c + 1];
                                if c == 2 {
                                    let sw = font::width(text, Style::Body);
                                    font::draw(cv, cx + cw - sw - 14, widgets::text_y(r, Style::Body), text, th.dim, Style::Body);
                                } else {
                                    font::draw_fit(cv, cx + 10, widgets::text_y(r, Style::Body), text, th.dim, Style::Body, cw - 20);
                                }
                                cx += cw;
                            }
                        }
                    }
                }
            }
            col += 1;
            if col >= cols {
                col = 0;
                y += cell_h;
            }
        }
        if col != 0 {
            y += cell_h;
        }
        // rubber band
        if let Some(Drag::Band { x0: bx, y0: by, x1, y1 }) = self.drag {
            let band = Rect::new(bx.min(x1), by.min(y1) - scroll, (bx - x1).abs(), (by - y1).abs());
            cv.fill_a(band, th.accent, 40);
            cv.round_stroke(band, 2, th.accent, 200);
        }
        cv.set_clip(old);
        cv.set_clip(outer);
        y + scroll - area.y + 12
    }

    fn draw_pane(&mut self, cv: &mut Canvas, th: &Theme, sys: &mut Sys, dp: Rect, preview: bool) {
        cv.fill(dp, th.surface);
        cv.vline(dp.x, dp.y, dp.h, th.border);
        let x = dp.x + 18;
        let w = dp.w - 36;
        let sel = self.t().selected();
        let old = cv.set_clip(dp.intersect(&cv.clip()));
        if sel.len() > 1 {
            icons::draw(cv, Icon::File, Rect::new(dp.x + (dp.w - 64) / 2, dp.y + 40, 64, 64), th.accent);
            let total: u64 = sel.iter().map(|&i| self.t().rows[i].size).sum();
            font::draw_center(cv, dp.x, dp.w, dp.y + 120, &format!("{} items selected", sel.len()), th.text, Style::Bold);
            font::draw_center(cv, dp.x, dp.w, dp.y + 146, &fs::human_size(total), th.dim, Style::Body);
            cv.set_clip(old);
            return;
        }
        let Some(&i) = sel.first() else {
            icons::draw(cv, Icon::Folder, Rect::new(dp.x + (dp.w - 64) / 2, dp.y + 40, 64, 64), 0xF5C451);
            let p = self.t().path.clone();
            font::draw_center(cv, dp.x, dp.w, dp.y + 120, if p == "/" { "This PC" } else { fs::file_name(&p) }, th.text, Style::Bold);
            font::draw_center(cv, dp.x, dp.w, dp.y + 146, &format!("{} items", self.t().rows.len()), th.faint, Style::Body);
            if preview {
                font::draw_center(cv, dp.x, dp.w, dp.y + 172, "Select a file to preview.", th.faint, Style::Body);
            }
            cv.set_clip(old);
            return;
        };
        let row = self.t().rows[i].clone();
        let path = fs::join(&self.t().path, &row.name);
        if preview && !row.is_dir {
            let mut y = dp.y + 16;
            if row.category == magic::Category::Image {
                let mut b = 2;
                let size = w.min(dp.h - 120).max(60);
                if let Some((tw, tth, px)) = self.thumb(sys, &path, size, &mut b).cloned() {
                    let ox = dp.x + (dp.w - tw) / 2;
                    for yy in 0..tth {
                        for xx in 0..tw {
                            let p = px[(yy * tw + xx) as usize];
                            cv.put_a(ox + xx, y + yy, p & 0xFFFFFF, (p >> 24).max(1));
                        }
                    }
                }
            } else {
                let head = sys.vfs.read_head(&path, 6000).unwrap_or_default();
                let printable = head.iter().filter(|&&b| b == b'\n' || b == b'\t' || (32..127).contains(&b) || b >= 0x80).count();
                if !head.is_empty() && printable * 100 / head.len() > 90 {
                    let text = String::from_utf8_lossy(&head).into_owned();
                    for line in text.lines().take(((dp.h - 80) / 18) as usize) {
                        let line = line.replace('\t', "    ");
                        font::draw_fit(cv, x - 6, y, &line, th.text, Style::Mono, w + 12);
                        y += 18;
                    }
                } else {
                    icons::draw(cv, category_icon(row.category, false), Rect::new(dp.x + (dp.w - 64) / 2, y + 30, 64, 64), th.accent);
                    font::draw_center(cv, dp.x, dp.w, y + 110, "No preview available.", th.faint, Style::Body);
                }
            }
            font::draw_fit(cv, x, dp.bottom() - 46, &row.name, th.text, Style::Bold, w);
            font::draw_fit(cv, x, dp.bottom() - 26, &format!("{}  -  {}", row.kind, fs::human_size(row.size)), th.dim, Style::Small, w);
            cv.set_clip(old);
            return;
        }
        // details pane
        let icol = if row.warn.is_some() { th.warn } else { th.accent };
        let mut b = 1;
        let ir = Rect::new(dp.x + (dp.w - 72) / 2, dp.y + 24, 72, 72);
        self.draw_icon(cv, th, sys, i, ir, &mut b);
        let _ = icol;
        let mut y = dp.y + 108;
        for line in font::wrap(&row.name, w, Style::Bold).iter().take(3) {
            font::draw_center(cv, dp.x, dp.w, y, line, th.text, Style::Bold);
            y += 20;
        }
        y += 14;
        let field = |cv: &mut Canvas, y: &mut i32, label: &str, value: &str, c: u32| {
            font::draw(cv, x, *y, label, th.faint, Style::Small);
            *y += 17;
            for l in widgets::wrap(value, w).iter().take(3) {
                font::draw_fit(cv, x, *y, l, c, Style::Body, w);
                *y += 19;
            }
            *y += 8;
        };
        if row.is_dir {
            let n = sys.vfs.list(&path).map(|l| l.len()).unwrap_or(0);
            field(cv, &mut y, "Type", "File folder", th.text);
            field(cv, &mut y, "Contains", &format!("{n} items"), th.text);
        } else {
            let head = sys.vfs.read_head(&path, 70_000).unwrap_or_default();
            let t = magic::identify_named(&row.name, &head);
            field(cv, &mut y, "Real type (by content)", t.name, th.text);
            field(cv, &mut y, "Size", &format!("{} ({} bytes)", fs::human_size(row.size), row.size), th.dim);
            field(cv, &mut y, "Date modified", &fmt_time(row.modified), th.dim);
            if let Some(wn) = &row.warn {
                field(cv, &mut y, "Warning", wn, th.warn);
            }
            let findings = crate::watchdog::scan(&path, &head);
            if !settings::on("wd_enabled") {
                field(cv, &mut y, "Watchdog", "Protection is off", th.faint);
            } else if findings.is_empty() {
                field(cv, &mut y, "Watchdog", "No threats found", th.ok);
            } else {
                let f = &findings[0];
                field(cv, &mut y, "Watchdog", &format!("{} ({})", f.rule, f.severity.label()), th.bad);
            }
        }
        cv.set_clip(old);
    }

    fn draw_props(&mut self, cv: &mut Canvas, th: &Theme, r: Rect) {
        let Some(p) = &self.props else { return };
        cv.fill_a(r, 0x000000, 110);
        let w = 460.min(r.w - 40);
        let h = (66 + p.rows.len() as i32 * 28 + 76).min(r.h - 40);
        let pr = Rect::new(r.x + (r.w - w) / 2, r.y + (r.h - h) / 2, w, h);
        // opaque, so the items underneath don't show through
        if th.shadows {
            cv.shadow(pr, th.radius, 160);
        }
        cv.round_rect(pr, th.radius, th.surface, 255);
        cv.round_stroke(pr, th.radius, th.border, 255);
        let x = pr.x + 24;
        let fw = pr.w - 48;
        font::draw_fit(cv, x, pr.y + 20, &p.title, th.text, Style::Title, fw);
        let mut y = pr.y + 66;
        for (label, value) in &p.rows {
            font::draw_fit(cv, x, y, label, th.dim, Style::Body, 130);
            font::draw_fit(cv, x + 140, y, value, th.text, Style::Body, fw - 140);
            y += 28;
        }
        self.hits.add(pr, T_PROPS);
        let b = Rect::new(pr.right() - 112, pr.bottom() - 54, 88, 34);
        self.hits.add(b, T_PROPS_CLOSE);
        widgets::button(cv, th, b, "OK", true, self.hover == Some(T_PROPS_CLOSE));
    }
}

/// Totals and facts for the Properties dialog (folders are counted recursively).
fn build_props(sys: &Sys, paths: &[String]) -> Props {
    let (mut files, mut folders, mut bytes) = (0u64, 0u64, 0u64);
    for path in paths {
        let mut stack = alloc::vec![path.clone()];
        let mut guard = 0;
        while let Some(q) = stack.pop() {
            guard += 1;
            if guard > 20_000 {
                break;
            }
            if sys.vfs.is_dir(&q) {
                if q != *path {
                    folders += 1;
                }
                for e in sys.vfs.list(&q).unwrap_or_default() {
                    stack.push(fs::join(&q, &e.name));
                }
            } else if let Ok(st) = sys.vfs.stat(&q) {
                files += 1;
                bytes += st.size;
            }
        }
    }
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    let title = if let [p0] = paths {
        let st = sys.vfs.stat(p0).ok();
        let is_dir = st.as_ref().is_some_and(|s| s.is_dir);
        let kind = if is_dir {
            "File folder".to_string()
        } else {
            let head = sys.vfs.read_head(p0, 4096).unwrap_or_default();
            magic::identify_named(fs::file_name(p0), &head).name.to_string()
        };
        rows.push(("Type", kind));
        rows.push(("Location", fs::parent(p0)));
        rows.push(("Size", format!("{} ({bytes} bytes)", fs::human_size(bytes))));
        if is_dir {
            rows.push(("Contains", format!("{files} files, {folders} folders")));
        }
        rows.push(("Modified", fmt_time(st.as_ref().map(|s| s.modified).unwrap_or(0))));
        let (fstype, ro, mount) = sys.vfs.fs_info(p0);
        rows.push(("Drive", format!("{mount} ({fstype})")));
        rows.push(("Attributes", format!("{}{}", if ro { "Read-only" } else { "Read/write" }, if fs::file_name(p0).starts_with('.') { ", hidden" } else { "" })));
        let name = if p0 == "/" { "This PC" } else { fs::file_name(p0) };
        format!("{name} - Properties")
    } else {
        rows.push(("Items", format!("{files} files, {folders} folders")));
        rows.push(("Total size", format!("{} ({bytes} bytes)", fs::human_size(bytes))));
        rows.push(("Location", paths.first().map(|p| fs::parent(p)).unwrap_or_default()));
        format!("{} items - Properties", paths.len())
    };
    Props { title, rows }
}

// ---------------------------------------------------------------- the app

impl App for Explorer {
    fn id(&self) -> AppId {
        AppId::Explorer
    }
    fn title(&self) -> String {
        let p = &self.t().path;
        if p == "/" { "This PC - Files".into() } else { format!("{} - Files", fs::file_name(p)) }
    }
    fn default_size(&self) -> (i32, i32) {
        (1180, 720)
    }

    fn command(&mut self, c: AppCmd, sys: &mut Sys) {
        self.run_cmd(c, sys);
    }

    fn wants_close(&self) -> bool {
        self.close
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        let t = self.t();
        if sys.vfs.version != t.seen_gen || settings::generation() != t.seen_settings {
            self.reload(sys);
            return true;
        }
        if self.thumbs_pending {
            self.thumbs_pending = false;
            return true;
        }
        false
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        self.drives = crate::storage::volumes::volumes()
            .into_iter()
            .filter_map(|v| {
                let name = v.display_name();
                v.mount.map(|m| (name, m))
            })
            .collect();
        // tabs
        self.draw_tabs(cv, th, Rect::new(r.x, r.y, r.w, 34));
        // navigation row
        let ny = r.y + 38;
        let t = self.t();
        let (cb, cf, cu) = (!t.back.is_empty(), !t.fwd.is_empty(), t.path != "/");
        self.tool_button(cv, th, Rect::new(r.x + 8, ny, 32, 32), T_BACK, Some(Icon::Back), "", cb);
        self.tool_button(cv, th, Rect::new(r.x + 42, ny, 32, 32), T_FWD, Some(Icon::Forward), "", cf);
        self.tool_button(cv, th, Rect::new(r.x + 76, ny, 32, 32), T_UP, Some(Icon::Up), "", cu);
        self.tool_button(cv, th, Rect::new(r.x + 110, ny, 32, 32), T_REFRESH, Some(Icon::Restart), "", true);
        let sw = 240.min(r.w / 4);
        let ar = Rect::new(r.x + 150, ny, r.w - sw - 168, 32);
        self.draw_address(cv, th, ar, sys);
        let sr = Rect::new(ar.right() + 8, ny, sw, 32);
        self.hits.add(sr, T_SEARCH);
        let placeholder = format!("Search {}", if self.t().path == "/" { "This PC" } else { fs::file_name(&self.t().path) });
        let q = self.t().search.clone();
        widgets::text_field(cv, th, sr, &q, &placeholder, self.search_focus, sys.blink);
        // command bar
        let cy = ny + 40;
        cv.hline(r.x, cy - 3, r.w, th.border);
        let ro = self.read_only(sys);
        let has_sel = !self.t().selected().is_empty();
        let single = self.t().selected().len() == 1;
        // (width, tag, icon, label, enabled, drop-down chevron, gap after)
        let specs: [(i32, u32, Icon, &str, bool, bool, i32); 9] = [
            (84, T_NEW, Icon::Plus, "New", !ro, true, 10),
            (36, T_CUT, Icon::Cut, "", has_sel && !ro, false, 2),
            (36, T_COPY, Icon::Copy, "", has_sel, false, 2),
            (36, T_PASTE, Icon::Paste, "", sys.clipboard.is_some() && !ro, false, 2),
            (36, T_RENAME, Icon::Rename, "", single && !ro, false, 2),
            (36, T_DELETE, Icon::Trash, "", has_sel && !ro, false, 10),
            (88, T_SORT, Icon::Sort, "Sort", true, true, 2),
            (88, T_VIEW, Icon::Grid, "View", true, true, 10),
            (36, T_MORE, Icon::More, "", true, false, 0),
        ];
        let pane = settings::get("explorer_pane");
        let pane_label = match pane {
            1 => "Preview",
            2 => "Details",
            _ => "Panes",
        };
        let pane_r = Rect::new(r.right() - 112, cy + 2, 104, 32);
        let mut x = r.x + 8;
        for (k, (w, tag, icon, label, en, chevron, gap)) in specs.into_iter().enumerate() {
            let br = Rect::new(x, cy + 2, w, 32);
            if br.right() > pane_r.x - 4 {
                break;
            }
            self.tool_button(cv, th, br, tag, Some(icon), label, en);
            if chevron {
                chevron_down(cv, br.right() - 14, br.y + 15, if en { th.dim } else { th.faint });
            }
            x += w + gap;
            if gap > 2 && k + 1 < specs.len() {
                cv.fill(Rect::new(x - gap / 2 - 1, cy + 9, 1, 18), th.border);
            }
        }
        self.tool_button(cv, th, pane_r, T_PANE, Some(Icon::Panes), pane_label, true);
        // tooltips for the icon-only buttons
        let tip = match self.hover {
            Some(T_CUT) => "Cut (Ctrl+X)",
            Some(T_COPY) => "Copy (Ctrl+C)",
            Some(T_PASTE) => "Paste (Ctrl+V)",
            Some(T_RENAME) => "Rename (F2)",
            Some(T_DELETE) => "Delete (Del)",
            _ => "",
        };
        // body
        let by = cy + 40;
        cv.hline(r.x, by - 2, r.w, th.border);
        let status_h = 28;
        let body = Rect::new(r.x, by, r.w, r.bottom() - by - status_h);
        let side_w = 220.min(r.w / 4);
        let pane_w = if pane != 0 { 300.min(r.w / 3) } else { 0 };
        self.draw_sidebar(cv, th, Rect::new(body.x, body.y, side_w, body.h), sys);
        let content = Rect::new(body.x + side_w + 1, body.y, body.w - side_w - 1 - pane_w, body.h);
        self.content = content;
        self.hits.add(content, T_CONTENT);
        let total_h = self.draw_items(cv, th, sys, content);
        let max_scroll = (total_h - content.h).max(0);
        let t = self.tm();
        t.scroll = t.scroll.clamp(0, max_scroll);
        widgets::scrollbar(cv, th, content, self.t().scroll, total_h);
        if pane != 0 {
            self.draw_pane(cv, th, sys, Rect::new(content.right(), body.y, pane_w, body.h), pane == 1);
        }
        // status bar
        let sb = Rect::new(r.x, r.bottom() - status_h, r.w, status_h);
        cv.fill(sb, th.bg);
        cv.hline(sb.x, sb.y, sb.w, th.border);
        let vis = self.visible().len();
        let sel = self.t().selected();
        let mut status = format!("{vis} item{}", if vis == 1 { "" } else { "s" });
        if !sel.is_empty() {
            let bytes: u64 = sel.iter().map(|&i| self.t().rows[i].size).sum();
            status.push_str(&format!("    {} selected    {}", sel.len(), fs::human_size(bytes)));
        }
        if !tip.is_empty() {
            status = tip.to_string();
        }
        if let Some(Drag::Items { moved: true, .. }) = self.drag {
            status = match &self.drop_target {
                Some(t) => format!("{} to {}  (hold Ctrl to copy)", if crate::input::held().ctrl { "Copy" } else { "Move" }, if t == "/" { "This PC" } else { fs::file_name(t) }),
                None => "Drop on a folder to move items there".into(),
            };
        }
        font::draw_fit(cv, sb.x + 14, sb.y + 6, &status, th.dim, Style::Small, sb.w - 120);
        // view switch (details / large icons) like Windows
        let l = layout();
        let vd = Rect::new(sb.right() - 62, sb.y + 3, 26, 22);
        let vi = Rect::new(sb.right() - 32, sb.y + 3, 26, 22);
        self.hits.add(vd, T_VIEW_DETAILS);
        self.hits.add(vi, T_VIEW_ICONS);
        cv.round_rect(vd, 4, if l == L_DETAILS { th.accent_soft() } else if self.hover == Some(T_VIEW_DETAILS) { th.hover } else { th.bg }, 255);
        cv.round_rect(vi, 4, if l == L_LARGE { th.accent_soft() } else if self.hover == Some(T_VIEW_ICONS) { th.hover } else { th.bg }, 255);
        for k in 0..3 {
            cv.fill(Rect::new(vd.x + 6, vd.y + 6 + k * 4, 14, 2), th.dim);
        }
        for (dx, dy) in [(0, 0), (7, 0), (0, 7), (7, 7)] {
            cv.fill(Rect::new(vi.x + 7 + dx, vi.y + 4 + dy, 5, 5), th.dim);
        }
        if self.props.is_some() {
            self.draw_props(cv, th, r);
        }
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        let mods = crate::input::held();
        match ev {
            Mouse::Move { x, y, held } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let mut changed = h != self.hover;
                self.hover = h;
                match self.drag {
                    Some(Drag::Band { x0, y0, .. }) if held => {
                        let scroll = self.t().scroll;
                        let (bx, byy) = (x, y + scroll);
                        self.drag = Some(Drag::Band { x0, y0, x1: bx, y1: byy });
                        let band = Rect::new(x0.min(bx), y0.min(byy), (x0 - bx).abs(), (y0 - byy).abs());
                        let hits: Vec<usize> = self.item_rects.iter().filter(|(_, ir)| !Rect::new(ir.x, ir.y + scroll, ir.w, ir.h).intersect(&band).is_empty()).map(|(i, _)| *i).collect();
                        let t = self.tm();
                        if !mods.ctrl {
                            t.sel = alloc::vec![false; t.rows.len()];
                        }
                        for i in hits {
                            if i < t.sel.len() {
                                t.sel[i] = true;
                            }
                        }
                        changed = true;
                    }
                    Some(Drag::Items { x0, y0, moved, .. }) if held => {
                        let moved = moved || (x - x0).abs() + (y - y0).abs() > 8;
                        self.drag = Some(Drag::Items { x0, y0, x, y, moved });
                        if moved {
                            // what's under the pointer: a folder item or a sidebar entry
                            let target = match h {
                                Some(t) if t >= T_ITEM => {
                                    let i = (t - T_ITEM) as usize;
                                    let tab = self.t();
                                    (tab.rows.get(i).is_some_and(|r| r.is_dir) && !tab.sel.get(i).copied().unwrap_or(false)).then(|| fs::join(&tab.path, &tab.rows[i].name))
                                }
                                Some(t) if (T_SIDE..T_CONTENT).contains(&t) => self.sidebar_path(t).filter(|p| *p != self.t().path),
                                _ => None,
                            };
                            if target != self.drop_target {
                                self.drop_target = target;
                            }
                            changed = true;
                        }
                    }
                    Some(Drag::Column { col, x0, w0 }) if held => {
                        self.col_w[col.max(1)] = (w0 + x - x0).clamp(60, 600);
                        changed = true;
                    }
                    _ => {}
                }
                changed
            }
            Mouse::Wheel { lines, .. } => {
                if mods.ctrl {
                    // Ctrl+wheel cycles icon sizes like Windows
                    let order = [L_DETAILS, L_LIST, L_SMALL, L_MEDIUM, L_LARGE, L_XL];
                    let pos = order.iter().position(|&l| l == layout()).unwrap_or(0) as i32;
                    let next = (pos + if lines > 0 { 1 } else { -1 }).clamp(0, order.len() as i32 - 1);
                    settings::set("explorer_layout", order[next as usize]);
                    crate::ui::save_settings(sys);
                    return true;
                }
                let t = self.tm();
                t.scroll = (t.scroll - lines * 48).max(0);
                true
            }
            Mouse::Up { x, y } => {
                let drag = self.drag.take();
                if let Some(Drag::Items { moved: true, .. }) = drag {
                    // drop on a folder item or a sidebar folder (worked out while moving)
                    if let Some(dir) = self.drop_target.take() {
                        let paths = self.selected_paths();
                        let copy = crate::input::held().ctrl;
                        let n = fileops::transfer(sys, &paths, &dir, copy);
                        if n > 0 {
                            self.reload(sys);
                        }
                    }
                    return true;
                }
                if let Some(Drag::Items { moved: false, .. }) = drag {
                    // a plain click selects just this item (or opens it in single-click mode)
                    if !mods.ctrl && !mods.shift {
                        if let Some((t, _)) = self.hits.at(x, y) {
                            if t >= T_ITEM {
                                let i = (t - T_ITEM) as usize;
                                self.tm().select_only(i);
                                if settings::on("single_click") {
                                    self.open_row(i, sys);
                                }
                            }
                        }
                    }
                }
                self.drop_target = None;
                drag.is_some()
            }
            Mouse::Down { x, y, right, double } => {
                let hit = self.hits.at(x, y).map(|(t, _)| t);
                if self.props.is_some() {
                    if hit == Some(T_PROPS_CLOSE) || hit != Some(T_PROPS) {
                        self.props = None;
                    }
                    return true;
                }
                let was_rename = self.rename.is_some();
                if was_rename && hit.is_none_or(|t| t < T_ITEM || Some((t - T_ITEM) as usize) != self.rename.as_ref().map(|r| r.0)) {
                    self.commit_rename(sys);
                }
                self.search_focus = hit == Some(T_SEARCH);
                if hit != Some(T_ADDR) {
                    self.addr_edit = None;
                }
                match hit {
                    Some(T_BACK) => {
                        let t = self.tm();
                        if let Some(p) = t.back.pop() {
                            let cur = core::mem::replace(&mut t.path, p);
                            t.fwd.push(cur);
                            self.after_nav(sys);
                        }
                    }
                    Some(T_FWD) => {
                        let t = self.tm();
                        if let Some(p) = t.fwd.pop() {
                            let cur = core::mem::replace(&mut t.path, p);
                            t.back.push(cur);
                            self.after_nav(sys);
                        }
                    }
                    Some(T_UP) => {
                        let p = fs::parent(&self.t().path);
                        self.navigate(&p, sys);
                    }
                    Some(T_REFRESH) => self.reload(sys),
                    Some(T_ADDR) => {
                        if self.addr_edit.is_none() {
                            self.addr_edit = Some(self.t().path.clone());
                        }
                    }
                    Some(t) if (T_CRUMB..T_COL).contains(&t) => {
                        let path = self.t().path.clone();
                        let k = (t - T_CRUMB) as usize;
                        let target = if k == 0 { "/".to_string() } else { format!("/{}", path.split('/').filter(|s| !s.is_empty()).take(k).collect::<Vec<_>>().join("/")) };
                        self.navigate(&target, sys);
                    }
                    Some(T_NEWTAB) => {
                        let p = self.t().path.clone();
                        self.tabs.push(Tab::new(&p));
                        self.cur = self.tabs.len() - 1;
                        self.reload(sys);
                    }
                    Some(t) if (T_TABX..T_SIDE).contains(&t) => self.close_tab((t - T_TABX) as usize, sys),
                    Some(t) if (T_TAB..T_TABX).contains(&t) => {
                        self.cur = (t - T_TAB) as usize;
                        self.reload(sys);
                    }
                    Some(T_NEW) => sys.actions.push(Action::ContextMenu(alloc::vec![
                        MenuItem::new("Folder", Action::App(AppCmd::NewFolder)).icon(Icon::Folder).hint("Ctrl+Shift+N"),
                        MenuItem::new("Text document", Action::App(AppCmd::NewFile)).icon(Icon::Text),
                    ])),
                    Some(T_CUT) => self.set_clipboard(sys, true),
                    Some(T_COPY) => self.set_clipboard(sys, false),
                    Some(T_PASTE) => {
                        let dir = self.t().path.clone();
                        fileops::paste(sys, &dir);
                    }
                    Some(T_RENAME) => self.start_rename(),
                    Some(T_DELETE) => self.delete(sys),
                    Some(T_SORT) => sys.actions.push(Action::ContextMenu(Self::sort_items())),
                    Some(T_VIEW) => sys.actions.push(Action::ContextMenu(Self::view_items())),
                    Some(T_MORE) => sys.actions.push(Action::ContextMenu(self.more_menu())),
                    Some(T_PANE) => sys.actions.push(Action::ContextMenu(alloc::vec![
                        MenuItem::new("Details pane", Action::SetSetting("explorer_pane", 2)).checked(settings::get("explorer_pane") == 2),
                        MenuItem::new("Preview pane", Action::SetSetting("explorer_pane", 1)).checked(settings::get("explorer_pane") == 1),
                        MenuItem::new("None", Action::SetSetting("explorer_pane", 0)).checked(settings::get("explorer_pane") == 0),
                    ])),
                    Some(T_VIEW_DETAILS) => {
                        settings::set("explorer_layout", L_DETAILS);
                        crate::ui::save_settings(sys);
                    }
                    Some(T_VIEW_ICONS) => {
                        settings::set("explorer_layout", L_LARGE);
                        crate::ui::save_settings(sys);
                    }
                    Some(t) if (T_COLDRAG..T_TAB).contains(&t) => {
                        let col = ((t - T_COLDRAG) as usize).max(1).min(3);
                        self.drag = Some(Drag::Column { col, x0: x, w0: self.col_w[col] });
                    }
                    Some(t) if (T_COL..T_COLDRAG).contains(&t) => {
                        let sort = [0, 3, 2, 1][(t - T_COL) as usize];
                        if settings::get("sort_by") == sort {
                            settings::set("sort_desc", !settings::on("sort_desc") as i32);
                        } else {
                            settings::set("sort_by", sort);
                        }
                        crate::ui::save_settings(sys);
                    }
                    Some(t) if (T_SIDE..T_CONTENT).contains(&t) => {
                        if let Some(p) = self.sidebar_path(t) {
                            if right {
                                let pinned = self.quick.contains(&p);
                                sys.actions.push(Action::ContextMenu(alloc::vec![
                                    MenuItem::new("Open in new tab", Action::App(AppCmd::NewTab(p.clone()))),
                                    MenuItem::new(if pinned { "Unpin from Quick access" } else { "Pin to Quick access" }, Action::App(AppCmd::Pin(p, !pinned))),
                                ]));
                            } else {
                                self.navigate(&p, sys);
                            }
                        }
                    }
                    Some(t) if t >= T_ITEM => {
                        let i = (t - T_ITEM) as usize;
                        let now = crate::time::uptime_ms();
                        let dbl = double || (self.last_click.1 == Some(i) && now - self.last_click.0 < 450);
                        self.last_click = (now, Some(i));
                        if dbl && !right && !settings::on("single_click") {
                            self.open_row(i, sys);
                            return true;
                        }
                        let tab = self.tm();
                        if mods.ctrl && !right {
                            if i < tab.sel.len() {
                                tab.sel[i] = !tab.sel[i];
                            }
                            tab.anchor = Some(i);
                            tab.focus = Some(i);
                        } else if mods.shift && !right {
                            let a = tab.anchor.unwrap_or(i);
                            let vis = self.visible();
                            let (pa, pb) = (vis.iter().position(|&v| v == a).unwrap_or(0), vis.iter().position(|&v| v == i).unwrap_or(0));
                            let tab = self.tm();
                            tab.sel = alloc::vec![false; tab.rows.len()];
                            for &v in &vis[pa.min(pb)..=pa.max(pb)] {
                                tab.sel[v] = true;
                            }
                            tab.focus = Some(i);
                        } else if !tab.sel.get(i).copied().unwrap_or(false) {
                            tab.select_only(i);
                        } else {
                            tab.focus = Some(i);
                        }
                        if right {
                            let items = self.item_menu(i, sys);
                            sys.actions.push(Action::ContextMenu(items));
                        } else {
                            self.drag = Some(Drag::Items { x0: x, y0: y, x, y, moved: false });
                        }
                    }
                    Some(T_CONTENT) => {
                        if right {
                            self.tm().clear_sel();
                            let items = self.background_menu(sys);
                            sys.actions.push(Action::ContextMenu(items));
                        } else {
                            if !mods.ctrl {
                                self.tm().clear_sel();
                            }
                            let s = self.t().scroll;
                            self.drag = Some(Drag::Band { x0: x, y0: y + s, x1: x, y1: y + s });
                        }
                    }
                    _ => {}
                }
                true
            }
        }
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        let ctrl = k.mods.ctrl;
        if self.props.is_some() {
            if matches!(k.key, Key::Escape | Key::Enter) {
                self.props = None;
            }
            return true;
        }
        if let Some((_, text)) = &mut self.rename {
            match k.key {
                Key::Enter => self.commit_rename(sys),
                Key::Escape => self.rename = None,
                key => {
                    widgets::edit_line(text, key);
                }
            }
            return true;
        }
        if let Some(text) = &mut self.addr_edit {
            match k.key {
                Key::Enter => {
                    let target = text.trim().to_string();
                    self.addr_edit = None;
                    if sys.vfs.is_dir(&target) {
                        self.navigate(&target, sys);
                    } else if sys.vfs.exists(&target) {
                        sys.open_file(&target);
                    } else {
                        sys.notify("Can't find that location", &target, Level::Warning);
                    }
                }
                Key::Escape => self.addr_edit = None,
                key => {
                    widgets::edit_line(text, key);
                }
            }
            return true;
        }
        if self.search_focus {
            match k.key {
                Key::Escape => {
                    self.search_focus = false;
                    self.tm().search.clear();
                }
                Key::Enter | Key::Down => self.search_focus = false,
                key => {
                    let t = self.tm();
                    widgets::edit_line(&mut t.search, key);
                    t.scroll = 0;
                    // items the search hides can't stay selected
                    let mut shown = alloc::vec![false; self.t().rows.len()];
                    for i in self.visible() {
                        shown[i] = true;
                    }
                    for (s, shown) in self.tm().sel.iter_mut().zip(shown) {
                        *s &= shown;
                    }
                }
            }
            return true;
        }
        let vis = self.visible();
        let cols = match layout() {
            L_XL => (self.content.w - 16) / 220,
            L_LARGE => (self.content.w - 16) / 130,
            L_MEDIUM => (self.content.w - 16) / 104,
            L_SMALL => (self.content.w - 16) / 220,
            L_TILES => (self.content.w - 16) / 290,
            _ => 1,
        }
        .max(1) as usize;
        let move_focus = |me: &mut Self, delta: isize, extend: bool| {
            if vis.is_empty() {
                return;
            }
            let pos = me.t().focus.and_then(|f| vis.iter().position(|&v| v == f)).map(|p| p as isize).unwrap_or(-1);
            let np = (pos + delta).clamp(0, vis.len() as isize - 1) as usize;
            let i = vis[np];
            if extend {
                let t = me.tm();
                let a = t.anchor.unwrap_or(i);
                let pa = vis.iter().position(|&v| v == a).unwrap_or(np);
                t.sel = alloc::vec![false; t.rows.len()];
                for &v in &vis[pa.min(np)..=pa.max(np)] {
                    t.sel[v] = true;
                }
                t.focus = Some(i);
            } else {
                me.tm().select_only(i);
            }
        };
        match k.key {
            Key::Char('a') | Key::Char('A') if ctrl => {
                let n = self.t().rows.len();
                self.tm().sel = alloc::vec![true; n];
            }
            Key::Char('c') | Key::Char('C') if ctrl && k.mods.shift => {
                let p = self.selected_paths().join("\n");
                sys.actions.push(Action::CopyText(p));
            }
            Key::Char('c') | Key::Char('C') if ctrl => self.set_clipboard(sys, false),
            Key::Char('x') | Key::Char('X') if ctrl => self.set_clipboard(sys, true),
            Key::Char('v') | Key::Char('V') if ctrl => {
                let dir = self.t().path.clone();
                fileops::paste(sys, &dir);
            }
            Key::Char('n') | Key::Char('N') if ctrl && k.mods.shift => self.new_folder(sys),
            Key::Char('t') | Key::Char('T') if ctrl => {
                let p = self.t().path.clone();
                self.tabs.push(Tab::new(&p));
                self.cur = self.tabs.len() - 1;
                self.reload(sys);
            }
            Key::Char('w') | Key::Char('W') if ctrl => self.close_tab(self.cur, sys),
            Key::Char('f') | Key::Char('F') | Key::Char('e') | Key::Char('E') if ctrl => self.search_focus = true,
            Key::Char('l') | Key::Char('L') if ctrl => self.addr_edit = Some(self.t().path.clone()),
            Key::Tab if ctrl => {
                self.cur = (self.cur + 1) % self.tabs.len();
                self.reload(sys);
            }
            Key::Enter if k.mods.alt => self.run_cmd(AppCmd::Properties, sys),
            Key::Enter => {
                let sel = self.t().selected();
                if let [i] = sel[..] {
                    self.open_row(i, sys);
                } else {
                    for i in sel {
                        if !self.t().rows[i].is_dir {
                            let p = fs::join(&self.t().path, &self.t().rows[i].name);
                            sys.open_file(&p);
                        }
                    }
                }
            }
            Key::F(2) => self.start_rename(),
            Key::F(5) => self.reload(sys),
            Key::Delete => self.delete(sys),
            Key::Backspace => {
                let p = fs::parent(&self.t().path);
                self.navigate(&p, sys);
            }
            Key::Up if k.mods.alt => {
                let p = fs::parent(&self.t().path);
                self.navigate(&p, sys);
            }
            Key::Left if k.mods.alt => {
                let t = self.tm();
                if let Some(p) = t.back.pop() {
                    let cur = core::mem::replace(&mut t.path, p);
                    t.fwd.push(cur);
                    self.after_nav(sys);
                }
            }
            Key::Down => move_focus(self, cols as isize, k.mods.shift),
            Key::Up => move_focus(self, -(cols as isize), k.mods.shift),
            Key::Right => move_focus(self, 1, k.mods.shift),
            Key::Left => move_focus(self, -1, k.mods.shift),
            Key::Home => move_focus(self, -100_000, k.mods.shift),
            Key::End => move_focus(self, 100_000, k.mods.shift),
            Key::PageDown => move_focus(self, 12 * cols as isize, k.mods.shift),
            Key::PageUp => move_focus(self, -12 * (cols as isize), k.mods.shift),
            Key::Char(c) if !ctrl && !c.is_control() => {
                // type-to-select: jump to the next item starting with that letter
                let lc = c.to_ascii_lowercase();
                let start = self.t().focus.and_then(|f| vis.iter().position(|&v| v == f)).map(|p| p + 1).unwrap_or(0);
                let n = vis.len();
                for k2 in 0..n {
                    let i = vis[(start + k2) % n.max(1)];
                    if self.t().rows[i].name.to_lowercase().starts_with(lc) {
                        self.tm().select_only(i);
                        break;
                    }
                }
            }
            _ => return false,
        }
        // keep the focused item in view
        if let Some(f) = self.t().focus {
            if let Some((_, r)) = self.item_rects.iter().find(|(i, _)| *i == f) {
                let scroll = self.t().scroll;
                let (top, bottom) = (r.y + scroll - self.content.y, r.bottom() + scroll - self.content.y);
                let view_h = self.content.h;
                let t = self.tm();
                if top < t.scroll + 30 {
                    t.scroll = (top - 36).max(0);
                } else if bottom > t.scroll + view_h {
                    t.scroll = bottom - view_h + 8;
                }
            }
        }
        true
    }
}

impl Explorer {
    fn close_tab(&mut self, i: usize, sys: &mut Sys) {
        if self.tabs.len() <= 1 {
            self.close = true;
            return;
        }
        self.tabs.remove(i);
        if i < self.cur || self.cur >= self.tabs.len() {
            self.cur = self.cur.saturating_sub(1);
        }
        self.reload(sys);
    }

    fn sidebar_path(&self, tag: u32) -> Option<String> {
        let k = (tag - T_SIDE) as usize;
        let mut entries: Vec<String> = alloc::vec!["/home/ghost".into(), String::new()];
        entries.extend(self.quick.iter().cloned());
        entries.push("/".into());
        entries.extend(self.drives.iter().map(|d| d.1.clone()));
        entries.push("/system".into());
        entries.push(crate::watchdog::QUARANTINE.into());
        entries.get(k).filter(|p| !p.is_empty()).cloned()
    }
}
