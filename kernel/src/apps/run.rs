//! Run (Win+R): type the name of an app, a folder, a file or a website and GH.OS.T opens it.

use super::{Action, App, AppId, Mouse, Sys};
use crate::fs;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::input::{Key, KeyEvent};
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

const T_INPUT: u32 = 1;
const T_OK: u32 = 2;
const T_CANCEL: u32 = 3;
const T_BROWSE: u32 = 4;

/// Commands typed before (newest first), shared by every Run window.
static HISTORY: spin::Mutex<Vec<String>> = spin::Mutex::new(Vec::new());

pub struct Run {
    text: String,
    error: Option<String>,
    hits: Hits,
    hover: Option<u32>,
    /// Position in HISTORY while browsing it with the arrow keys.
    hist: Option<usize>,
    /// The whole text is selected: typing replaces it (the remembered command starts so).
    selected: bool,
    close: bool,
}

impl Run {
    pub fn new() -> Self {
        let text = HISTORY.lock().first().cloned().unwrap_or_default();
        let selected = !text.is_empty();
        Run { text, error: None, hits: Hits::default(), hover: None, hist: None, selected, close: false }
    }

    fn go(&mut self, sys: &mut Sys) {
        let cmd = self.text.trim().to_string();
        if cmd.is_empty() {
            return;
        }
        match resolve(&cmd, sys) {
            Ok(action) => {
                let mut h = HISTORY.lock();
                h.retain(|c| *c != cmd);
                h.insert(0, cmd);
                h.truncate(20);
                sys.actions.push(action);
                self.close = true;
            }
            Err(e) => self.error = Some(e),
        }
    }
}

/// What a typed command opens.
fn resolve(cmd: &str, sys: &Sys) -> Result<Action, String> {
    let (word, rest) = match cmd.split_once(' ') {
        Some((w, r)) => (w, Some(r.trim())),
        None => (cmd, None),
    };
    let lower = word.to_lowercase();
    let lower = lower.trim_end_matches(".exe").trim_end_matches(".msc");
    // websites
    let l = cmd.to_lowercase();
    if l.starts_with("http://") || l.starts_with("https://") || l.starts_with("www.") {
        return Ok(Action::Open(AppId::Browser, Some(cmd.to_string())));
    }
    // folders and files
    let path = if let Some(p) = cmd.strip_prefix('~') { format!("/home/ghost{p}") } else { cmd.to_string() };
    if path.starts_with('/') {
        let p = fs::normalize(&path);
        return if sys.vfs.is_dir(&p) {
            Ok(Action::Open(AppId::Explorer, Some(p)))
        } else if sys.vfs.exists(&p) {
            Ok(Action::OpenPath(p))
        } else {
            Err(format!("GH.OS.T can't find '{cmd}'. Make sure you typed the name correctly, and then try again."))
        };
    }
    // apps, by their GH.OS.T name or a familiar Windows one
    let app = match lower {
        "files" | "explorer" | "file" | "folder" => Some(AppId::Explorer),
        "settings" | "control" | "ms-settings:" | "preferences" => Some(AppId::Settings),
        "terminal" | "cmd" | "powershell" | "pwsh" | "wt" | "sh" | "bash" | "shell" | "console" => Some(AppId::Terminal),
        "taskmgr" | "tasks" | "taskmanager" => Some(AppId::TaskManager),
        "notepad" | "editor" | "edit" | "write" | "wordpad" => Some(AppId::Editor),
        "browser" | "web" | "chrome" | "firefox" | "msedge" | "edge" | "tor" => Some(AppId::Browser),
        "watchdog" | "defender" | "security" | "antivirus" => Some(AppId::Watchdog),
        "disks" | "diskmgmt" | "diskmgr" | "partitions" => Some(AppId::DiskManager),
        "archives" | "zip" | "7zip" | "winrar" => Some(AppId::ArchiveManager),
        "images" | "photos" | "mspaint" | "pictures" => Some(AppId::ImageViewer),
        k => super::ALL_APPS.iter().copied().find(|a| a.key() == k || a.name().eq_ignore_ascii_case(cmd)),
    };
    if let Some(app) = app {
        let arg = rest.map(|r| if r.starts_with('/') || app == AppId::Browser { r.to_string() } else { fs::join("/home/ghost", r) });
        return Ok(Action::Open(app, arg));
    }
    // a bare domain name ("example.com")
    if !cmd.contains(' ') && cmd.contains('.') && cmd.rsplit('.').next().is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())) {
        return Ok(Action::Open(AppId::Browser, Some(format!("https://{cmd}"))));
    }
    // a file or folder in the home folder
    let home = fs::join("/home/ghost", cmd);
    if sys.vfs.is_dir(&home) {
        return Ok(Action::Open(AppId::Explorer, Some(home)));
    }
    if sys.vfs.exists(&home) {
        return Ok(Action::OpenPath(home));
    }
    Err(format!("GH.OS.T can't find '{cmd}'. Make sure you typed the name correctly, and then try again."))
}

impl App for Run {
    fn id(&self) -> AppId {
        AppId::Run
    }
    fn default_size(&self) -> (i32, i32) {
        (500, 236)
    }
    fn wants_close(&self) -> bool {
        self.close
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        let x = r.x + 20;
        let w = r.w - 40;
        icons::draw(cv, Icon::Forward, Rect::new(x, r.y + 18, 36, 36), th.accent);
        let lines = font::wrap("Type the name of a program, folder, document, or website, and GH.OS.T will open it for you.", w - 52, Style::Body);
        for (k, l) in lines.iter().take(3).enumerate() {
            font::draw(cv, x + 52, r.y + 16 + k as i32 * 19, l, th.text, Style::Body);
        }
        let fy = r.y + 82;
        font::draw(cv, x, fy + 9, "Open:", th.text, Style::Body);
        let field = Rect::new(x + 52, fy, w - 52, 36);
        self.hits.add(field, T_INPUT);
        if self.selected {
            widgets::text_field_selected(cv, th, field, &self.text);
        } else {
            widgets::text_field(cv, th, field, &self.text, "", true, sys.blink);
        }
        if let Some(e) = &self.error {
            font::draw_fit(cv, x + 52, fy + 42, e, th.bad, Style::Small, w - 52);
        }
        let by = r.bottom() - 52;
        let bw = 96;
        for (k, (tag, label)) in [(T_OK, "OK"), (T_CANCEL, "Cancel"), (T_BROWSE, "Browse...")].into_iter().enumerate() {
            let b = Rect::new(r.right() - 20 - (3 - k as i32) * (bw + 8) + 8, by, bw, 34);
            self.hits.add(b, tag);
            widgets::button(cv, th, b, label, tag == T_OK, self.hover == Some(tag));
        }
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let changed = h != self.hover;
                self.hover = h;
                changed
            }
            Mouse::Down { x, y, right: false, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    Some(T_OK) => self.go(sys),
                    Some(T_CANCEL) => self.close = true,
                    Some(T_BROWSE) => {
                        sys.actions.push(Action::Open(AppId::Explorer, Some("/home/ghost".into())));
                        self.close = true;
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
            Key::Enter => self.go(sys),
            Key::Escape => self.close = true,
            Key::Up | Key::Down => {
                let h = HISTORY.lock();
                if h.is_empty() {
                    return false;
                }
                let up = k.key == Key::Up;
                let i = match self.hist {
                    None if up => 0,
                    Some(i) if up => (i + 1).min(h.len() - 1),
                    None | Some(0) => return false,
                    Some(i) => i - 1,
                };
                self.hist = Some(i);
                self.text = h[i].clone();
                self.selected = true;
            }
            Key::Char('a' | 'A') if k.mods.ctrl => self.selected = !self.text.is_empty(),
            Key::Char(_) if k.mods.ctrl || k.mods.alt => return false,
            Key::Backspace | Key::Delete if self.selected => {
                self.text.clear();
                self.selected = false;
            }
            Key::Left | Key::Right | Key::Home | Key::End => self.selected = false,
            key => {
                self.error = None;
                self.hist = None;
                if self.selected && matches!(key, Key::Char(_)) {
                    self.text.clear();
                }
                self.selected = false;
                if !widgets::edit_line(&mut self.text, key) {
                    return false;
                }
            }
        }
        true
    }
}
