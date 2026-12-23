//! The GH.OS.T desktop shell: compositor, window manager, taskbar, Home menu,
//! notifications, dialogs and pointer.

pub mod anim;
pub mod center;
pub mod cursor;
pub mod debug;
pub mod lock;
pub mod menu;
pub mod theme;
pub mod updates;
pub mod widgets;

use crate::apps::{self, Action, App, AppId, AskThen, Level, Mouse, Sys, WinCmd, fileops};
use crate::drivers::rtc;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, FrameBuffer, Rect, blend, wallpaper};
use crate::input::{InputEvent, Key, KeyEvent};
use crate::settings;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use menu::{Menu, MenuItem};
use theme::Theme;
use widgets::Hits;

const TITLE_H: i32 = 38;
const PINNED: &[AppId] = &[AppId::Explorer, AppId::Settings, AppId::Terminal, AppId::TaskManager, AppId::Watchdog];
const DEFAULT_DESKTOP: &[&str] = &["pc", "home", "app:watchdog", "app:terminal", "app:disks"];
/// A half-size copy of the desktop's wallpaper: (width, height, pixels). Empty unless wanted.
pub static WALL: spin::Mutex<(i32, i32, Vec<u32>)> = spin::Mutex::new((0, 0, Vec::new()));

const TASKBAR_CONF: &str = "/system/config/taskbar.conf";
const DESKTOP_CONF: &str = "/system/config/desktop.conf";

// Hit tags for shell elements.
const T_HOME: u32 = 1;
const T_TRAY_NET: u32 = 10;
const T_NET_SETTINGS: u32 = 51;
const T_VOL_MUTE: u32 = 56;
const T_VOL_TRACK: u32 = 57;
const T_BRIGHT_TRACK: u32 = 58;
const T_WIFI_SCAN: u32 = 52;
/// Wi-Fi network rows in the network flyout.
const T_WIFI_ROW: u32 = 3000;
const T_TRAY_WD: u32 = 11;
const T_TRAY_CLOCK: u32 = 12;
const T_TRAY_MEM: u32 = 13;
const T_HOME_PANEL: u32 = 30;
const T_POWER: u32 = 31;
const T_POWER_OFF: u32 = 32;
const T_POWER_RESTART: u32 = 33;
const T_HOME_SETTINGS: u32 = 34;
const T_HOME_FILES: u32 = 35;
const T_POWER_LOCK: u32 = 36;
const T_FLYOUT: u32 = 40;
const T_TASK: u32 = 100;
const T_HOME_APP: u32 = 200;
const T_HOME_RECENT: u32 = 300;
const T_RESULT: u32 = 400;
const T_DESK: u32 = 600;
const T_TOAST: u32 = 700;
const T_MODAL: u32 = 899;
const T_MODAL_BTN: u32 = 900;

struct Window {
    id: u32,
    app: Box<dyn App>,
    rect: Rect,
    minimized: bool,
    restore: Option<Rect>,
    anim: Option<anim::WinAnim>,
}

impl Window {
    /// Being closed (animation running): ignores input and focus.
    fn closing(&self) -> bool {
        matches!(self.anim, Some(a) if a.end == anim::End::Remove)
    }
}

impl Window {
    fn content(&self) -> Rect {
        Rect::new(self.rect.x, self.rect.y + TITLE_H, self.rect.w, self.rect.h - TITLE_H)
    }
    fn btn_close(&self) -> Rect {
        Rect::new(self.rect.right() - 46, self.rect.y, 46, TITLE_H)
    }
    fn btn_max(&self) -> Rect {
        Rect::new(self.rect.right() - 92, self.rect.y, 46, TITLE_H)
    }
    fn btn_min(&self) -> Rect {
        Rect::new(self.rect.right() - 138, self.rect.y, 46, TITLE_H)
    }
}

struct Notice {
    title: String,
    body: String,
    level: Level,
    born: u64,
    buttons: Vec<(String, Action)>,
    /// Optional checkbox ("Remember this drive") passed to Mount actions.
    check: Option<(String, bool)>,
    /// Text input for "Ask" dialogs, and what to do with the text.
    input: Option<String>,
    then: Option<AskThen>,
}

#[derive(Clone)]
enum DeskKind {
    /// "pc", "home" or "app:<key>"
    Entry(String),
    File(String),
}

#[derive(Clone)]
struct DeskItem {
    name: String,
    icon: Icon,
    link: bool,
    kind: DeskKind,
}

#[derive(Default)]
pub struct FrameStats {
    pub compose_us: u64,
    pub present_us: u64,
    pub damage_px: u64,
    pub frames: alloc::collections::VecDeque<u64>,
    pub frame_times: alloc::collections::VecDeque<u32>,
    pub events: u64,
    pub events_per_s: u64,
    pub events_mark: (u64, u64),
    pub prof: [u64; 7],
    /// Partial (hover) redraws since the last trace line: count and slowest (us).
    pub partial: (u64, u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flyout {
    None,
    Network,
    Calendar,
}

enum Drag {
    None,
    Move { id: u32, ox: i32, oy: i32 },
    Resize { id: u32, start: Rect, mx: i32, my: i32 },
    App { id: u32 },
}

#[derive(Clone)]
enum SearchResult {
    App(AppId),
    File(String),
    Setting(&'static str, &'static str),
}

pub struct Desktop {
    w: i32,
    h: i32,
    fb: FrameBuffer,
    back: Canvas,
    wall: Canvas,
    wall_key: (i32, i32, u64),
    custom_wall: Option<alloc::vec::Vec<u32>>,
    custom_gen: u64,
    windows: Vec<Window>,
    next_id: u32,
    mx: i32,
    my: i32,
    buttons: u8,
    cursor: cursor::Cursor,
    drag: Drag,
    snap: Option<Rect>,
    home: bool,
    query: String,
    results: Vec<SearchResult>,
    power_menu: bool,
    flyout: Flyout,
    toasts: Vec<Notice>,
    modal: Option<Notice>,
    /// Actions waiting for the frame after `.0` to be drawn (see [`Action::Later`]).
    deferred: Vec<(u64, Action)>,
    /// Frames drawn so far.
    frames: u64,
    /// Download progress shown in the modal (received, total).
    progress: Option<(usize, Option<usize>)>,
    update_found: Option<crate::update::Release>,
    update_boot_done: bool,
    wifi_gen: u64,
    log_saved_ms: u64,
    /// When the Recycle Bins are next checked for things past 30 days.
    recycle_purge_at: u64,
    log_saved_total: u64,
    hits: Hits,
    hover: Option<u32>,
    desk_sel: Option<usize>,
    dirty: bool,
    settings_gen: u64,
    clock: String,
    last_click: (u64, i32, i32),
    last_tick: u64,
    last_blink: u64,
    last_sample: u64,
    last_input: u64,
    /// The screen is off (lid closed, power button): any input wakes it.
    screen_off: bool,
    screen_off_at: u64,
    /// `input::modifier_changes()` last seen while the screen was off.
    screen_off_mods: u32,
    cpu_sample: (u64, u64),
    alt_tab_down: bool,
    lock: Option<lock::Lock>,
    /// The lock screen's background (Spectral without the title), drawn when it's needed.
    lock_wall: Option<Canvas>,
    time_sync_ms: u64,
    battery_seen: Option<(u8, bool, Option<bool>)>,
    rtc_check: u32,
    /// Uptime when the hardware report was last written (0 = not yet).
    hw_report_ms: u64,
    sub_x: f32,
    sub_y: f32,
    /// When the last relative movement arrived (TSC), for speed-based acceleration.
    motion_tsc: u64,
    /// The first full-screen update's time went to the log.
    full_logged: bool,
    /// What is currently on screen (without the pointer), for damage detection.
    front: Canvas,
    menu: Option<Menu>,
    debug: bool,
    pub stats: FrameStats,
    desk_cache: Option<(u64, u64, Vec<DeskItem>)>,
    account_cache: (u64, String),
    tip: (Option<u32>, u64),
    desk_focus: bool,
    super_pending: bool,
    /// Area that needs redrawing when only small things changed (hover highlights).
    partial: Option<Rect>,
    /// Region being composed right now (None = everything).
    region: Option<Rect>,
    hover_rect: Option<Rect>,
    /// Caption button under the pointer: (window id, 0 close / 1 max / 2 min).
    caption_hover: Option<(u32, u8, Rect)>,
    /// Notification history for the notification center, newest first.
    history: alloc::collections::VecDeque<center::HistoryItem>,
    unread: usize,
    cal_offset: i32,
    home_t: u64,
    flyout_t: u64,
    menu_t: u64,
    prev_home: bool,
    prev_flyout: Flyout,
    /// Drawing a window into a capture buffer (skip its shadow/glow).
    anim_draw: bool,
    /// Screen element the user just clicked (an app launched now zooms out of it).
    launch_from: Option<Rect>,
    pub sys: Sys,
}

fn single_instance(id: AppId) -> bool {
    matches!(id, AppId::Settings | AppId::TaskManager | AppId::Watchdog | AppId::DiskManager | AppId::Installer | AppId::Run | AppId::Music | AppId::DeviceManager | AppId::RemoveWindows)
}

impl Desktop {
    pub fn new(fb: FrameBuffer, sys: Sys) -> Self {
        let (w, h) = (fb.width as i32, fb.height as i32);
        let mut d = Desktop {
            w,
            h,
            fb,
            back: Canvas::new(w, h),
            wall: Canvas::new(w, h),
            wall_key: (-1, -1, 0),
            custom_wall: None,
            custom_gen: 0,
            windows: Vec::new(),
            next_id: 1,
            mx: w / 2,
            my: h / 2,
            buttons: 0,
            cursor: cursor::Cursor::new(),
            drag: Drag::None,
            snap: None,
            home: false,
            query: String::new(),
            results: Vec::new(),
            power_menu: false,
            flyout: Flyout::None,
            toasts: Vec::new(),
            modal: None,
            deferred: Vec::new(),
            frames: 0,
            progress: None,
            update_found: None,
            update_boot_done: false,
            wifi_gen: 0,
            log_saved_ms: 0,
            recycle_purge_at: 60_000,
            log_saved_total: 0,
            hits: Hits::default(),
            hover: None,
            desk_sel: None,
            dirty: true,
            settings_gen: 0,
            clock: String::new(),
            last_click: (0, 0, 0),
            last_tick: 0,
            last_blink: 0,
            last_sample: 0,
            last_input: 0,
            screen_off: false,
            screen_off_at: 0,
            screen_off_mods: 0,
            cpu_sample: (crate::arch::rdtsc(), crate::interrupts::idle_tsc()),
            alt_tab_down: false,
            lock: None,
            lock_wall: None,
            time_sync_ms: 0,
            battery_seen: None,
            rtc_check: 0,
            hw_report_ms: 0,
            sub_x: 0.0,
            sub_y: 0.0,
            motion_tsc: 0,
            full_logged: false,
            front: {
                // Start with impossible pixels so the first frame is presented in full.
                let mut c = Canvas::new(w, h);
                c.buf.fill(0xFF00_0000);
                c
            },
            menu: None,
            debug: false,
            stats: FrameStats::default(),
            desk_cache: None,
            account_cache: (u64::MAX, String::new()),
            tip: (None, 0),
            desk_focus: false,
            super_pending: false,
            partial: None,
            region: None,
            hover_rect: None,
            caption_hover: None,
            history: alloc::collections::VecDeque::new(),
            unread: 0,
            cal_offset: 0,
            home_t: 0,
            flyout_t: 0,
            menu_t: 0,
            prev_home: false,
            prev_flyout: Flyout::None,
            anim_draw: false,
            launch_from: None,
            sys,
        };
        d.load_shell_config();
        d.update_wallpaper();
        d
    }

    /// True while the F3 screen is open (main loop timing goes to the serial log).
    pub fn tracing(&self) -> bool {
        self.debug
    }

    fn load_shell_config(&mut self) {
        self.sys.pinned = match self.sys.vfs.read_string(TASKBAR_CONF) {
            Ok(t) => t.lines().filter_map(AppId::from_key).collect(),
            Err(_) => PINNED.to_vec(),
        };
        self.sys.desktop_entries = match self.sys.vfs.read_string(DESKTOP_CONF) {
            Ok(t) => t.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
            Err(_) => DEFAULT_DESKTOP.iter().map(|s| s.to_string()).collect(),
        };
    }

    fn save_shell_config(&mut self) {
        let pins: Vec<&str> = self.sys.pinned.iter().map(|a| a.key()).collect();
        let _ = self.sys.vfs.write(TASKBAR_CONF, pins.join("\n").as_bytes());
        let _ = self.sys.vfs.write(DESKTOP_CONF, self.sys.desktop_entries.join("\n").as_bytes());
        self.desk_cache = None;
    }

    /// Lock the screen if the account has a password.
    pub fn lock_if_protected(&mut self) {
        if let Ok(conf) = self.sys.vfs.read_string("/system/config/account.conf") {
            if conf.contains("hash=") {
                self.lock = Some(lock::Lock::new(conf));
                self.dirty = true;
            }
        }
    }

    pub fn account_name(&mut self) -> String {
        if self.account_cache.0 != self.sys.vfs.version {
            let name = self
                .sys
                .vfs
                .read_string("/system/config/account.conf")
                .ok()
                .and_then(|c| c.lines().find_map(|l| l.strip_prefix("name=").map(|s| s.trim().to_string())))
                .unwrap_or_else(|| "ghost".into());
            self.account_cache = (self.sys.vfs.version, name);
        }
        self.account_cache.1.clone()
    }

    fn taskbar_h(&self) -> i32 {
        [40, 48, 58][settings::get("taskbar_size") as usize % 3]
    }

    fn work_area(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h - self.taskbar_h())
    }

    fn update_wallpaper(&mut self) {
        let key = (settings::get("wallpaper"), settings::get("accent"), self.custom_gen);
        if key != self.wall_key {
            let accent = settings::ACCENTS[key.1 as usize % settings::ACCENTS.len()].1;
            match (&self.custom_wall, key.0 == 6) {
                (Some(px), true) => self.wall.buf.copy_from_slice(px),
                _ => wallpaper::render(&mut self.wall, key.0 as usize, accent),
            }
            self.wall_key = key;
            WALL.lock().2 = Vec::new();
        }
    }

    /// Keep a half-size copy of the wallpaper while the browser's new-tab page shows it.
    fn share_wallpaper(&mut self) {
        let mut w = WALL.lock();
        if settings::get("browser_home_back") != 2 {
            w.2 = Vec::new();
        } else if w.2.is_empty() {
            let (hw, hh) = (self.w / 2, self.h / 2);
            let px: Vec<u32> = (0..hh * hw).map(|i| self.wall.buf[((i / hw) * 2 * self.w + (i % hw) * 2) as usize]).collect();
            *w = (hw, hh, px);
        }
    }

    pub fn set_wallpaper_image(&mut self, path: &str) -> Result<(), String> {
        let data = self.sys.vfs.read(path).map_err(|e| e.msg())?;
        let img = crate::formats::image::decode(&data)?;
        self.custom_wall = Some(crate::formats::image::scale(&img, self.w, self.h, true, 0x07090D));
        self.custom_gen += 1;
        settings::set("wallpaper", 6);
        let _ = self.sys.vfs.write("/system/config/wallpaper.path", path.as_bytes());
        self.update_wallpaper();
        Ok(())
    }

    // ------------------------------------------------------------------ windows

    pub fn open(&mut self, id: AppId, arg: Option<String>) {
        if id == AppId::Installer {
            // the drive pop-ups would sit on its buttons
            self.toasts.retain(|t| !t.title.starts_with("Drive ") && !t.title.starts_with("Encrypted drive"));
        }
        // a new window takes the keyboard from the desktop
        self.desk_focus = false;
        if single_instance(id) {
            if let Some(i) = self.windows.iter().position(|w| w.app.id() == id) {
                if let (AppId::Music, Some(p)) = (id, &arg) {
                    // the player keeps playing: the file joins its playlist
                    self.windows[i].app.command(apps::AppCmd::Enqueue(p.clone()), &mut self.sys);
                } else if arg.is_some() {
                    let app = apps::create(id, arg, &mut self.sys);
                    self.windows[i].app = app;
                }
                self.focus_index(i);
                return;
            }
        }
        let app = apps::create(id, arg, &mut self.sys);
        let (dw, dh) = app.default_size();
        let wa = self.work_area();
        let (ww, wh) = (dw.min(wa.w - 40), dh.min(wa.h - 40));
        let n = self.windows.iter().filter(|w| !w.minimized).count() as i32;
        let (x, y) = if settings::on("multitask_center_new") || n == 0 {
            ((wa.w - ww) / 2, (wa.h - wh) / 2)
        } else {
            (((wa.w - ww) / 2 - 120 + n * 32) % (wa.w - ww).max(1), (60 + n * 32) % (wa.h - wh).max(1))
        };
        // Run sits in the bottom-left corner, like Windows
        let (x, y) = if id == AppId::Run { (12, wa.h - wh - 12) } else { (x, y) };
        let mut win = Window { id: self.next_id, app, rect: Rect::new(x.max(0), y.max(0), ww, wh), minimized: false, restore: None, anim: None };
        if id == AppId::Installer {
            win.restore = Some(win.rect);
            win.rect = wa;
        }
        self.next_id += 1;
        let to = win.rect;
        self.windows.push(win);
        let from = self.launch_from.take().unwrap_or(anim::shrink(to, 900));
        let last = self.windows.len() - 1;
        self.start_win_anim(last, from, to, true, anim::End::Show);
        self.home = false;
        self.dirty = true;
    }

    fn focused(&self) -> Option<usize> {
        let i = self.windows.iter().rposition(|w| !w.minimized && !w.closing() && !matches!(w.anim, Some(a) if a.end == anim::End::Minimize))?;
        Some(i)
    }

    fn focus_index(&mut self, i: usize) {
        self.desk_focus = false;
        let mut win = self.windows.remove(i);
        let was_min = win.minimized || matches!(win.anim, Some(a) if a.end == anim::End::Minimize);
        win.minimized = false;
        win.anim = None;
        let (app, to) = (win.app.id(), win.rect);
        self.windows.push(win);
        if was_min {
            let from = self.taskbar_icon_rect(app);
            let last = self.windows.len() - 1;
            self.start_win_anim(last, from, to, true, anim::End::Show);
        }
        self.dirty = true;
    }

    /// Minimize with the shrink-into-taskbar animation.
    fn minimize_index(&mut self, i: usize) {
        if self.windows[i].minimized || self.windows[i].closing() {
            return;
        }
        let (from, app) = (self.windows[i].rect, self.windows[i].app.id());
        let to = self.taskbar_icon_rect(app);
        self.start_win_anim(i, from, to, false, anim::End::Minimize);
    }

    fn index_of(&self, id: u32) -> Option<usize> {
        self.windows.iter().position(|w| w.id == id)
    }

    fn toggle_max(&mut self, i: usize) {
        let wa = self.work_area();
        let w = &mut self.windows[i];
        if let Some(r) = w.restore.take() {
            w.rect = r;
        } else {
            w.restore = Some(w.rect);
            w.rect = wa;
        }
        self.dirty = true;
    }

    /// Close with a fade/shrink animation; the window is removed when it finishes.
    fn close_index(&mut self, i: usize) {
        if self.windows[i].closing() {
            return;
        }
        let r = self.windows[i].rect;
        self.start_win_anim(i, r, anim::shrink(r, 940), false, anim::End::Remove);
    }

    fn close_now(&mut self, i: usize) {
        let w = self.windows.remove(i);
        // Free the app's memory inside its own accounting context, then release the slot.
        let id = w.id;
        {
            let _g = crate::perf::enter(id);
            drop(w);
        }
        crate::perf::release(id);
        self.dirty = true;
    }

    fn taskbar_apps(&self) -> Vec<AppId> {
        let mut v: Vec<AppId> = self.sys.pinned.clone();
        for w in &self.windows {
            if !v.contains(&w.app.id()) {
                v.push(w.app.id());
            }
        }
        v
    }

    fn taskbar_click(&mut self, id: AppId) {
        let top = self.focused();
        let wins: Vec<usize> = (0..self.windows.len()).filter(|&i| self.windows[i].app.id() == id).collect();
        if wins.is_empty() {
            return self.open(id, None);
        }
        if let Some(t) = top {
            if self.windows[t].app.id() == id {
                self.minimize_index(t);
                return;
            }
        }
        let last = *wins.last().unwrap();
        self.focus_index(last);
    }

    // ------------------------------------------------------------------ actions

    fn process_actions(&mut self) {
        for _ in 0..16 {
            let actions = core::mem::take(&mut self.sys.actions);
            if actions.is_empty() {
                return;
            }
            for a in actions {
                self.run_action(a);
            }
        }
    }

    fn run_action(&mut self, a: Action) {
        self.dirty = true;
        match a {
            Action::Open(id, arg) => self.open(id, arg),
            Action::Notify { title, body, level } => {
                crate::audio::sounds::play(if level == Level::Warning { crate::audio::sounds::Sys::Error } else { crate::audio::sounds::Sys::Notify });
                // Everything goes to the notification center, even when banners are suppressed.
                self.history.push_front(center::HistoryItem { title: title.clone(), body: body.clone(), level, ms: crate::time::uptime_ms() });
                self.history.truncate(50);
                if self.flyout != Flyout::Calendar {
                    self.unread += 1;
                }
                if !settings::on("notif_enabled") || (settings::on("notif_dnd") && level != Level::Danger) {
                    return;
                }
                self.toasts.push(Notice { title, body, level, born: crate::time::uptime_ms(), buttons: Vec::new(), check: None, input: None, then: None });
                // Drop the oldest plain notification first (never the one just added); prompts
                // with buttons stay until answered.
                while self.toasts.len() > 5 {
                    let older = self.toasts.len() - 1;
                    match self.toasts[..older].iter().position(|t| t.buttons.is_empty()) {
                        Some(i) => {
                            self.toasts.remove(i);
                        }
                        None => break,
                    }
                }
            }
            Action::Prompt { title, body, buttons } => {
                self.modal = Some(Notice { title, body, level: Level::Info, born: 0, buttons, check: None, input: None, then: None });
            }
            Action::Shutdown | Action::Reboot => {
                let off = matches!(a, Action::Shutdown);
                if !self.sys.transfers.busy() {
                    self.power(off);
                }
                self.sys.actions.push(Action::Prompt {
                    title: "Files are still being copied".into(),
                    body: format!("If you {} now, the copy stops and the unfinished files are left out (nothing else on the drives is affected).", if off { "shut down" } else { "restart" }),
                    buttons: alloc::vec![(if off { "Shut down anyway" } else { "Restart anyway" }.into(), Action::PowerNow(off)), ("Keep copying".into(), Action::Nothing)],
                });
            }
            Action::Later(a) => self.deferred.push((self.frames, *a)),
            Action::DiskOp(op, kind) => {
                use crate::storage::parted::Op;
                let (title, body, initial, ok) = match &op {
                    Op::Format { id } => {
                        let v = crate::storage::volumes::find(id);
                        let name = v.as_ref().map(|v| v.display_name()).unwrap_or_default();
                        let label = v.map(|v| v.label).unwrap_or_default();
                        (format!("Format \"{name}\" as {}", kind.name()), format!("Everything on \"{name}\" will be erased. Name for the drive:"), label, "Erase and format")
                    }
                    Op::NewPartition { disk, first, last } => {
                        let ss = crate::storage::disk(*disk).map(|d| d.lock().info.sector_size as u64).unwrap_or(512);
                        (format!("New {} partition", kind.name()), format!("A {} partition in the free space. Name for it:", crate::fs::human_size((last - first + 1) * ss)), String::new(), "Create")
                    }
                    Op::Erase { disk } => {
                        let model = crate::storage::disk(*disk).map(|d| d.lock().info.model.trim().to_string()).unwrap_or_default();
                        (format!("Erase {model}"), format!("Everything on the whole disk ({model}), every partition, will be erased. It gets one {} partition. Name for it:", kind.name()), String::new(), "Erase disk")
                    }
                };
                let initial = if initial.is_empty() { String::from("New Volume") } else { initial };
                self.sys.actions.push(Action::Ask { title, body, initial, ok: ok.into(), then: AskThen::DiskOp(op, kind) });
            }
            Action::PartSize { disk, first, last, kind } => {
                let ss = crate::storage::disk(disk).map(|d| d.lock().info.sector_size as u64).unwrap_or(512);
                let all = crate::fs::human_size((last - first + 1) * ss);
                self.sys.actions.push(Action::Ask {
                    title: format!("New {} partition", kind.name()),
                    body: format!("How big? There's {all} free. For example 500 MB, 20 GB or 50%."),
                    initial: all,
                    ok: "Next".into(),
                    then: AskThen::PartSize { disk, first, last, kind },
                });
            }
            Action::DiskOpNow(op, kind, label) => {
                use crate::storage::volumes;
                let r = crate::storage::parted::run(&mut self.sys.vfs, &op, kind, &label);
                self.modal = None;
                match r {
                    Ok((disk, start)) => {
                        let (added, removed) = volumes::rescan();
                        for (_, point) in removed {
                            if let Some(p) = point {
                                self.sys.vfs.mounts.retain(|m| m.point != p);
                                self.sys.vfs.version += 1;
                            }
                        }
                        let id = volumes::volumes().into_iter().find(|v| v.disk_id == disk && v.part.start_lba == start).map(|v| v.id);
                        let point = id.as_ref().and_then(|id| volumes::mount(&mut self.sys.vfs, id, true).ok());
                        self.offer_volumes(added.into_iter().filter(|a| Some(a) != id.as_ref()).collect(), false);
                        let what = if label.trim().is_empty() { String::from("The new volume") } else { format!("\"{}\"", label.trim()) };
                        let body = match point {
                            Some(p) => format!("{what} is ready at {p}."),
                            None => format!("{what} is ready."),
                        };
                        self.sys.notify(&format!("Formatted as {}", kind.name()), &body, Level::Success);
                    }
                    Err(e) => {
                        crate::klog!("disk: {op:?} as {} failed: {e}", kind.name());
                        volumes::mark_dirty();
                        self.sys.notify("Couldn't format", &e, Level::Warning)
                    }
                }
            }
            Action::CheckVolume { id, fix } => {
                let name = crate::storage::volumes::find(&id).map(|v| v.display_name()).unwrap_or_default();
                let (title, body) = if fix {
                    (format!("Repairing \"{name}\"..."), String::from("Checking every folder and file, and putting right what's wrong. Don't unplug the drive."))
                } else {
                    (format!("Checking \"{name}\"..."), String::from("Looking through every folder and file. Nothing is changed."))
                };
                self.modal = Some(Notice { title, body, level: Level::Info, born: 0, buttons: Vec::new(), check: None, input: None, then: None });
                self.sys.actions.push(Action::Later(alloc::boxed::Box::new(Action::CheckVolumeNow { id, fix })));
            }
            Action::CheckVolumeNow { id, fix } => {
                use crate::storage::volumes;
                let v = volumes::find(&id);
                let name = v.as_ref().map(|v| v.display_name()).unwrap_or_default();
                let repairable = v.as_ref().is_some_and(|v| !v.is_boot && v.fs_type.is_some_and(volumes::can_repair));
                let r = volumes::check(&mut self.sys.vfs, &id, fix);
                self.modal = None;
                let list = |lines: &[String]| {
                    let mut s: String = lines.iter().take(8).map(|l| format!("\u{2022} {l}\n")).collect();
                    if lines.len() > 8 {
                        s.push_str(&format!("...and {} more\n", lines.len() - 8));
                    }
                    s
                };
                match r {
                    Err(e) => self.sys.notify(if fix { "Couldn't repair the drive" } else { "Couldn't check the drive" }, &e, Level::Warning),
                    Ok(c) if c.problems.is_empty() && c.fixed.is_empty() => {
                        self.sys.notify("No problems found", &format!("\"{name}\" is in good order."), Level::Success);
                    }
                    Ok(c) if fix => {
                        let mut body = String::new();
                        if !c.fixed.is_empty() {
                            body.push_str("Put right:\n");
                            body.push_str(&list(&c.fixed));
                        }
                        if !c.problems.is_empty() {
                            body.push_str("Still wrong (GH.OS.T leaves these alone; the drive stays read-only):\n");
                            body.push_str(&list(&c.problems));
                        }
                        let title = if c.problems.is_empty() { format!("\"{name}\" is repaired") } else { format!("\"{name}\" is partly repaired") };
                        self.sys.actions.push(Action::Prompt { title, body: body.trim_end().into(), buttons: alloc::vec![("OK".into(), Action::Nothing)] });
                    }
                    Ok(c) => {
                        let mut body = list(&c.problems);
                        let mut buttons = Vec::new();
                        if repairable {
                            body.push_str("GH.OS.T can try to repair this.");
                            buttons.push(("Repair".into(), Action::CheckVolume { id: id.clone(), fix: true }));
                        }
                        buttons.push(("Close".into(), Action::Nothing));
                        self.sys.actions.push(Action::Prompt { title: format!("Problems on \"{name}\""), body: body.trim_end().into(), buttons });
                    }
                }
            }
            Action::Unlock(id) => {
                use crate::storage::volumes;
                let Some(v) = volumes::find(&id) else { return };
                let suspended = v.bitlocker.as_ref().is_some_and(|b| b.suspended());
                // Windows describes the volume by its PC and drive letter: which drive this is
                let from = v.bitlocker.as_ref().map(|b| b.description.trim().to_string()).filter(|d| !d.is_empty()).map(|d| format!(" (\"{d}\")")).unwrap_or_default();
                if suspended {
                    // BitLocker is suspended: no secret needed
                    self.sys.actions.push(Action::UnlockNow { id, secret: String::new() });
                } else if v.encryption().is_none() && !v.locked.is_empty() {
                    let which = if v.locked.len() == 1 { format!("volume \"{}\" is", v.locked[0]) } else { format!("volumes {} are", v.locked.iter().map(|n| format!("\"{n}\"")).collect::<Vec<_>>().join(", ")) };
                    self.sys.actions.push(Action::Ask {
                        title: format!("Unlock \"{}\"", v.display_name()),
                        body: format!("This Mac drive's {which} encrypted (FileVault). Type the password of one of the Mac's users, or its recovery key."),
                        initial: String::new(),
                        ok: "Unlock".into(),
                        then: AskThen::Unlock(id),
                    });
                } else if let Some(l) = &v.luks {
                    let mem = if l.memory_kib >= 256 * 1024 { format!(" Checking it borrows {} MiB of memory for a few seconds.", l.memory_kib / 1024) } else { String::new() };
                    self.sys.actions.push(Action::Ask {
                        title: format!("Unlock \"{}\"", v.display_name()),
                        body: format!("This drive is encrypted with LUKS{} (Linux). Type its passphrase.{mem}", l.version),
                        initial: String::new(),
                        ok: "Unlock".into(),
                        then: AskThen::Unlock(id),
                    });
                } else {
                    self.sys.actions.push(Action::Ask {
                        title: format!("Unlock \"{}\"", v.display_name()),
                        body: format!("This drive is encrypted with BitLocker{from}. Type its password, or its 48-digit recovery key (for a Windows PC's drive, it's in the Microsoft account that set it up: aka.ms/myrecoverykey)."),
                        initial: String::new(),
                        ok: "Unlock".into(),
                        then: AskThen::Unlock(id),
                    });
                }
            }
            Action::UnlockNow { id, secret } => {
                use crate::storage::volumes;
                let name = volumes::find(&id).map(|v| v.display_name()).unwrap_or_default();
                // encrypted inside its filesystem (APFS): unlocked in place
                if volumes::find(&id).is_some_and(|v| v.encryption().is_none() && !v.locked.is_empty()) {
                    let r = volumes::unlock_inside(&mut self.sys.vfs, &id, &secret);
                    self.modal = None;
                    match r {
                        Ok(p) => {
                            let left = volumes::find(&id).map(|v| v.locked).unwrap_or_default();
                            let more = if left.is_empty() { String::new() } else { format!(" Still locked (another password): {}.", left.join(", ")) };
                            self.sys.notify("Unlocked", &format!("\"{name}\" is open at {p}. Lock it again in Disk Manager.{more}"), Level::Success)
                        }
                        Err(e) => {
                            crate::klog!("apfs: couldn't unlock {name}: {e}");
                            self.sys.notify("Couldn't unlock the drive", &e, Level::Warning)
                        }
                    }
                    return;
                }
                let r = crate::storage::unlock::unlock(&id, &secret);
                self.modal = None;
                match r {
                    Ok(disk) => {
                        let (added, _) = volumes::rescan();
                        let inner = volumes::volumes().into_iter().find(|v| v.disk_id == disk && v.fs_type.is_some());
                        let holds_lvm = volumes::volumes().into_iter().any(|v| v.disk_id == disk && v.lvm.is_some());
                        let point = inner.as_ref().and_then(|v| volumes::mount(&mut self.sys.vfs, &v.id, true).ok());
                        let inner_id = inner.map(|v| v.id);
                        self.offer_volumes(added.into_iter().filter(|a| Some(a) != inner_id.as_ref()).collect(), false);
                        match point {
                            Some(p) => self.sys.notify("Unlocked", &format!("\"{name}\" is open at {p}. Lock it again in Disk Manager."), Level::Success),
                            None if holds_lvm => self.sys.notify("Unlocked", &format!("\"{name}\" holds LVM volumes: they appear as drives of their own."), Level::Success),
                            None => self.sys.notify("Unlocked", &format!("\"{name}\" is unlocked, but GH.OS.T doesn't know the filesystem inside."), Level::Warning),
                        }
                    }
                    Err(e) => {
                        crate::klog!("bitlocker: couldn't unlock {name}: {e}");
                        self.sys.notify("Couldn't unlock the drive", &e, Level::Warning)
                    }
                }
            }
            Action::LockDrive(id) if crate::storage::unlock::unlocked_disk(&id).is_none() && crate::storage::volumes::unlocked_inside(&id) => match crate::storage::volumes::lock_inside(&mut self.sys.vfs, &id) {
                Ok(()) => self.sys.notify("Locked", "The drive's encrypted volumes are locked again; their keys are forgotten.", Level::Success),
                Err(e) => self.sys.notify("Couldn't lock the drive", &e, Level::Warning),
            },
            Action::LockDrive(id) => match crate::storage::unlock::lock(&mut self.sys.vfs, &id) {
                Ok(()) => self.sys.notify("Locked", "The drive is encrypted again; its key is forgotten.", Level::Success),
                Err(e) => self.sys.notify("Couldn't lock the drive", &e, Level::Warning),
            },
            Action::DeletePartition(id) => match crate::storage::parted::delete(&mut self.sys.vfs, &id) {
                Ok(()) => self.sys.notify("Partition deleted", "Its space is free for a new partition.", Level::Success),
                Err(e) => self.sys.notify("Couldn't delete the partition", &e, Level::Warning),
            },
            Action::AttachImage(path) => match crate::storage::image::attach(&self.sys.vfs, &path) {
                Ok(_) => self.sys.notify("Disk image attached", &format!("{}: its drives appear like any other. Detach it in Disk Manager.", crate::fs::file_name(&path)), Level::Success),
                Err(e) => {
                    crate::klog!("image: can't attach {path}: {e}");
                    self.sys.notify("Couldn't attach the disk image", &e, Level::Warning)
                }
            },
            Action::DetachImage(disk) => {
                for v in crate::storage::volumes::volumes().into_iter().filter(|v| v.disk_id == disk && v.mount.is_some()) {
                    let _ = crate::storage::volumes::unmount(&mut self.sys.vfs, &v.id);
                }
                crate::storage::image::detach(disk);
                self.sys.notify("Disk image detached", "", Level::Info);
            }
            Action::PowerNow(off) => {
                for j in self.sys.transfers.jobs.iter_mut() {
                    j.cancelled = true;
                }
                // let the cancelled jobs give back what they set aside
                crate::apps::transfers::step(&mut self.sys, 50);
                self.power(off)
            }
            Action::CheckUpdates(manual) => self.check_updates(manual),
            Action::WriteMedia(disk) => {
                let name = crate::bootmaker::usb_drives().into_iter().find(|d| d.0 == disk).map(|d| d.1).unwrap_or_else(|| "the drive".into());
                self.sys.actions.push(Action::Prompt {
                    title: format!("Erase {name}?"),
                    body: "Everything on this drive will be replaced by GH.OS.T. This can't be undone.".into(),
                    buttons: alloc::vec![("Erase and write".into(), Action::WriteMediaNow(disk)), ("Cancel".into(), Action::Nothing)],
                });
            }
            Action::WriteMediaNow(disk) => match crate::bootmaker::write_usb(&mut self.sys, disk) {
                Ok(msg) => self.sys.notify("Bootable USB drive ready", &msg, Level::Success),
                Err(e) => self.sys.notify("Couldn't write the USB drive", &e, Level::Warning),
            },
            Action::WifiConnect { ssid, password } => crate::wifi::connect(&ssid, &password, ""),
            Action::WifiDisconnect => crate::wifi::disconnect(),
            Action::WifiForget(ssid) => crate::wifi::forget(&ssid),
            Action::InstallUpdate => self.install_update(),
            Action::StopDriver(i, disable) => {
                self.sys.drivers.stop(i, disable);
                self.after_driver_change(i);
            }
            Action::StartDriver(i) => {
                self.sys.drivers.start(i);
                self.after_driver_change(i);
            }
            Action::DeletePaths(paths) => {
                let mut n = 0;
                for p in &paths {
                    match crate::apps::recycle::delete(&mut self.sys, p) {
                        Ok(()) => n += 1,
                        Err(e) => self.sys.notify("Delete failed", &format!("{}: {}", p, e.msg()), Level::Warning),
                    }
                }
                if settings::on("notif_files") {
                    if crate::apps::recycle::enabled() {
                        self.sys.notify("Moved to the Recycle Bin", &format!("{n} item(s)"), Level::Success);
                    } else {
                        self.sys.notify("Deleted", &format!("{n} item(s) deleted"), Level::Success);
                    }
                }
            }
            Action::EmptyRecycleBin => {
                let all = crate::apps::recycle::items(&self.sys);
                let n = all.iter().filter(|it| self.sys.vfs.remove_all(&it.slot).is_ok()).count();
                self.sys.notify("Recycle Bin emptied", &format!("{n} item(s) deleted for good"), Level::Success);
            }
            Action::SetSetting(k, v) => {
                if k == "__reset__" {
                    settings::reset_all();
                } else {
                    crate::tz::set_setting(k, v);
                }
                if k == "display_brightness" {
                    crate::acpi::set_brightness(settings::get(k));
                }
                save_settings(&mut self.sys);
            }
            Action::CloseWindow(id) => {
                if let Some(i) = self.index_of(id) {
                    self.close_index(i);
                }
            }
            Action::SetWallpaper(path) => match self.set_wallpaper_image(&path) {
                Ok(()) => {
                    save_settings(&mut self.sys);
                    self.sys.notify("Wallpaper updated", crate::fs::file_name(&path), Level::Success);
                }
                Err(e) => self.sys.notify("Can't use this image", &e, Level::Warning),
            },
            Action::MountVolume { id, choice, remember } => {
                use crate::storage::volumes::{self, Choice};
                if remember {
                    volumes::remember(&mut self.sys.vfs, &id, choice);
                }
                if choice == Choice::Ignore {
                    return;
                }
                match volumes::mount(&mut self.sys.vfs, &id, choice == Choice::Open) {
                    Ok(point) => {
                        let ro = volumes::find(&id).map(|v| v.read_only).unwrap_or(true);
                        if settings::on("notif_storage") {
                            self.sys.notify("Drive ready", &format!("Mounted at {point}{}", if ro { " (read-only)" } else { "" }), Level::Success);
                        }
                        self.open(AppId::Explorer, Some(point));
                    }
                    Err(e) => self.sys.notify("Can't open this drive", &e, Level::Warning),
                }
            }
            Action::Unmount(id) => match crate::storage::volumes::unmount(&mut self.sys.vfs, &id) {
                Ok(()) => self.sys.notify("Safe to remove", "The drive was unmounted.", Level::Success),
                Err(e) => self.sys.notify("Unmount failed", &e, Level::Warning),
            },
            Action::ContextMenu(items) => self.open_menu(items),
            Action::Ask { title, body, initial, ok, then } => {
                self.modal = Some(Notice {
                    title,
                    body,
                    level: Level::Info,
                    born: 0,
                    buttons: alloc::vec![(ok, Action::Nothing), ("Cancel".into(), Action::Nothing)],
                    check: None,
                    input: Some(initial),
                    then: Some(then),
                });
            }
            Action::Paste(dir) => fileops::paste(&mut self.sys, &dir),
            Action::Clipboard(p, cut) => self.sys.clipboard = Some(if cut { apps::Clip::Cut(p) } else { apps::Clip::Copy(p) }),
            Action::Compress(p) => fileops::compress(&mut self.sys, &p),
            Action::ExtractHere(p) => fileops::extract_here(&mut self.sys, &p),
            Action::SendToDesktop(p) => fileops::send_to_desktop(&mut self.sys, &p),
            Action::CreateLink { target, dir } => fileops::create_link(&mut self.sys, &target, &dir),
            Action::OpenPath(p) => {
                if self.sys.vfs.is_dir(&p) {
                    self.open(AppId::Explorer, Some(p));
                } else {
                    self.sys.open_file(&p);
                }
            }
            Action::Scan(p) => {
                let (n, hits) = if self.sys.vfs.is_dir(&p) {
                    crate::watchdog::scan_tree(&self.sys.vfs, &p)
                } else {
                    let d = self.sys.vfs.read(&p).unwrap_or_default();
                    (1, crate::watchdog::scan(&p, &d).into_iter().map(|f| (p.clone(), f)).collect())
                };
                if hits.is_empty() {
                    self.sys.notify("Watchdog: no threats", &format!("{n} file(s) scanned in {}", crate::fs::file_name(&p)), Level::Success);
                } else {
                    let f = &hits[0];
                    self.sys.notify("Watchdog found threats", &format!("{} finding(s). First: {} in {}", hits.len(), f.1.rule, crate::fs::file_name(&f.0)), Level::Danger);
                }
            }
            Action::Pin(id, on) => {
                self.sys.pinned.retain(|&a| a != id);
                if on {
                    self.sys.pinned.push(id);
                }
                self.save_shell_config();
            }
            Action::DesktopEntry(e, on) => {
                self.sys.desktop_entries.retain(|x| *x != e);
                if on {
                    self.sys.desktop_entries.push(e);
                }
                self.save_shell_config();
            }
            Action::Win(id, cmd) => {
                let Some(i) = self.index_of(id) else { return };
                let wa = self.work_area();
                match cmd {
                    WinCmd::Minimize => self.minimize_index(i),
                    WinCmd::ToggleMax => self.toggle_max(i),
                    WinCmd::Close => self.close_index(i),
                    WinCmd::Focus => self.focus_index(i),
                    WinCmd::CloseAll => {
                        let app = self.windows[i].app.id();
                        for j in (0..self.windows.len()).rev() {
                            if self.windows[j].app.id() == app {
                                self.close_index(j);
                            }
                        }
                    }
                    WinCmd::SnapLeft | WinCmd::SnapRight => {
                        let w = &mut self.windows[i];
                        if w.restore.is_none() {
                            w.restore = Some(w.rect);
                        }
                        w.rect = if cmd == WinCmd::SnapLeft { Rect::new(0, 0, wa.w / 2, wa.h) } else { Rect::new(wa.w / 2, 0, wa.w - wa.w / 2, wa.h) };
                        self.focus_index(i);
                    }
                }
            }
            Action::ShowDesktop => {
                let any_visible = self.windows.iter().any(|w| !w.minimized && !w.closing());
                for i in 0..self.windows.len() {
                    if any_visible {
                        self.minimize_index(i);
                    } else if self.windows[i].minimized {
                        let from = self.taskbar_icon_rect(self.windows[i].app.id());
                        let to = self.windows[i].rect;
                        self.windows[i].minimized = false;
                        self.start_win_anim(i, from, to, true, anim::End::Show);
                    }
                }
                self.desk_focus = any_visible;
            }
            Action::Lock => {
                self.lock_if_protected();
                if self.lock.is_none() {
                    self.sys.notify("No password set", "Set a password during installation to use the lock screen.", Level::Info);
                }
            }
            Action::App(cmd) => {
                if let Some(i) = self.focused() {
                    self.windows[i].app.command(cmd, &mut self.sys);
                }
            }
            Action::CopyText(t) => apps::copy_text(&t),
            Action::ScreenOff => self.screen_off(),
            Action::Nothing => {}
        }
    }

    // ------------------------------------------------------------------ menus

    fn open_menu(&mut self, items: Vec<MenuItem>) {
        if items.is_empty() {
            return;
        }
        let mut m = Menu::new(items, self.mx + 2, self.my + 2);
        m.reveal_checked(10);
        self.menu = Some(m);
        self.menu_t = crate::time::uptime_ms();
        self.home = false;
        self.flyout = Flyout::None;
        self.dirty = true;
    }

    fn finish_ask(&mut self, then: AskThen, text: &str) {
        match then {
            AskThen::BookmarkName(url) => crate::web::store::STORE.lock().rename_mark(&url, text),
            AskThen::Shortcut => {
                let url = crate::web::address_to_url(text);
                crate::web::store::STORE.lock().toggle_shortcut(&url, crate::web::host_of(&url).trim_start_matches("www."));
            }
            AskThen::Rename(p) => fileops::rename(&mut self.sys, &p, text),
            AskThen::NewFolder(d) => fileops::new_folder(&mut self.sys, &d, text),
            AskThen::NewFile(d) => fileops::new_file(&mut self.sys, &d, text),
            AskThen::WifiPassword(ssid) => {
                crate::wifi::connect(&ssid, text, "");
                self.flyout = Flyout::Network;
            }
            AskThen::PartSize { disk, first, last, kind } => {
                let ss = crate::storage::disk(disk).map(|d| d.lock().info.sector_size as u64).unwrap_or(512);
                let free = (last - first + 1) * ss;
                // whole MiBs, so the next partition starts aligned too
                let align = (1u64 << 20) / ss;
                // the size offered (rounded for showing) means all of it
                let asked = if text.trim() == crate::fs::human_size(free) { Some(free) } else { crate::storage::parted::parse_size(text, free) };
                match asked.map(|b| b / ss / align * align) {
                    Some(n) if n * ss >= crate::storage::parted::MIN_FREE => {
                        // no sliver too small to use is left behind
                        let last = if n * ss + 2 * crate::storage::parted::MIN_FREE > free { last } else { first + n - 1 };
                        self.sys.actions.push(Action::DiskOp(crate::storage::parted::Op::NewPartition { disk, first, last }, kind));
                    }
                    Some(_) => self.sys.notify("Too small", &format!("Partitions need at least {}.", crate::fs::human_size(crate::storage::parted::MIN_FREE)), Level::Warning),
                    None => self.sys.notify("Not a size", &format!("\"{text}\" isn't a size GH.OS.T understands. Try 500 MB, 20 GB or 50%."), Level::Warning),
                }
            }
            AskThen::Unlock(id) => {
                let name = crate::storage::volumes::find(&id).map(|v| v.display_name()).unwrap_or_default();
                self.modal = Some(Notice {
                    title: format!("Unlocking \"{name}\"..."),
                    body: "Checking the key takes a few seconds (it's meant to be slow for anyone guessing).".into(),
                    level: Level::Info,
                    born: 0,
                    buttons: Vec::new(),
                    check: None,
                    input: None,
                    then: None,
                });
                self.sys.actions.push(Action::Later(alloc::boxed::Box::new(Action::UnlockNow { id, secret: text.into() })));
            }
            AskThen::DiskOp(op, kind) => {
                // a "please wait" screen first: formatting can take a few seconds
                let what = match &op {
                    crate::storage::parted::Op::Format { .. } => "Formatting",
                    crate::storage::parted::Op::NewPartition { .. } => "Making the partition",
                    crate::storage::parted::Op::Erase { .. } => "Erasing the disk",
                };
                self.modal = Some(Notice {
                    title: format!("{what}..."),
                    body: format!("Writing an empty {} filesystem. This takes a few seconds; don't unplug the drive.", kind.name()),
                    level: Level::Info,
                    born: 0,
                    buttons: Vec::new(),
                    check: None,
                    input: None,
                    then: None,
                });
                self.sys.actions.push(Action::Later(alloc::boxed::Box::new(Action::DiskOpNow(op, kind, text.into()))));
            }
            AskThen::SaveIso => match crate::bootmaker::save(&mut self.sys, text) {
                Ok(msg) => self.sys.notify("Bootable ISO saved", &msg, Level::Success),
                Err(e) => self.sys.notify("Couldn't create the ISO", &e, Level::Warning),
            },
            AskThen::SetTime => match parse_datetime(text) {
                Some((y, mo, d, h, mi, s)) => {
                    let utc = rtc::local_to_utc(y, mo, d, h, mi, s);
                    rtc::set_utc(utc);
                    if settings::on("ntp") {
                        // a time set by hand would be overwritten by the next sync
                        settings::set("ntp", 0);
                        save_settings(&mut self.sys);
                        self.sys.notify("Clock set", "Set time automatically was turned off so your time stays.", Level::Success);
                    } else {
                        self.sys.notify("Clock set", &format!("{} {:02}:{:02}", format_date(&local_time()), h, mi), Level::Success);
                    }
                    self.clock = self.clock_text();
                }
                None => self.sys.notify("Couldn't read that date", "Type it like 2026-12-07 18:30.", Level::Warning),
            },
        }
        self.desk_cache = None;
    }

    fn ask_rename(&mut self, path: String) {
        let name = crate::fs::file_name(&path).to_string();
        self.run_action(Action::Ask { title: "Rename".into(), body: format!("New name for \"{name}\":"), initial: name, ok: "Rename".into(), then: AskThen::Rename(path) });
    }

    fn confirm_delete(&mut self, path: String) {
        let body = crate::apps::recycle::fate(&format!("\"{}\"", fileops::display_name(crate::fs::file_name(&path))));
        self.run_action(Action::Prompt {
            title: "Delete this item?".into(),
            body,
            buttons: alloc::vec![("Delete".into(), Action::DeletePaths(alloc::vec![path])), ("Cancel".into(), Action::Nothing)],
        });
    }

    /// Menu for an app on the taskbar or in Home.
    fn app_menu(&self, id: AppId, from_home: bool) -> Vec<MenuItem> {
        let pinned = self.sys.pinned.contains(&id);
        let on_desk = self.sys.desktop_entries.iter().any(|e| *e == format!("app:{}", id.key()));
        let wins: Vec<u32> = self.windows.iter().filter(|w| w.app.id() == id).map(|w| w.id).collect();
        let mut v = alloc::vec![MenuItem::header(id.name()), MenuItem::new(if wins.is_empty() || from_home { "Open" } else { "New window" }, Action::Open(id, None)).icon(id.icon())];
        v.push(MenuItem::sep());
        v.push(MenuItem::new(if pinned { "Unpin from taskbar" } else { "Pin to taskbar" }, Action::Pin(id, !pinned)).icon(Icon::Taskbar));
        v.push(MenuItem::new(if on_desk { "Remove from desktop" } else { "Add to desktop" }, Action::DesktopEntry(format!("app:{}", id.key()), !on_desk)).icon(Icon::Monitor));
        if !wins.is_empty() && !from_home {
            v.push(MenuItem::sep());
            if wins.len() == 1 {
                v.push(MenuItem::new("Close window", Action::CloseWindow(wins[0])));
            } else {
                v.push(MenuItem::new(format!("Close all {} windows", wins.len()), Action::Win(wins[0], WinCmd::CloseAll)));
            }
        }
        v
    }

    fn taskbar_menu(&self) -> Vec<MenuItem> {
        alloc::vec![
            MenuItem::new("Task Manager", Action::Open(AppId::TaskManager, None)).icon(Icon::Chart).hint("Ctrl+Shift+Esc"),
            MenuItem::new("Show desktop", Action::ShowDesktop).icon(Icon::Monitor).hint("Win+D"),
            MenuItem::sep(),
            MenuItem::sub("Alignment", alloc::vec![
                MenuItem::new("Center", Action::SetSetting("taskbar_align", 0)).checked(settings::get("taskbar_align") == 0),
                MenuItem::new("Left", Action::SetSetting("taskbar_align", 1)).checked(settings::get("taskbar_align") == 1),
            ]),
            MenuItem::new("Show window titles", Action::SetSetting("taskbar_labels", !settings::on("taskbar_labels") as i32)).checked(settings::on("taskbar_labels")),
            MenuItem::new("Taskbar settings", Action::Open(AppId::Settings, Some("cat:Taskbar & Home".into()))).icon(Icon::Gear),
        ]
    }

    /// Win+X style menu on the Home button.
    fn power_user_menu(&self) -> Vec<MenuItem> {
        alloc::vec![
            MenuItem::new("Files", Action::Open(AppId::Explorer, None)).icon(Icon::Folder).hint("Win+F"),
            MenuItem::new("Settings", Action::Open(AppId::Settings, None)).icon(Icon::Gear).hint("Win+S"),
            MenuItem::new("Terminal", Action::Open(AppId::Terminal, None)).icon(Icon::Terminal).hint("Win+T"),
            MenuItem::new("Run", Action::Open(AppId::Run, None)).icon(Icon::Forward).hint("Win+R"),
            MenuItem::new("Task Manager", Action::Open(AppId::TaskManager, None)).icon(Icon::Chart).hint("Ctrl+Shift+Esc"),
            MenuItem::new("Disk Manager", Action::Open(AppId::DiskManager, None)).icon(Icon::Disk),
            MenuItem::new("Watchdog", Action::Open(AppId::Watchdog, None)).icon(Icon::Shield),
            MenuItem::sep(),
            MenuItem::new("Show desktop", Action::ShowDesktop).icon(Icon::Monitor).hint("Win+D"),
            MenuItem::new("Lock", Action::Lock).icon(Icon::Lock).hint("Win+L"),
            MenuItem::new("Restart", Action::Prompt { title: "Restart GH.OS.T?".into(), body: "Open files are saved; the computer restarts.".into(), buttons: alloc::vec![("Restart".into(), Action::Reboot), ("Cancel".into(), Action::Nothing)] }).icon(Icon::Restart),
            MenuItem::new("Shut down", Action::Prompt { title: "Shut down GH.OS.T?".into(), body: "The computer turns off.".into(), buttons: alloc::vec![("Shut down".into(), Action::Shutdown), ("Cancel".into(), Action::Nothing)] }).icon(Icon::Power),
        ]
    }

    fn desktop_menu(&self) -> Vec<MenuItem> {
        let size = settings::get("desktop_icon_size");
        let has = |e: &str| self.sys.desktop_entries.iter().any(|x| x == e);
        let walls: Vec<MenuItem> = wallpaper::NAMES
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 6 || self.custom_wall.is_some())
            .map(|(i, n)| MenuItem::new(*n, Action::SetSetting("wallpaper", i as i32)).checked(settings::get("wallpaper") == i as i32))
            .collect();
        let accents: Vec<MenuItem> = settings::ACCENTS
            .iter()
            .enumerate()
            .map(|(i, (n, _))| MenuItem::new(*n, Action::SetSetting("accent", i as i32)).checked(settings::get("accent") == i as i32))
            .collect();
        alloc::vec![
            MenuItem::sub("View", alloc::vec![
                MenuItem::new("Small icons", Action::SetSetting("desktop_icon_size", 0)).checked(size == 0),
                MenuItem::new("Medium icons", Action::SetSetting("desktop_icon_size", 1)).checked(size == 1),
                MenuItem::new("Large icons", Action::SetSetting("desktop_icon_size", 2)).checked(size == 2),
                MenuItem::sep(),
                MenuItem::new("Show desktop icons", Action::SetSetting("desktop_icons", !settings::on("desktop_icons") as i32)).checked(settings::on("desktop_icons")),
                MenuItem::new("This PC", Action::DesktopEntry("pc".into(), !has("pc"))).checked(has("pc")),
                MenuItem::new("Home folder", Action::DesktopEntry("home".into(), !has("home"))).checked(has("home")),
            ]),
            MenuItem::new("Refresh", Action::SetSetting("desktop_icons", settings::get("desktop_icons"))).icon(Icon::Restart).hint("F5"),
            MenuItem::sep(),
            MenuItem::sub("New", alloc::vec![
                MenuItem::new("Folder", Action::Ask { title: "New folder".into(), body: "Name of the new folder:".into(), initial: "New folder".into(), ok: "Create".into(), then: AskThen::NewFolder(fileops::DESKTOP.into()) }).icon(Icon::Folder),
                MenuItem::new("Text document", Action::Ask { title: "New text document".into(), body: "Name of the new file:".into(), initial: "New text document.txt".into(), ok: "Create".into(), then: AskThen::NewFile(fileops::DESKTOP.into()) }).icon(Icon::Text),
                MenuItem::new("Shortcut to This PC", Action::CreateLink { target: "/".into(), dir: fileops::DESKTOP.into() }).icon(Icon::Monitor),
            ]),
            MenuItem::new("Paste", Action::Paste(fileops::DESKTOP.into())).icon(Icon::File).hint("Ctrl+V").enabled(self.sys.clipboard.is_some()),
            MenuItem::new("Open desktop folder", Action::Open(AppId::Explorer, Some(fileops::DESKTOP.into()))).icon(Icon::Folder),
            MenuItem::new("Open in Terminal", Action::Open(AppId::Terminal, Some(fileops::DESKTOP.into()))).icon(Icon::Terminal),
            MenuItem::sep(),
            MenuItem::sub("Wallpaper", walls),
            MenuItem::sub("Accent color", accents),
            MenuItem::new("Personalize", Action::Open(AppId::Settings, Some("cat:Personalization".into()))).icon(Icon::Palette),
            MenuItem::new("Display settings", Action::Open(AppId::Settings, Some("cat:Display".into()))).icon(Icon::Monitor),
        ]
    }

    fn desk_item_menu(&mut self, i: usize) -> Vec<MenuItem> {
        let items = self.desktop_items();
        let Some(item) = items.get(i).cloned() else { return Vec::new() };
        match item.kind {
            DeskKind::Entry(e) => {
                let mut v = alloc::vec![MenuItem::header(item.name.clone()), MenuItem::new("Open", Action::Nothing).icon(item.icon)];
                // "Open" is routed through the normal desktop-open path below.
                v[1].action = match e.as_str() {
                    "pc" => Action::Open(AppId::Explorer, Some("/".into())),
                    "home" => Action::Open(AppId::Explorer, Some("/home/ghost".into())),
                    other => match other.strip_prefix("app:").and_then(AppId::from_key) {
                        Some(id) => Action::Open(id, None),
                        None => Action::Nothing,
                    },
                };
                if let Some(id) = e.strip_prefix("app:").and_then(AppId::from_key) {
                    let pinned = self.sys.pinned.contains(&id);
                    v.push(MenuItem::new(if pinned { "Unpin from taskbar" } else { "Pin to taskbar" }, Action::Pin(id, !pinned)).icon(Icon::Taskbar));
                }
                if e != "installer" {
                    v.push(MenuItem::sep());
                    v.push(MenuItem::new("Remove from desktop", Action::DesktopEntry(e, false)).hint("Del"));
                }
                v
            }
            DeskKind::File(p) => {
                let is_dir = self.sys.vfs.is_dir(&p);
                let mut v = alloc::vec![MenuItem::new("Open", Action::OpenPath(p.clone())).icon(item.icon).hint("Enter")];
                if !is_dir && !item.link {
                    v.push(MenuItem::sub("Open with", alloc::vec![
                        MenuItem::new("Text Editor", Action::Open(AppId::Editor, Some(p.clone()))).icon(Icon::Text),
                        MenuItem::new("Image Viewer", Action::Open(AppId::ImageViewer, Some(p.clone()))).icon(Icon::Image),
                        MenuItem::new("Archive Manager", Action::Open(AppId::ArchiveManager, Some(p.clone()))).icon(Icon::Archive),
                    ]));
                }
                if let Some(t) = fileops::link_target(&self.sys, &p) {
                    v.push(MenuItem::new("Open file location", Action::Open(AppId::Explorer, Some(crate::fs::parent(&t)))).icon(Icon::Folder));
                }
                v.push(MenuItem::sep());
                v.push(MenuItem::new("Cut", Action::Clipboard(p.clone(), true)).hint("Ctrl+X"));
                v.push(MenuItem::new("Copy", Action::Clipboard(p.clone(), false)).hint("Ctrl+C"));
                v.push(MenuItem::new("Rename", Action::Ask { title: "Rename".into(), body: "New name:".into(), initial: crate::fs::file_name(&p).into(), ok: "Rename".into(), then: AskThen::Rename(p.clone()) }).hint("F2"));
                v.push(MenuItem::new("Delete", Action::Prompt {
                    title: "Delete this item?".into(),
                    body: crate::apps::recycle::fate(&format!("\"{}\"", item.name)),
                    buttons: alloc::vec![("Delete".into(), Action::DeletePaths(alloc::vec![p.clone()])), ("Cancel".into(), Action::Nothing)],
                }).hint("Del"));
                v.push(MenuItem::sep());
                v.push(MenuItem::new("Compress to ZIP", Action::Compress(p.clone())).icon(Icon::Archive));
                v.push(MenuItem::new("Scan with Watchdog", Action::Scan(p.clone())).icon(Icon::Shield));
                v
            }
        }
    }

    /// React to disks appearing or disappearing: clean up removed volumes, offer new ones.
    pub fn storage_changed(&mut self, at_boot: bool) {
        let (added, removed) = crate::storage::volumes::rescan();
        for (id, point) in removed {
            if let Some(p) = point {
                self.sys.vfs.mounts.retain(|m| m.point != p);
                self.sys.vfs.version += 1;
                if settings::on("notif_storage") {
                    self.sys.notify("Drive removed", &p, Level::Warning);
                }
            }
            let _ = id;
        }
        self.offer_volumes(added, at_boot);
    }

    /// Apply remembered choices / the auto-mount policy, or ask with a pop-up.
    pub fn offer_volumes(&mut self, added: Vec<String>, at_boot: bool) {
        use crate::storage::volumes::{self, Choice};
        // While installing, drives stay unmounted and quiet: the installer owns the disks.
        if crate::bootmedia::mode() == crate::bootmedia::Mode::Install || self.windows.iter().any(|w| w.app.id() == AppId::Installer) {
            return;
        }
        for id in added {
            let Some(v) = volumes::find(&id) else { continue };
            if let Some(kind) = v.encryption() {
                if crate::storage::unlock::unlocked_disk(&id).is_some() || (v.part.system && !settings::on("automount_hidden")) {
                    continue;
                }
                if v.bitlocker.as_ref().is_some_and(|b| b.suspended()) {
                    self.sys.actions.push(Action::UnlockNow { id: id.clone(), secret: String::new() });
                    continue;
                }
                let id2 = id.clone();
                self.toasts.push(Notice {
                    title: "Encrypted drive found".into(),
                    body: format!("{} - {} {kind} \"{}\"", v.disk_model, crate::fs::human_size(v.part.byte_len()), v.display_name()),
                    level: Level::Info,
                    born: crate::time::uptime_ms(),
                    buttons: alloc::vec![("Unlock".into(), Action::Unlock(id2)), ("Ignore".into(), Action::Nothing)],
                    check: None,
                    input: None,
                    then: None,
                });
                continue;
            }
            // a Mac drive with FileVault: unlocked (and opened) with a user's password
            if !v.locked.is_empty() && !volumes::unlocked_inside(&id) && !v.is_boot && v.mount.is_none() && !(v.part.system && !settings::on("automount_hidden")) {
                let id2 = id.clone();
                self.toasts.push(Notice {
                    title: "Encrypted drive found".into(),
                    body: format!("{} - {} Mac drive (FileVault) \"{}\"", v.disk_model, crate::fs::human_size(v.part.byte_len()), v.display_name()),
                    level: Level::Info,
                    born: crate::time::uptime_ms(),
                    buttons: alloc::vec![("Unlock".into(), Action::Unlock(id2)), ("Ignore".into(), Action::Nothing)],
                    check: None,
                    input: None,
                    then: None,
                });
                continue;
            }
            if v.is_boot || v.mount.is_some() || v.fs_type.is_none() {
                continue;
            }
            if v.part.system && !settings::on("automount_hidden") {
                continue;
            }
            let choice = volumes::remembered(&self.sys.vfs, &id).or(match settings::get("automount") {
                1 => Some(Choice::ReadOnly),
                2 => Some(Choice::Open),
                3 => Some(Choice::Ignore),
                _ => None,
            });
            if let Some(c) = choice {
                if c != Choice::Ignore {
                    let _ = volumes::mount(&mut self.sys.vfs, &id, c == Choice::Open);
                }
                continue;
            }
            let fs = v.fs_type.unwrap_or("?");
            let kind = if v.removable { "Drive connected" } else if at_boot { "Drive found" } else { "Drive connected" };
            let body = format!(
                "{} - {} {} \"{}\"{}",
                v.disk_model,
                crate::fs::human_size(v.part.byte_len()),
                fs,
                v.display_name(),
                if v.can_write || v.write_refusal.is_some() { "" } else { "  (read-only driver)" }
            );
            let body = match &v.write_refusal {
                Some(why) => format!("{body}\nRead-only: {why}"),
                None => body,
            };
            let id2 = id.clone();
            let id3 = id.clone();
            self.toasts.push(Notice {
                title: kind.into(),
                body: format!("{body}\nWatchdog scans files when they are opened."),
                level: Level::Info,
                born: crate::time::uptime_ms(),
                buttons: alloc::vec![
                    ("Open".into(), Action::MountVolume { id, choice: Choice::Open, remember: false }),
                    ("Read-only".into(), Action::MountVolume { id: id2, choice: Choice::ReadOnly, remember: false }),
                    ("Ignore".into(), Action::MountVolume { id: id3, choice: Choice::Ignore, remember: false }),
                ],
                check: Some(("Remember this drive".into(), false)),
                input: None,
                then: None,
            });
        }
        self.dirty = true;
    }

    fn after_driver_change(&mut self, i: usize) {
        let e = &self.sys.drivers.entries[i];
        let msg = format!("{}: {}", e.driver.manifest().name, e.state.label());
        let _ = self.sys.vfs.write("/system/config/drivers.conf", self.sys.drivers.disabled_ids().join("\n").as_bytes());
        if settings::on("notif_drivers") {
            self.sys.notify("Driver updated", &msg, Level::Info);
        }
    }

    fn power(&mut self, shutdown: bool) -> ! {
        let th = Theme::current();
        self.back.fill(self.back.bounds(), th.bg);
        let (cx, cy) = (self.w / 2, self.h / 2);
        icons::draw(&mut self.back, Icon::Ghost, Rect::new(cx - 40, cy - 100, 80, 80), th.accent);
        let msg = if shutdown { "Shutting down..." } else { "Restarting..." };
        font::draw_center(&mut self.back, 0, self.w, cy + 10, msg, th.text, Style::Title);
        self.fb.present(&self.back, self.back.bounds());
        crate::klog!("power: {}", msg);
        crate::storage::volumes::flush_all();
        crate::klog!("power: disks flushed");
        crate::time::busy_wait_us(300_000);
        crate::arch::cli();
        if shutdown {
            crate::power::shutdown();
        } else {
            crate::power::reboot();
        }
        // Everything failed: tell the user rather than leave a frozen screen.
        self.back.fill(self.back.bounds(), th.bg);
        font::draw_center(&mut self.back, 0, self.w, cy, "It's now safe to turn off your computer.", th.text, Style::Title);
        self.fb.present(&self.back, self.back.bounds());
        crate::arch::halt_forever()
    }

    fn power_request(&mut self, shutdown: bool) {
        self.home = false;
        self.power_menu = false;
        if settings::on("home_power_confirm") {
            let (t, b, a) = if shutdown {
                ("Shut down GH.OS.T?", "Unsaved files in the RAM filesystem will be lost.", Action::Shutdown)
            } else {
                ("Restart GH.OS.T?", "Unsaved files in the RAM filesystem will be lost.", Action::Reboot)
            };
            self.sys.actions.push(Action::Prompt {
                title: t.into(),
                body: b.into(),
                buttons: alloc::vec![(if shutdown { "Shut down" } else { "Restart" }.into(), a), ("Cancel".into(), Action::Nothing)],
            });
        } else {
            self.sys.actions.push(if shutdown { Action::Shutdown } else { Action::Reboot });
        }
    }

    // ------------------------------------------------------------------ input

    pub fn input(&mut self, ev: InputEvent) {
        self.last_input = crate::time::uptime_ms();
        self.stats.events += 1;
        if self.screen_off {
            // input still arriving from the click that turned the screen off doesn't count
            if crate::time::uptime_ms() - self.screen_off_at > 600 {
                self.screen_on();
            }
            return;
        }
        if let Some(l) = &mut self.lock {
            match ev {
                InputEvent::Key(k) => {
                    if l.key(k) {
                        self.lock = None;
                    }
                    self.dirty = true;
                }
                InputEvent::Mouse { dx, dy, .. } => {
                    self.mx = (self.mx + dx).clamp(0, self.w - 1);
                    self.my = (self.my + dy).clamp(0, self.h - 1);
                }
                InputEvent::MouseAbs { x, y, .. } => {
                    self.mx = (x as i64 * self.w as i64 / 65536) as i32;
                    self.my = (y as i64 * self.h as i64 / 65536) as i32;
                }
                InputEvent::Scroll { .. } => {}
            }
            return;
        }
        match ev {
            InputEvent::Key(k) => self.key(k),
            InputEvent::Mouse { dx, dy, wheel, buttons } => self.mouse(dx, dy, wheel, buttons),
            InputEvent::MouseAbs { x, y, wheel, buttons } => {
                let ax = (x as i64 * self.w as i64 / 65536) as i32;
                let ay = (y as i64 * self.h as i64 / 65536) as i32;
                self.mouse_to(ax, ay, wheel, buttons);
            }
            InputEvent::Scroll { lines } => self.on_wheel(lines),
        }
        self.process_actions();
        self.launch_from = None;
    }

    fn mouse(&mut self, dx: i32, dy: i32, wheel: i32, raw_buttons: u8) {
        let speed = settings::get("mouse_speed") as f32 / 10.0;
        // Smooth acceleration: gain grows gently with movement speed (no sudden steps). Speed is
        // counts per 8 ms (one report of a 125 Hz mouse) over the time since the last movement,
        // so the feel doesn't depend on the mouse's report rate or on how many reports one frame
        // gathered.
        let now = crate::arch::rdtsc();
        let dt_us = if self.motion_tsc == 0 { 8000 } else { crate::time::ticks_to_us(now - self.motion_tsc).clamp(1000, 50_000) };
        self.motion_tsc = now;
        let accel = if settings::on("mouse_accel") {
            let v = libm::sqrtf((dx * dx + dy * dy) as f32) * 8000.0 / dt_us as f32;
            (1.0 + (v - 2.0).max(0.0) * 0.06).min(2.2)
        } else {
            1.0
        };
        // Keep the fractional part so slow, small movements aren't lost or rounded unevenly.
        self.sub_x += dx as f32 * speed * accel;
        self.sub_y += dy as f32 * speed * accel;
        let (mx, my) = (libm::truncf(self.sub_x), libm::truncf(self.sub_y));
        self.sub_x -= mx;
        self.sub_y -= my;
        let (x, y) = ((self.mx + mx as i32).clamp(0, self.w - 1), (self.my + my as i32).clamp(0, self.h - 1));
        self.mouse_to(x, y, wheel, raw_buttons);
    }

    /// Move the pointer to an absolute position and process buttons and wheel.
    fn mouse_to(&mut self, x: i32, y: i32, wheel: i32, raw_buttons: u8) {
        let (ox, oy) = (self.mx, self.my);
        self.mx = x.clamp(0, self.w - 1);
        self.my = y.clamp(0, self.h - 1);
        let buttons = if settings::on("mouse_swap") {
            (raw_buttons & !3) | ((raw_buttons & 1) << 1) | ((raw_buttons >> 1) & 1)
        } else {
            raw_buttons
        };
        let pressed = buttons & !self.buttons;
        let released = self.buttons & !buttons;
        self.buttons = buttons;
        if (ox, oy) != (self.mx, self.my) {
            self.on_move();
        }
        if pressed & 1 != 0 {
            self.on_down(false);
        }
        if pressed & 2 != 0 {
            self.on_down(true);
        }
        if released & 1 != 0 {
            self.on_up();
        }
        if wheel != 0 {
            let mut lines = wheel * settings::get("scroll_lines");
            if settings::on("scroll_invert") {
                lines = -lines;
            }
            self.on_wheel(lines);
        }
    }

    fn on_move(&mut self) {
        let (x, y) = (self.mx, self.my);
        match self.drag {
            Drag::Move { id, ox, oy } => {
                if let Some(i) = self.index_of(id) {
                    let wa = self.work_area();
                    let w = &mut self.windows[i];
                    if let Some(r) = w.restore.take() {
                        // Dragging a maximized window restores it under the pointer.
                        w.rect = Rect::new(x - r.w / 2, y - 14, r.w, r.h);
                        self.drag = Drag::Move { id, ox: r.w / 2, oy: 14 };
                    } else {
                        w.rect.x = x - ox;
                        w.rect.y = (y - oy).clamp(0, wa.bottom() - TITLE_H);
                    }
                    self.snap = if settings::on("multitask_snap") {
                        if y <= 1 {
                            Some(wa)
                        } else if x <= 1 {
                            Some(Rect::new(0, 0, wa.w / 2, wa.h))
                        } else if x >= self.w - 2 {
                            Some(Rect::new(wa.w / 2, 0, wa.w - wa.w / 2, wa.h))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    self.dirty = true;
                }
            }
            Drag::Resize { id, start, mx, my } => {
                if let Some(i) = self.index_of(id) {
                    let w = &mut self.windows[i];
                    w.rect.w = (start.w + x - mx).max(360);
                    w.rect.h = (start.h + y - my).max(220);
                    self.dirty = true;
                }
            }
            Drag::App { id } => {
                if let Some(i) = self.index_of(id) {
                    let r = self.windows[i].content();
                    if self.windows[i].app.mouse(Mouse::Move { x, y, held: true }, r, &mut self.sys) {
                        self.dirty = true;
                    }
                }
            }
            Drag::None => {
                if let Some(m) = &mut self.menu {
                    let depth = m.depth();
                    let changed = m.mouse_move(x, y);
                    let (inside, bounds, structural) = (m.contains(x, y), m.bounds(), m.depth() != depth);
                    if changed {
                        if structural {
                            self.dirty = true; // a submenu opened or closed
                        } else {
                            self.mark(Some(bounds));
                        }
                    }
                    if inside {
                        return;
                    }
                }
                // Hover feedback for shell elements: redraw only the old and new highlight.
                let h = self.hits.at(x, y);
                if h.map(|t| t.0) != self.hover {
                    let old = self.hover_rect;
                    self.mark(old);
                    if self.hover.is_some_and(|t| (T_TASK..T_HOME_APP).contains(&t)) {
                        // a taskbar tooltip may be showing above the old icon
                        let tb = self.h - self.taskbar_h();
                        self.mark(Some(Rect::new(0, tb - 46, self.w, 46)));
                    }
                    self.mark(h.map(|t| t.1));
                    self.hover = h.map(|t| t.0);
                    self.hover_rect = h.map(|t| t.1);
                    self.tip = (self.hover, crate::time::uptime_ms());
                }
                // Caption buttons (minimize / maximize / close).
                let cap = self.window_at(x, y).and_then(|i| {
                    let w = &self.windows[i];
                    [(0u8, w.btn_close()), (1, w.btn_max()), (2, w.btn_min())].into_iter().find(|(_, b)| b.contains(x, y)).map(|(k, b)| (w.id, k, b))
                });
                if cap.map(|c| (c.0, c.1)) != self.caption_hover.map(|c| (c.0, c.1)) {
                    let old = self.caption_hover.map(|c| c.2);
                    self.mark(old);
                    self.mark(cap.map(|c| c.2));
                    self.caption_hover = cap;
                }
                if let Some(i) = self.window_at(x, y) {
                    let r = self.windows[i].content();
                    if r.contains(x, y) && self.windows[i].app.mouse(Mouse::Move { x, y, held: false }, r, &mut self.sys) {
                        let wr = self.windows[i].rect;
                        self.mark(Some(wr));
                    }
                }
            }
        }
    }

    fn window_at(&self, x: i32, y: i32) -> Option<usize> {
        self.windows.iter().rposition(|w| !w.minimized && w.anim.is_none_or(|a| a.end == anim::End::Show) && w.rect.contains(x, y))
    }

    fn on_down(&mut self, right: bool) {
        let (x, y) = (self.mx, self.my);
        let now = crate::time::uptime_ms();
        let dbl_ms = settings::get("double_click") as u64;
        let double = !right
            && now - self.last_click.0 < dbl_ms
            && (x - self.last_click.1).abs() < 6
            && (y - self.last_click.2).abs() < 6;
        if !right {
            self.last_click = if double { (0, 0, 0) } else { (now, x, y) };
        }
        self.dirty = true;

        // 0. An open menu gets the click first.
        if let Some(m) = &mut self.menu {
            match m.click(x, y) {
                menu::Outcome::Stay => return,
                menu::Outcome::Chosen(a) => {
                    self.menu = None;
                    self.sys.actions.push(a);
                    return;
                }
                menu::Outcome::Close => {
                    self.menu = None;
                    if right {
                        // fall through: a right-click elsewhere opens the menu for that spot
                    } else {
                        return;
                    }
                }
            }
        }

        // 1. Modal dialog captures everything.
        if self.modal.is_some() {
            if let Some((tag, _)) = self.hits.at(x, y) {
                if tag >= T_MODAL_BTN {
                    let i = (tag - T_MODAL_BTN) as usize;
                    if let Some(mut m) = self.modal.take() {
                        if i == 0 {
                            if let (Some(text), Some(then)) = (m.input.take(), m.then.take()) {
                                self.finish_ask(then, &text);
                                return;
                            }
                        }
                        if i < m.buttons.len() {
                            let a = core::mem::replace(&mut m.buttons[i].1, Action::Nothing);
                            self.sys.actions.push(a);
                        }
                    }
                }
            }
            return;
        }
        let hit = self.hits.at(x, y);
        self.launch_from = hit.map(|h| h.1);

        // 2. Notifications.
        if let Some((tag, _)) = hit {
            if (T_TOAST..T_MODAL).contains(&tag) {
                let i = ((tag - T_TOAST) / 10) as usize;
                let b = ((tag - T_TOAST) % 10) as usize;
                if i < self.toasts.len() {
                    if b == 9 {
                        if let Some((_, on)) = &mut self.toasts[i].check {
                            *on = !*on;
                        }
                        return;
                    }
                    // Clicking the body dismisses plain notifications; questions need an answer
                    // (a button) or the explicit close button (b == 8).
                    if b == 0 && !self.toasts[i].buttons.is_empty() {
                        return;
                    }
                    let mut t = self.toasts.remove(i);
                    let checked = t.check.as_ref().map(|c| c.1).unwrap_or(false);
                    if b > 0 && b < 8 && b - 1 < t.buttons.len() {
                        let mut a = core::mem::replace(&mut t.buttons[b - 1].1, Action::Nothing);
                        if let Action::MountVolume { remember, .. } = &mut a {
                            *remember = checked;
                        }
                        self.sys.actions.push(a);
                    }
                }
                return;
            }
        }

        // 3. Home menu / flyouts.
        if right && self.home {
            if let Some((t, _)) = hit {
                if (T_HOME_APP..T_HOME_RECENT).contains(&t) {
                    if let Some(&id) = apps::ALL_APPS.get((t - T_HOME_APP) as usize) {
                        let items = self.app_menu(id, true);
                        self.open_menu(items);
                    }
                    return;
                }
            }
        }
        if self.home || self.flyout != Flyout::None {
            match hit {
                Some((tag, _)) if self.home && self.home_click(tag) => return,
                Some((tag, _)) if self.flyout == Flyout::Calendar && self.center_click(tag) => return,
                Some((T_NET_SETTINGS, _)) => {
                    self.flyout = Flyout::None;
                    self.open(AppId::Settings, Some("cat:Network & Internet".into()));
                    return;
                }
                Some((T_VOL_MUTE, _)) => {
                    let m = !settings::on("sound_mute");
                    settings::set("sound_mute", m as i32);
                    save_settings(&mut self.sys);
                    return;
                }
                Some((T_BRIGHT_TRACK, tr)) => {
                    let v = ((x - tr.x) * 100 / tr.w.max(1)).clamp(5, 100);
                    self.set_brightness(v);
                    return;
                }
                Some((T_VOL_TRACK, tr)) => {
                    let v = ((x - tr.x) * 100 / tr.w.max(1)).clamp(0, 100);
                    self.set_volume(v);
                    return;
                }
                Some((T_WIFI_SCAN, _)) => {
                    crate::wifi::scan();
                    return;
                }
                Some((t, _)) if self.flyout == Flyout::Network && (T_WIFI_ROW..T_WIFI_ROW + 100).contains(&t) => {
                    self.wifi_row_click((t - T_WIFI_ROW) as usize);
                    return;
                }
                Some((T_FLYOUT, _)) => return,
                // Clicking the button that opened a flyout closes it again.
                Some((T_TRAY_CLOCK, _)) if self.flyout == Flyout::Calendar => {
                    self.flyout = Flyout::None;
                    return;
                }
                Some((T_TRAY_NET, _)) if self.flyout == Flyout::Network => {
                    self.flyout = Flyout::None;
                    return;
                }
                Some((T_HOME, _)) => {
                    self.home = false;
                    return;
                }
                _ => {
                    let was_home = self.home;
                    self.home = false;
                    self.power_menu = false;
                    self.flyout = Flyout::None;
                    if was_home && hit.is_none() {
                        return;
                    }
                }
            }
        }

        // 4. Taskbar.
        if right && y >= self.h - self.taskbar_h() {
            let items = match hit {
                Some((t, _)) if (T_TASK..T_HOME_APP).contains(&t) => {
                    let apps = self.taskbar_apps();
                    match apps.get((t - T_TASK) as usize) {
                        Some(&id) => self.app_menu(id, false),
                        None => Vec::new(),
                    }
                }
                Some((T_HOME, _)) => self.power_user_menu(),
                _ => self.taskbar_menu(),
            };
            self.open_menu(items);
            return;
        }
        if let Some((tag, _)) = hit {
            match tag {
                T_HOME => {
                    self.home = !self.home;
                    self.query.clear();
                    self.power_menu = false;
                    return;
                }
                T_TRAY_NET => {
                    self.flyout = if self.flyout == Flyout::Network { Flyout::None } else { Flyout::Network };
                    if self.flyout == Flyout::Network {
                        crate::wifi::scan();
                    }
                    return;
                }
                T_TRAY_CLOCK => {
                    self.flyout = if self.flyout == Flyout::Calendar { Flyout::None } else { Flyout::Calendar };
                    self.unread = 0;
                    self.cal_offset = 0;
                    return;
                }
                T_TRAY_WD => return self.open(AppId::Watchdog, None),
                T_TRAY_MEM => return self.open(AppId::TaskManager, None),
                t if (T_TASK..T_HOME_APP).contains(&t) => {
                    let apps = self.taskbar_apps();
                    if let Some(&id) = apps.get((t - T_TASK) as usize) {
                        self.taskbar_click(id);
                    }
                    return;
                }
                _ => {}
            }
        }
        if y >= self.h - self.taskbar_h() {
            return;
        }

        // 5. Windows.
        if let Some(i) = self.window_at(x, y) {
            self.desk_focus = false;
            let top = self.windows.len() - 1;
            if i != top {
                self.focus_index(i);
            }
            let i = self.windows.len() - 1;
            let id = self.windows[i].id;
            let w = &self.windows[i];
            if y < w.rect.y + TITLE_H && !right {
                if w.btn_close().contains(x, y) {
                    return self.close_index(i);
                }
                if w.btn_max().contains(x, y) || double {
                    return self.toggle_max(i);
                }
                if w.btn_min().contains(x, y) {
                    self.minimize_index(i);
                    return;
                }
                self.drag = Drag::Move { id, ox: x - w.rect.x, oy: y - w.rect.y };
                return;
            }
            if y < w.rect.y + TITLE_H && right {
                let maxed = w.restore.is_some();
                let items = alloc::vec![
                    MenuItem::new(if maxed { "Restore" } else { "Maximize" }, Action::Win(id, WinCmd::ToggleMax)).icon(Icon::Monitor).hint("Win+Up"),
                    MenuItem::new("Minimize", Action::Win(id, WinCmd::Minimize)).hint("Win+Down"),
                    MenuItem::new("Snap left", Action::Win(id, WinCmd::SnapLeft)).hint("Win+Left"),
                    MenuItem::new("Snap right", Action::Win(id, WinCmd::SnapRight)).hint("Win+Right"),
                    MenuItem::sep(),
                    MenuItem::new("Close", Action::Win(id, WinCmd::Close)).hint("Alt+F4"),
                ];
                self.open_menu(items);
                return;
            }
            if !right && x >= w.rect.right() - 14 && y >= w.rect.bottom() - 14 && w.restore.is_none() {
                self.drag = Drag::Resize { id, start: w.rect, mx: x, my: y };
                return;
            }
            let r = self.windows[i].content();
            let _g = crate::perf::enter(id);
            self.windows[i].app.mouse(Mouse::Down { x, y, right, double }, r, &mut self.sys);
            drop(_g);
            if !right {
                self.drag = Drag::App { id };
            }
            return;
        }

        // 6. Desktop icons.
        self.desk_focus = true;
        match hit {
            Some((tag, _)) if (T_DESK..T_TOAST).contains(&tag) => {
                let i = (tag - T_DESK) as usize;
                self.desk_sel = Some(i);
                if right {
                    let items = self.desk_item_menu(i);
                    self.open_menu(items);
                } else if double || settings::on("single_click") {
                    self.open_desktop_item(i);
                }
            }
            _ => {
                self.desk_sel = None;
                if right {
                    let items = self.desktop_menu();
                    self.open_menu(items);
                }
            }
        }
    }

    fn on_up(&mut self) {
        let (x, y) = (self.mx, self.my);
        match core::mem::replace(&mut self.drag, Drag::None) {
            Drag::Move { id, .. } => {
                if let (Some(s), Some(i)) = (self.snap.take(), self.index_of(id)) {
                    let w = &mut self.windows[i];
                    let prev = Rect::new(w.rect.x, w.rect.y.max(0), w.rect.w, w.rect.h);
                    w.restore = Some(prev);
                    w.rect = s;
                }
                self.dirty = true;
            }
            Drag::App { id } => {
                if let Some(i) = self.index_of(id) {
                    let r = self.windows[i].content();
                    self.windows[i].app.mouse(Mouse::Up { x, y }, r, &mut self.sys);
                    self.dirty = true;
                }
            }
            _ => self.dirty = true,
        }
    }

    /// Print Screen: the whole screen as a PNG or JPEG in Pictures > Screenshots.
    fn screenshot(&mut self) {
        let (w, h) = (self.back.w as u32, self.back.h as u32);
        let px: Vec<u32> = self.back.buf.iter().map(|p| p | 0xFF00_0000).collect();
        let img = crate::formats::image::Image { w, h, px };
        let jpeg = settings::get("screenshot_format") == 1;
        let data = if jpeg { crate::formats::jpegenc::encode(&img, 90) } else { crate::formats::image::encode_png(&img) };
        let t = crate::drivers::rtc::now(crate::tz::display_offset());
        let dir = "/home/ghost/Pictures/Screenshots";
        let _ = self.sys.vfs.mkdir_all(dir);
        let path = format!("{dir}/Screenshot {:04}-{:02}-{:02} {:02}{:02}{:02}.{}", t.year, t.month, t.day, t.hour, t.minute, t.second, if jpeg { "jpg" } else { "png" });
        match self.sys.vfs.write(&path, &data) {
            Ok(()) => self.sys.notify("Screenshot saved", &format!("Pictures > Screenshots > {}", crate::fs::file_name(&path)), Level::Success),
            Err(e) => self.sys.notify("Couldn't save the screenshot", &e.msg(), Level::Warning),
        }
        self.process_actions();
    }

    /// Screen brightness (5..=100), saved.
    fn set_brightness(&mut self, v: i32) {
        let v = v.clamp(5, 100);
        settings::set("display_brightness", v);
        crate::acpi::set_brightness(v);
        save_settings(&mut self.sys);
        self.dirty = true;
    }

    /// Lid closed, power button...: lock, then blank the screen and dim the backlight.
    fn screen_off(&mut self) {
        if self.screen_off {
            return;
        }
        if settings::on("lock_on_wake") {
            self.lock_if_protected();
        }
        self.screen_off = true;
        self.screen_off_at = crate::time::uptime_ms();
        self.screen_off_mods = crate::input::modifier_changes();
        self.home = false;
        self.flyout = Flyout::None;
        if crate::acpi::brightness_control() {
            crate::acpi::set_brightness(5);
        }
        crate::klog!("power: screen off");
        self.dirty = true;
    }

    fn screen_on(&mut self) {
        if !self.screen_off {
            return;
        }
        self.screen_off = false;
        if crate::acpi::brightness_control() {
            crate::acpi::set_brightness(settings::get("display_brightness"));
        }
        crate::klog!("power: screen on");
        self.dirty = true;
    }

    fn power_event(&mut self, e: crate::acpi::PowerEvent) {
        use crate::acpi::PowerEvent as P;
        match e {
            P::PowerButton => {
                if self.screen_off {
                    return self.screen_on();
                }
                match settings::get("power_button") {
                    0 => self.sys.actions.push(Action::Prompt {
                        title: "Power".into(),
                        body: "What do you want the computer to do?".into(),
                        buttons: alloc::vec![
                            ("Shut down".into(), Action::Shutdown),
                            ("Restart".into(), Action::Reboot),
                            ("Turn off the screen".into(), Action::ScreenOff),
                            ("Cancel".into(), Action::Nothing),
                        ],
                    }),
                    1 => self.sys.actions.push(Action::Shutdown),
                    2 => self.screen_off(),
                    _ => {}
                }
            }
            P::SleepButton => self.screen_off(),
            P::LidClosed => match settings::get("lid_action") {
                0 => self.screen_off(),
                2 => self.sys.actions.push(Action::Shutdown),
                _ => {}
            },
            P::LidOpened => self.screen_on(),
            P::BrightnessUp => self.set_brightness(settings::get("display_brightness") + 10),
            P::BrightnessDown => self.set_brightness(settings::get("display_brightness") - 10),
        }
        self.process_actions();
    }

    /// Set the master volume (0..=100), unmute, and tick so the new level can be heard.
    fn set_volume(&mut self, v: i32) {
        let v = v.clamp(0, 100);
        settings::set("sound_volume", v);
        settings::set("sound_mute", 0);
        save_settings(&mut self.sys);
        crate::audio::sounds::play(crate::audio::sounds::Sys::Volume);
        self.dirty = true;
    }

    fn on_wheel(&mut self, lines: i32) {
        let (x, y) = (self.mx, self.my);
        // the wheel over the quick settings button (or its volume slider) changes the volume
        if crate::audio::device().is_some() && matches!(self.hits.at(x, y), Some((T_TRAY_NET | T_VOL_TRACK | T_VOL_MUTE, _))) {
            let v = settings::get("sound_volume") - lines.signum() * 2;
            self.set_volume(v);
            return;
        }
        if let Some(m) = &mut self.menu {
            if m.contains(x, y) {
                if m.wheel(x, y, lines) {
                    self.dirty = true;
                }
                return;
            }
        }
        if let Some(i) = self.window_at(x, y) {
            let r = self.windows[i].content();
            if self.windows[i].app.mouse(Mouse::Wheel { x, y, lines }, r, &mut self.sys) {
                self.dirty = true;
            }
        }
    }

    fn key(&mut self, k: KeyEvent) {
        self.dirty = true;
        if k.key == Key::F(3) {
            self.debug = !self.debug;
            return;
        }
        match k.key {
            Key::PrintScreen => return self.screenshot(),
            Key::VolumeUp => return self.set_volume(settings::get("sound_volume") + 4),
            Key::VolumeDown => return self.set_volume(settings::get("sound_volume") - 4),
            Key::Mute => {
                let m = !settings::on("sound_mute");
                settings::set("sound_mute", m as i32);
                save_settings(&mut self.sys);
                return;
            }
            _ => {}
        }
        if let Some(m) = &mut self.menu {
            match m.key(k.key) {
                menu::Outcome::Stay => {}
                menu::Outcome::Close => self.menu = None,
                menu::Outcome::Chosen(a) => {
                    self.menu = None;
                    self.sys.actions.push(a);
                }
            }
            return;
        }
        if let Some(m) = &mut self.modal {
            if m.buttons.is_empty() {
                return;
            }
            if let Some(text) = &mut m.input {
                if !matches!(k.key, Key::Enter | Key::Escape) {
                    widgets::edit_line(text, k.key);
                    return;
                }
            }
            match k.key {
                Key::Enter => {
                    let mut m = self.modal.take().unwrap();
                    if let (Some(text), Some(then)) = (m.input.take(), m.then.take()) {
                        self.finish_ask(then, &text);
                        return;
                    }
                    let a = core::mem::replace(&mut m.buttons[0].1, Action::Nothing);
                    self.sys.actions.push(a);
                }
                Key::Escape => {
                    let n = m.buttons.len();
                    let a = core::mem::replace(&mut m.buttons[n - 1].1, Action::Nothing);
                    self.modal = None;
                    self.sys.actions.push(a);
                }
                _ => {}
            }
            return;
        }
        // Super: tapped alone opens Home; held with another key it's a shortcut.
        if k.key == Key::Super {
            self.super_pending = true;
            return;
        }
        if k.key == Key::SuperUp {
            if core::mem::take(&mut self.super_pending) && settings::on("kbd_super_home") {
                self.home = !self.home;
                self.query.clear();
                self.flyout = Flyout::None;
            }
            return;
        }
        if k.mods.sup {
            self.super_pending = false;
            let top = self.focused().map(|i| self.windows[i].id);
            match k.key {
                Key::Char('e') | Key::Char('E') | Key::Char('f') | Key::Char('F') => self.open(AppId::Explorer, None),
                Key::Char('i') | Key::Char('I') | Key::Char('s') | Key::Char('S') => self.open(AppId::Settings, None),
                Key::Char('d') | Key::Char('D') => self.run_action(Action::ShowDesktop),
                Key::Char('l') | Key::Char('L') => self.run_action(Action::Lock),
                Key::Char('r') | Key::Char('R') => self.open(AppId::Run, None),
                Key::Char('t') | Key::Char('T') => self.open(AppId::Terminal, None),
                Key::Char('x') | Key::Char('X') => {
                    let items = self.power_user_menu();
                    self.open_menu(items);
                    if let Some(m) = &mut self.menu {
                        m.select_first();
                    }
                }
                Key::Up => {
                    if let Some(i) = self.focused() {
                        if self.windows[i].restore.is_none() {
                            self.toggle_max(i);
                        }
                    }
                }
                Key::Down => {
                    if let Some(i) = self.focused() {
                        if self.windows[i].restore.is_some() {
                            self.toggle_max(i);
                        } else {
                            self.minimize_index(i);
                        }
                    }
                }
                Key::Left => {
                    if let Some(id) = top {
                        self.run_action(Action::Win(id, WinCmd::SnapLeft));
                    }
                }
                Key::Right => {
                    if let Some(id) = top {
                        self.run_action(Action::Win(id, WinCmd::SnapRight));
                    }
                }
                _ => {}
            }
            return;
        }
        match k.key {
            Key::Escape if self.home || self.flyout != Flyout::None => {
                self.home = false;
                self.flyout = Flyout::None;
                return;
            }
            Key::Tab if k.mods.alt && settings::on("multitask_alt_tab") => {
                if !self.windows.is_empty() {
                    let w = self.windows.remove(0);
                    self.windows.push(w);
                    let last = self.windows.len() - 1;
                    self.windows[last].minimized = false;
                }
                self.alt_tab_down = true;
                return;
            }
            Key::F(4) if k.mods.alt => {
                if let Some(i) = self.focused() {
                    self.close_index(i);
                }
                return;
            }
            Key::Escape if k.mods.ctrl && k.mods.shift => return self.open(AppId::TaskManager, None),
            Key::Char('t') | Key::Char('T') if k.mods.ctrl && k.mods.alt => return self.open(AppId::Terminal, None),
            _ => {}
        }
        if self.home {
            match k.key {
                Key::Enter => {
                    if let Some(r) = self.home_results().first().cloned() {
                        self.open_result(r);
                    }
                }
                key => {
                    if widgets::edit_line(&mut self.query, key) {
                        self.results = self.home_results();
                    }
                }
            }
            return;
        }
        if self.desk_focus || self.focused().is_none() {
            if self.desktop_key(k) {
                return;
            }
        }
        if let Some(i) = self.focused() {
            let id = self.windows[i].id;
            let _g = crate::perf::enter(id);
            self.windows[i].app.key(k, &mut self.sys);
        }
    }

    /// Keyboard on the desktop: arrows select icons, Enter opens, F2 renames, Delete deletes.
    fn desktop_key(&mut self, k: KeyEvent) -> bool {
        let n = self.desktop_items().len();
        if n == 0 {
            return false;
        }
        match k.key {
            Key::Down | Key::Right => self.desk_sel = Some(self.desk_sel.map(|s| (s + 1).min(n - 1)).unwrap_or(0)),
            Key::Up | Key::Left => self.desk_sel = Some(self.desk_sel.map(|s| s.saturating_sub(1)).unwrap_or(0)),
            Key::Enter => match self.desk_sel {
                Some(i) => self.open_desktop_item(i),
                None => return false,
            },
            Key::F(2) | Key::Delete => {
                let Some(i) = self.desk_sel else { return true };
                let items = self.desktop_items();
                match (&items[i].kind, k.key) {
                    (DeskKind::File(p), Key::F(2)) => self.ask_rename(p.clone()),
                    (DeskKind::File(p), _) => self.confirm_delete(p.clone()),
                    (DeskKind::Entry(e), Key::Delete) => self.run_action(Action::DesktopEntry(e.clone(), false)),
                    _ => {}
                }
            }
            Key::Char('v') | Key::Char('V') if k.mods.ctrl => fileops::paste(&mut self.sys, fileops::DESKTOP),
            Key::F(5) => self.desk_cache = None,
            _ => return false,
        }
        true
    }

    // ------------------------------------------------------------------ home menu

    fn home_click(&mut self, tag: u32) -> bool {
        match tag {
            T_HOME_PANEL => {}
            T_POWER => self.power_menu = !self.power_menu,
            T_POWER_OFF => self.power_request(true),
            T_POWER_RESTART => self.power_request(false),
            T_HOME_SETTINGS => self.open(AppId::Settings, None),
            T_HOME_FILES => self.open(AppId::Explorer, Some("/home/ghost".into())),
            T_POWER_LOCK => {
                self.home = false;
                self.power_menu = false;
                self.lock_if_protected();
                if self.lock.is_none() {
                    self.sys.notify("No password set", "Set one in Settings > Privacy to use the lock screen.", Level::Info);
                }
            }
            t if (T_HOME_APP..T_HOME_RECENT).contains(&t) => {
                if let Some(&id) = apps::ALL_APPS.get((t - T_HOME_APP) as usize) {
                    self.open(id, None);
                }
            }
            t if (T_HOME_RECENT..T_RESULT).contains(&t) => {
                if let Some(p) = self.sys.recent.get((t - T_HOME_RECENT) as usize).cloned() {
                    self.home = false;
                    self.sys.open_file(&p);
                }
            }
            t if (T_RESULT..T_DESK).contains(&t) => {
                if let Some(r) = self.results.get((t - T_RESULT) as usize).cloned() {
                    self.open_result(r);
                }
            }
            _ => return false,
        }
        true
    }

    fn open_result(&mut self, r: SearchResult) {
        self.home = false;
        match r {
            SearchResult::App(id) => self.open(id, None),
            SearchResult::File(p) => {
                if self.sys.vfs.is_dir(&p) {
                    self.open(AppId::Explorer, Some(p));
                } else {
                    self.sys.open_file(&p);
                }
            }
            SearchResult::Setting(key, _) => self.open(AppId::Settings, Some(format!("key:{key}"))),
        }
    }

    fn home_results(&self) -> Vec<SearchResult> {
        let q = self.query.to_lowercase();
        let mut out = Vec::new();
        if q.is_empty() {
            return out;
        }
        // best first: the name starts with the query, then a word in it does, then it contains
        // the query anywhere, then only a keyword matches
        let rank = |name: &str, keywords: &str| -> Option<u8> {
            let n = name.to_lowercase();
            if n.starts_with(&q) {
                Some(0)
            } else if n.split(|c: char| !c.is_alphanumeric()).any(|w| w.starts_with(&q)) {
                Some(1)
            } else if n.contains(&q) {
                Some(2)
            } else if keywords.split(' ').any(|k| k.starts_with(&q)) {
                Some(3)
            } else if keywords.contains(&q) {
                Some(4)
            } else {
                None
            }
        };
        let mut found: Vec<(u8, SearchResult)> = Vec::new();
        for &id in apps::ALL_APPS {
            // the short name on the Home grid ("Archives", "Disks") counts as a name too
            let r = [rank(id.name(), id.keywords()), rank(&short_name(id), "")].into_iter().flatten().min();
            if let Some(r) = r {
                found.push((r, SearchResult::App(id)));
            }
        }
        found.sort_by_key(|f| f.0);
        out.extend(found.into_iter().map(|f| f.1));
        let mut found: Vec<(u8, SearchResult)> = Vec::new();
        for d in settings::DEFS.iter().filter(|d| d.live || settings::on("dev_show_upcoming")) {
            if let Some(r) = rank(d.label, "") {
                found.push((r, SearchResult::Setting(d.key, d.label)));
            }
        }
        found.sort_by_key(|f| f.0);
        let room = 14usize.saturating_sub(out.len());
        out.extend(found.into_iter().take(room).map(|f| f.1));
        if settings::on("home_search_files") {
            let mut stack = alloc::vec![String::from("/home/ghost")];
            let mut found = 0;
            while let Some(dir) = stack.pop() {
                if let Ok(list) = self.sys.vfs.list(&dir) {
                    for e in list {
                        let p = crate::fs::join(&dir, &e.name);
                        if e.name.to_lowercase().contains(&q) && found < 8 {
                            out.push(SearchResult::File(p.clone()));
                            found += 1;
                        }
                        if e.is_dir {
                            stack.push(p);
                        }
                    }
                }
            }
        }
        out
    }

    // ------------------------------------------------------------------ desktop icons

    fn desktop_items(&mut self) -> Vec<DeskItem> {
        let key = (self.sys.vfs.version, settings::generation());
        if let Some((v, g, items)) = &self.desk_cache {
            if (*v, *g) == key {
                return items.clone();
            }
        }
        let mut v = Vec::new();
        if crate::bootmedia::media() == crate::bootmedia::Media::Installer {
            v.push(DeskItem { name: "Install GH.OS.T".into(), icon: Icon::Ghost, link: false, kind: DeskKind::Entry("installer".into()) });
        }
        for e in &self.sys.desktop_entries {
            let (name, icon) = match e.as_str() {
                "pc" => ("This PC".to_string(), Icon::Monitor),
                "home" => ("Home".to_string(), Icon::Home),
                other => match other.strip_prefix("app:").and_then(AppId::from_key) {
                    Some(id) => (id.name().to_string(), id.icon()),
                    None => continue,
                },
            };
            v.push(DeskItem { name, icon, link: false, kind: DeskKind::Entry(e.clone()) });
        }
        if let Ok(list) = self.sys.vfs.list(fileops::DESKTOP) {
            for e in list {
                if e.name.starts_with('.') && !settings::on("show_hidden") {
                    continue;
                }
                let p = format!("{}/{}", fileops::DESKTOP, e.name);
                let target = fileops::link_target(&self.sys, &p);
                let shown = target.clone().unwrap_or_else(|| p.clone());
                let cat = if self.sys.vfs.is_dir(&shown) {
                    crate::fs::magic::Category::Folder
                } else {
                    // Only the first bytes are needed to identify the file.
                    let d = self.sys.vfs.read(&shown).unwrap_or_default();
                    crate::fs::magic::identify_named(&shown, &d[..d.len().min(4096)]).category
                };
                let icon = if shown == "/" { Icon::Monitor } else { crate::apps::explorer::category_icon(cat, cat == crate::fs::magic::Category::Folder) };
                v.push(DeskItem { name: fileops::display_name(&e.name).to_string(), icon, link: target.is_some(), kind: DeskKind::File(p) });
            }
        }
        self.desk_cache = Some((key.0, key.1, v.clone()));
        v
    }

    fn open_desktop_item(&mut self, i: usize) {
        let items = self.desktop_items();
        let Some(item) = items.get(i).cloned() else { return };
        match item.kind {
            DeskKind::Entry(e) => match e.as_str() {
                "pc" => self.open(AppId::Explorer, Some("/".into())),
                "home" => self.open(AppId::Explorer, Some("/home/ghost".into())),
                "installer" => self.open(AppId::Installer, None),
                other => {
                    if let Some(id) = other.strip_prefix("app:").and_then(AppId::from_key) {
                        self.open(id, None);
                    }
                }
            },
            DeskKind::File(p) => self.run_action(Action::OpenPath(p)),
        }
    }

    // ------------------------------------------------------------------ periodic

    pub fn tick(&mut self) {
        let now = crate::time::uptime_ms();
        for e in crate::acpi::take_events() {
            self.power_event(e);
        }
        if self.screen_off {
            // a lone Shift or Ctrl wakes the screen too (modifiers send no input event)
            let m = crate::input::modifier_changes();
            if m != self.screen_off_mods {
                self.screen_off_mods = m;
                if now - self.screen_off_at > 600 {
                    self.screen_on();
                }
            }
        }
        let later: Vec<_> = LATER.lock().drain(..).collect();
        for (t, b, l) in later {
            self.sys.notify(&t, &b, l);
        }
        // work that waited for its "please wait" screen to be drawn
        if self.deferred.iter().any(|(f, _)| *f < self.frames) {
            let frames = self.frames;
            let (ready, wait): (Vec<_>, Vec<_>) = core::mem::take(&mut self.deferred).into_iter().partition(|(f, _)| *f < frames);
            self.deferred = wait;
            self.sys.actions.extend(ready.into_iter().map(|(_, a)| a));
            self.process_actions();
        }
        self.update_tick();
        crate::apps::transfers::step(&mut self.sys, 12);
        // things kept in a Recycle Bin for 30 days go for good: a minute after start, then hourly
        if now >= self.recycle_purge_at {
            self.recycle_purge_at = now + 3_600_000;
            let n = crate::apps::recycle::purge(&mut self.sys);
            if n > 0 {
                crate::klog!("recycle bin: {n} item(s) older than 30 days deleted");
            }
        }
        // Keep a copy of the system log on the boot drive (\GHOST\config\boot-log.txt, or
        // \GHOST\logs on an installation stick) so problems on real hardware can be read
        // afterwards from another computer.
        if now - self.log_saved_ms > 3000 && crate::syslog::total() != self.log_saved_total {
            self.log_saved_ms = now;
            self.log_saved_total = crate::syslog::total();
            let log = crate::syslog::text();
            let _ = self.sys.vfs.write("/system/config/boot-log.txt", log.as_bytes());
            crate::hwreport::installer_logs(&mut self.sys, "boot-log.txt", log.as_bytes());
        }
        // hardware report for the boot drive: once drivers have settled, then every minute
        if (self.hw_report_ms == 0 && now > 8000) || (self.hw_report_ms != 0 && now - self.hw_report_ms > 60_000) {
            self.hw_report_ms = now;
            crate::hwreport::save(&mut self.sys);
        }
        crate::tor::save_state(&mut self.sys.vfs);
        crate::web::store::save(&mut self.sys.vfs);
        let mut news = Vec::new();
        crate::web::downloads::step(&mut self.sys.vfs, &mut |t, b, good| news.push((String::from(t), String::from(b), if good { Level::Success } else { Level::Warning })));
        for (t, b, level) in news {
            self.sys.notify(&t, &b, level);
        }
        if let Some(text) = crate::wifi::take_known_text() {
            let _ = self.sys.vfs.write("/system/config/wifi.conf", text.as_bytes());
        }
        let wg = crate::wifi::status().generation;
        if wg != self.wifi_gen {
            self.wifi_gen = wg;
            if self.flyout == Flyout::Network {
                self.dirty = true;
            }
        }
        if crate::storage::volumes::is_dirty() {
            self.storage_changed(false);
        }
        self.finish_anims();
        if self.animating() {
            self.dirty = true;
        }
        if settings::generation() != self.settings_gen {
            self.settings_gen = settings::generation();
            self.update_wallpaper();
            self.share_wallpaper();
            self.dirty = true;
        }
        if now - self.last_tick >= 100 {
            self.last_tick = now;
            let c = self.clock_text();
            if c != self.clock {
                self.clock = c;
                self.dirty = true;
            }
            if now - self.time_sync_ms >= 1000 {
                self.time_sync_ms = now;
                crate::timesync::tick();
                self.rtc_check += 1;
                if self.rtc_check % 60 == 0 {
                    crate::drivers::rtc::resync();
                }
                let b = crate::acpi::battery().map(|b| (b.percent, b.charging, crate::acpi::ac_online()));
                if b != self.battery_seen {
                    self.battery_seen = b;
                    self.dirty = true;
                }
            }
            let dur = settings::get("notif_duration") as u64 * 1000;
            let before = self.toasts.len();
            self.toasts.retain(|t| !t.buttons.is_empty() || now - t.born < dur);
            if self.toasts.len() != before {
                self.dirty = true;
            }
            for w in &mut self.windows {
                let _g = crate::perf::enter(w.id);
                if w.app.tick(&mut self.sys) {
                    self.dirty = true;
                }
            }
            if self.debug {
                self.dirty = true;
            }
            if let (Some(t), since) = self.tip {
                if (T_TASK..T_HOME_APP).contains(&t) && now - since >= 600 && now - since < 700 {
                    let tb = self.h - self.taskbar_h();
                    self.mark(Some(Rect::new(0, tb - 46, self.w, 46)));
                }
            }
            let st = &mut self.stats;
            if now - st.events_mark.0 >= 1000 {
                st.events_per_s = (st.events - st.events_mark.1) * 1000 / (now - st.events_mark.0).max(1);
                st.events_mark = (now, st.events);
            }
            let before = self.windows.len();
            let closing: Vec<usize> = (0..self.windows.len()).rev().filter(|&i| self.windows[i].app.wants_close()).collect();
            for i in closing {
                self.close_index(i);
            }
            if self.windows.len() != before {
                self.dirty = true;
            }
            self.process_actions();
        }
        if now - self.last_blink >= 530 {
            self.last_blink = now;
            self.sys.blink = !self.sys.blink;
            if settings::on("term_blink") || self.home {
                self.dirty = true;
            }
        }
        if now - self.last_sample >= 500 {
            self.last_sample = now;
            let (used, total) = crate::heap::stats();
            self.sys.mem_history.push_back(used as f32 / total.max(1) as f32);
            self.sys.frame_history.push_back(self.sys.frame_us as f32 / 1000.0);
            let (t, idle) = (crate::arch::rdtsc(), crate::interrupts::idle_tsc());
            let (dt, di) = (t - self.cpu_sample.0, idle - self.cpu_sample.1);
            self.cpu_sample = (t, idle);
            self.sys.cpu_history.push_back((1.0 - di as f32 / dt.max(1) as f32).clamp(0.0, 1.0) * 100.0);
            for h in [&mut self.sys.mem_history, &mut self.sys.frame_history, &mut self.sys.cpu_history] {
                while h.len() > 120 {
                    h.pop_front();
                }
            }
        }
        if settings::get("refresh_policy") == 1 {
            self.dirty = true;
        }
    }

    fn clock_text(&self) -> String {
        let t = local_time();
        let (h, ampm) = if settings::on("tray_24h") {
            (t.hour, "")
        } else {
            (if t.hour % 12 == 0 { 12 } else { t.hour % 12 }, if t.hour < 12 { " AM" } else { " PM" })
        };
        if settings::on("tray_seconds") {
            format!("{h:02}:{:02}:{:02}{ampm}", t.minute, t.second)
        } else {
            format!("{h:02}:{:02}{ampm}", t.minute)
        }
    }

    // ------------------------------------------------------------------ rendering

    /// Request a redraw of just `r` (hover feedback and other small changes).
    fn mark(&mut self, r: Option<Rect>) {
        if let Some(r) = r {
            let r = r.inset(-3);
            self.partial = Some(match self.partial {
                Some(p) => p.union(&r),
                None => r,
            });
        }
    }

    /// Put the pointer at its new place right away, before the slower work of a frame (network,
    /// disk writes, recomposing what the movement changed): only its old and new squares are
    /// redrawn, from the last frame shown. `render` then draws whatever else changed.
    pub fn present_pointer(&mut self) {
        let host_pointer = crate::drivers::vmmouse::ACTIVE.load(core::sync::atomic::Ordering::Relaxed) && settings::on("vm_host_pointer");
        if host_pointer {
            return;
        }
        let crect = self.cursor.rect(self.mx, self.my);
        if self.cursor.shown == Some(crect) {
            return;
        }
        let bounds = self.back.bounds();
        self.cursor.stamp(&mut self.back, self.mx, self.my);
        if let Some(old) = self.cursor.shown {
            self.fb.present(&self.back, old.intersect(&bounds));
        }
        self.fb.present(&self.back, crect.intersect(&bounds));
        self.cursor.unstamp(&mut self.back);
        self.cursor.shown = Some(crect);
    }

    pub fn render(&mut self) {
        // In a VM with absolute pointing, the host can draw the pointer itself (zero lag).
        let host_pointer = crate::drivers::vmmouse::ACTIVE.load(core::sync::atomic::Ordering::Relaxed) && settings::on("vm_host_pointer");
        let crect = if host_pointer { None } else { Some(self.cursor.rect(self.mx, self.my)) };
        let pointer_moved = self.cursor.shown != crect;
        // Big partial areas aren't worth special-casing.
        if let Some(p) = self.partial {
            if p.w as i64 * p.h as i64 > (self.w as i64 * self.h as i64) / 3 {
                self.dirty = true;
            }
        }
        self.frames += 1;
        if !self.dirty && self.partial.is_none() && !pointer_moved {
            return;
        }
        let t0 = crate::arch::rdtsc();
        let mut damage = Vec::new();
        if self.dirty || self.partial.is_some() {
            let region = if self.dirty { None } else { self.partial };
            self.region = region;
            self.compose();
            self.region = None;
            self.dirty = false;
            self.partial = None;
            let td = crate::arch::rdtsc();
            damage = crate::gfx::diff_bands_in(&self.back, &mut self.front, region.unwrap_or(self.back.bounds()));
            self.prof_mark(6, td);
            if region.is_some() {
                let us = crate::time::ticks_to_us(crate::arch::rdtsc() - t0);
                self.stats.partial = (self.stats.partial.0 + 1, self.stats.partial.1.max(us));
            }
        }
        let t1 = crate::arch::rdtsc();
        if pointer_moved {
            if let Some(old) = self.cursor.shown {
                damage.push(old);
            }
            if let Some(c) = crect {
                damage.push(c);
            }
        }
        if damage.is_empty() {
            return;
        }
        // Every update carries the pointer, so it is never missing from the screen.
        if crect.is_some() {
            self.cursor.stamp(&mut self.back, self.mx, self.my);
        }
        let mut px = 0u64;
        for d in &damage {
            let d = d.intersect(&self.back.bounds());
            px += (d.w * d.h).max(0) as u64;
            self.fb.present(&self.back, d);
        }
        self.cursor.unstamp(&mut self.back);
        self.cursor.shown = crect;
        let t2 = crate::arch::rdtsc();
        if !self.full_logged && px >= (self.w as u64) * (self.h as u64) {
            // how fast the screen memory takes writes (uncached screens take tens of ms)
            self.full_logged = true;
            crate::klog!("display: full-screen update took {} us", crate::time::ticks_to_us(t2 - t1));
        }
        if t1 != t0 || px > (crate::ui::cursor::SIZE * crate::ui::cursor::SIZE * 2) as u64 {
            let st = &mut self.stats;
            st.compose_us = crate::time::ticks_to_us(t1 - t0);
            st.present_us = crate::time::ticks_to_us(t2 - t1);
            st.damage_px = px;
            let now = crate::time::uptime_ms();
            st.frames.push_back(now);
            while st.frames.front().is_some_and(|&f| now - f > 1000) {
                st.frames.pop_front();
            }
            st.frame_times.push_back(crate::time::ticks_to_us(t2 - t0) as u32);
            while st.frame_times.len() > 240 {
                st.frame_times.pop_front();
            }
            self.sys.frame_us = crate::time::ticks_to_us(t2 - t0);
        }
    }

    fn compose(&mut self) {
        let th = Theme::current();
        self.hits.clear();
        let tc = crate::arch::rdtsc();
        let region = self.region;
        self.back.set_limit(region);
        if self.screen_off {
            let full = self.back.bounds();
            self.back.fill(full, 0x000000);
            self.back.set_limit(None);
            return;
        }
        if self.lock.is_some() {
            if self.lock_wall.is_none() {
                let mut c = Canvas::new(self.w, self.h);
                let accent = settings::ACCENTS[settings::get("accent") as usize % settings::ACCENTS.len()].1;
                wallpaper::render_plain_spectral(&mut c, accent);
                self.lock_wall = Some(c);
            }
            let lw = self.lock_wall.as_ref().unwrap();
            self.back.copy_rect_from(lw, region.unwrap_or(lw.bounds()));
        } else {
            self.lock_wall = None;
            self.back.copy_rect_from(&self.wall, region.unwrap_or(self.wall.bounds()));
        }
        self.prof_mark(0, tc);
        self.back.set_clip(self.back.bounds());
        if self.lock.is_some() {
            let name = self.account_name();
            let l = self.lock.as_ref().unwrap();
            l.draw(&mut self.back, &th, &name, self.sys.blink);
            self.draw_overlays(&th);
            self.back.set_limit(None);
            return;
        }

        let tc = crate::arch::rdtsc();
        if settings::on("desktop_icons") {
            self.draw_desktop_icons(&th);
        }
        self.prof_mark(1, tc);
        let tc = crate::arch::rdtsc();

        self.sys.windows = self.windows.iter().map(|w| (w.id, w.app.title(), w.app.id(), w.minimized)).collect();
        let focused = self.focused();
        for i in 0..self.windows.len() {
            if self.windows[i].anim.is_some() {
                self.draw_window_animated(i, Some(i) == focused, &th);
                continue;
            }
            if self.windows[i].minimized {
                continue;
            }
            self.draw_window(i, Some(i) == focused, &th);
        }
        if let Some(s) = self.snap {
            let r = s.inset(8);
            self.back.round_rect(r, th.radius, th.accent, 40);
            self.back.round_stroke(r, th.radius, th.accent, 200);
        }
        self.prof_mark(2, tc);
        let tc = crate::arch::rdtsc();
        self.draw_taskbar(&th);
        self.prof_mark(3, tc);
        let tc = crate::arch::rdtsc();
        let now = crate::time::uptime_ms();
        if self.home && !self.prev_home {
            self.home_t = now;
        }
        if self.flyout != self.prev_flyout && self.flyout != Flyout::None {
            self.flyout_t = now;
        }
        self.prev_home = self.home;
        self.prev_flyout = self.flyout;
        if self.home {
            let r = self.home_rect().inset(-18);
            let t = self.home_t;
            self.fade_layer(r, t, 14, |me| me.draw_home(&th));
        }
        let fr = Rect::new(self.w - 420, 0, 420, self.h - self.taskbar_h());
        let ft = self.flyout_t;
        match self.flyout {
            Flyout::Network => self.fade_layer(fr, ft, 14, |me| me.draw_network_flyout(&th)),
            Flyout::Calendar => self.fade_layer(fr, ft, 14, |me| me.draw_center(&th)),
            Flyout::None => {}
        }
        // Banners wait while the Home menu or a flyout (notification center, network) is open.
        if self.flyout == Flyout::None && !self.home {
            self.draw_toasts(&th);
        }
        self.draw_tooltip(&th);
        if self.modal.is_some() {
            self.draw_modal(&th);
        }
        if self.menu.is_some() {
            let (w, h, t) = (self.w, self.h, self.menu_t);
            // menus stay above the taskbar
            let usable = h - self.taskbar_h();
            self.fade_layer(Rect::new(0, 0, w, h), t, -8, |me| {
                if let Some(m) = &mut me.menu {
                    m.draw(&mut me.back, &th, Rect::new(0, 0, w, usable));
                }
            });
        }
        self.prof_mark(4, tc);
        let tc = crate::arch::rdtsc();
        self.draw_overlays(&th);
        if self.debug {
            self.draw_debug(&th);
        }
        self.prof_mark(5, tc);
        self.back.set_limit(None);
    }

    fn prof_mark(&mut self, i: usize, start: u64) {
        let us = crate::time::ticks_to_us(crate::arch::rdtsc() - start);
        self.stats.prof[i] = self.stats.prof[i].max(us);
    }

    /// Per-stage compose maxima since the last call: wallpaper, icons, windows, taskbar, popups, overlays (+ diff).
    pub fn take_profile(&mut self) -> [u64; 7] {
        core::mem::take(&mut self.stats.prof)
    }

    pub fn take_partial(&mut self) -> (u64, u64) {
        core::mem::take(&mut self.stats.partial)
    }

    fn draw_tooltip(&mut self, th: &Theme) {
        let (Some(t), since) = self.tip else { return };
        if !(T_TASK..T_HOME_APP).contains(&t) || crate::time::uptime_ms() - since < 600 || self.menu.is_some() || self.home {
            return;
        }
        let apps = self.taskbar_apps();
        let Some(&id) = apps.get((t - T_TASK) as usize) else { return };
        let n = self.windows.iter().filter(|w| w.app.id() == id).count();
        let label = if n > 1 { format!("{} - {n} windows", id.name()) } else { id.name().to_string() };
        let tw = font::width(&label, Style::Body) + 20;
        let x = (self.mx - tw / 2).clamp(4, self.w - tw - 4);
        let r = Rect::new(x, self.h - self.taskbar_h() - 40, tw, 30);
        self.back.round_rect(r, 6, th.surface2, 245);
        self.back.round_stroke(r, 6, th.border, 255);
        font::draw(&mut self.back, r.x + 10, r.y + 7, &label, th.text, Style::Body);
    }

    fn draw_desktop_icons(&mut self, th: &Theme) {
        let size = [64, 84, 108][settings::get("desktop_icon_size") as usize % 3];
        let items = self.desktop_items();
        let rows = ((self.h - self.taskbar_h() - 16) / (size + 12)).max(1);
        for (i, DeskItem { name, icon, link, .. }) in items.iter().enumerate() {
            let col = i as i32 / rows;
            let row = i as i32 % rows;
            let cell = Rect::new(12 + col * (size + 16), 12 + row * (size + 12), size + 8, size + 4);
            let tag = T_DESK + i as u32;
            self.hits.add(cell, tag);
            let sel = self.desk_sel == Some(i);
            if sel || self.hover == Some(tag) {
                self.back.round_rect(cell, 6, th.accent, if sel { 60 } else { 30 });
            }
            let isz = size * 9 / 20;
            let ir = Rect::new(cell.x + (cell.w - isz) / 2, cell.y + 8, isz, isz);
            icons::draw(&mut self.back, *icon, ir, th.accent);
            if *link {
                // shortcut badge
                let b = Rect::new(ir.x - 2, ir.bottom() - 12, 14, 14);
                self.back.round_rect(b, 3, th.surface, 255);
                let (bx, by) = (b.x as f32, b.y as f32);
                self.back.line(bx + 4.0, by + 10.0, bx + 10.0, by + 4.0, 1.4, th.text);
                self.back.line(bx + 6.0, by + 4.0, bx + 10.0, by + 4.0, 1.4, th.text);
                self.back.line(bx + 10.0, by + 4.0, bx + 10.0, by + 8.0, 1.4, th.text);
            }
            let ty = cell.y + 14 + isz;
            let max = cell.w - 4;
            let shown_w = font::width(name, Style::Body).min(max);
            // Text shadow for readability over any wallpaper.
            font::draw_fit(&mut self.back, cell.x + (cell.w - shown_w) / 2 + 1, ty + 1, name, 0x000000, Style::Body, max);
            font::draw_fit(&mut self.back, cell.x + (cell.w - shown_w) / 2, ty, name, th.text, Style::Body, max);
        }
    }

    fn draw_window(&mut self, i: usize, focused: bool, th: &Theme) {
        let r = self.windows[i].rect;
        let maximized = self.windows[i].restore.is_some();
        let rad = if maximized { 0 } else { th.radius };
        let cv = &mut self.back;
        let fx = !self.anim_draw;
        if th.shadows && !maximized && fx {
            cv.shadow(r, rad, if focused { 220 } else { 120 });
        }
        if focused && th.glow && !maximized && fx {
            for k in 1..=4i32 {
                cv.round_stroke(r.inset(-k), rad + k, th.accent, (60 / k) as u32);
            }
        }
        cv.round_rect(r, rad, th.surface, 255);
        // Title bar
        let tb = Rect::new(r.x, r.y, r.w, TITLE_H);
        cv.round_rect(tb, rad, if focused { th.surface2 } else { th.surface }, 255);
        cv.fill(Rect::new(r.x, r.y + TITLE_H - rad.max(1), r.w, rad.max(1)), if focused { th.surface2 } else { th.surface });
        cv.hline(r.x, r.y + TITLE_H - 1, r.w, th.border);
        let app_id = self.windows[i].app.id();
        icons::draw(cv, app_id.icon(), Rect::new(r.x + 12, r.y + 10, 18, 18), if focused { th.accent } else { th.dim });
        let title = self.windows[i].app.title();
        font::draw_fit(cv, r.x + 40, r.y + 11, &title, if focused { th.text } else { th.dim }, Style::Bold, r.w - 190);
        // Caption buttons
        let w = &self.windows[i];
        let (bc, bm, bn) = (w.btn_close(), w.btn_max(), w.btn_min());
        let hov = |b: Rect| b.contains(self.mx, self.my);
        if hov(bc) {
            cv.fill_round_tr(bc.intersect(&r), rad, th.bad);
        } else if hov(bm) {
            cv.fill(bm, th.hover);
        } else if hov(bn) {
            cv.fill(bn, th.hover);
        }
        let fg = if focused { th.text } else { th.dim };
        let (cx, cy) = ((bc.x + 23) as f32, (bc.y + 19) as f32);
        cv.line(cx - 5.0, cy - 5.0, cx + 5.0, cy + 5.0, 1.3, fg);
        cv.line(cx + 5.0, cy - 5.0, cx - 5.0, cy + 5.0, 1.3, fg);
        let (mx, my) = (bm.x + 18, bm.y + 14);
        if maximized {
            cv.round_stroke(Rect::new(mx + 2, my - 2, 9, 9), 2, fg, 255);
            cv.round_stroke(Rect::new(mx, my, 9, 9), 2, fg, 255);
        } else {
            cv.round_stroke(Rect::new(mx, my, 10, 10), 2, fg, 255);
        }
        cv.hline(bn.x + 18, bn.y + 19, 11, fg);
        // Content
        let content = w.content();
        let old = cv.set_clip(content);
        let _g = crate::perf::enter(self.windows[i].id);
        self.windows[i].app.draw(&mut self.back, content, th, &mut self.sys);
        drop(_g);
        self.back.set_clip(old);
        let cv = &mut self.back;
        // Border
        let bc = if focused { blend(th.border, th.accent, 90) } else { th.border };
        cv.round_stroke(r, rad, bc, 255);
        if focused && settings::on("focus_ring") {
            cv.round_stroke(r.inset(-1), rad + 1, th.accent, 255);
            cv.round_stroke(r.inset(-2), rad + 2, th.accent, 255);
        }
        if !maximized {
            // resize grip
            for k in 0..3 {
                let o = 4 + k * 4;
                cv.line((r.right() - o) as f32, (r.bottom() - 3) as f32, (r.right() - 3) as f32, (r.bottom() - o) as f32, 1.0, th.faint);
            }
        }
    }

    fn draw_taskbar(&mut self, th: &Theme) {
        let tbh = self.taskbar_h();
        let bar = Rect::new(0, self.h - tbh, self.w, tbh);
        let cv = &mut self.back;
        cv.fill_a(bar, th.surface, th.alpha);
        cv.hline(0, bar.y, self.w, th.border);
        if th.glow {
            cv.fill_a(Rect::new(0, bar.y, self.w, 1), th.accent, 40);
        }
        let apps = self.taskbar_apps();
        let item = tbh - 6;
        let labels = settings::on("taskbar_labels");
        let item_w = |id: AppId| if labels { item + 8 + font::width(&short_name(id), Style::Body).min(110) } else { item };
        let total: i32 = item + 6 + apps.iter().map(|&a| item_w(a) + 4).sum::<i32>();
        let mut x = if settings::get("taskbar_align") == 0 { (self.w - total) / 2 } else { 8 };
        let y = bar.y + 3;
        // Home button
        let hr = Rect::new(x, y, item, item);
        self.hits.add(hr, T_HOME);
        if self.home || self.hover == Some(T_HOME) {
            self.back.round_rect(hr, 6, th.hover, 255);
        }
        icons::draw(&mut self.back, Icon::Ghost, hr.inset(item / 5), th.accent);
        x += item + 6;
        let focused_app = self.focused().map(|i| self.windows[i].app.id());
        for (k, &id) in apps.iter().enumerate() {
            let w = item_w(id);
            let r = Rect::new(x, y, w, item);
            let tag = T_TASK + k as u32;
            self.hits.add(r, tag);
            let running = self.windows.iter().any(|w| w.app.id() == id);
            let active = focused_app == Some(id);
            if active || self.hover == Some(tag) {
                self.back.round_rect(r, 6, if active { th.hover } else { blend(th.surface, th.hover, 160) }, 255);
            }
            let ir = Rect::new(r.x, r.y, item, item).inset(item / 4);
            icons::draw(&mut self.back, id.icon(), ir, if running { th.text } else { th.dim });
            if labels {
                font::draw_fit(&mut self.back, r.x + item, widgets::text_y(r, Style::Body), &short_name(id), th.text, Style::Body, 110);
            }
            if running {
                let iw = if active { 16 } else { 6 };
                self.back.round_rect(Rect::new(r.x + item / 2 - iw / 2, r.bottom() - 3, iw, 3), 1, if active { th.accent } else { th.dim }, 255);
            }
            x += w + 4;
        }
        // Tray (right side)
        let mut rx = self.w - 10;
        if settings::on("tray_clock") {
            let t = local_time();
            let date = format_date(&t);
            let cw = font::width(&self.clock, Style::Body).max(font::width(&date, Style::Body)) + 20;
            rx -= cw;
            let r = Rect::new(rx, y, cw, item);
            self.hits.add(r, T_TRAY_CLOCK);
            if self.hover == Some(T_TRAY_CLOCK) || self.flyout == Flyout::Calendar {
                self.back.round_rect(r, 6, th.hover, 255);
            }
            if settings::on("tray_date") && tbh >= 44 {
                font::draw_center(&mut self.back, r.x, r.w, r.y + item / 2 - 17, &self.clock, th.text, Style::Body);
                font::draw_center(&mut self.back, r.x, r.w, r.y + item / 2 + 1, &date, th.dim, Style::Body);
            } else {
                font::draw_center(&mut self.back, r.x, r.w, widgets::text_y(r, Style::Body), &self.clock, th.text, Style::Body);
            }
            if self.unread > 0 {
                let label = if self.unread > 9 { String::from("9+") } else { format!("{}", self.unread) };
                let bw = font::width(&label, Style::Small) + 10;
                let b = Rect::new(r.right() - bw + 2, r.y - 2, bw.max(18), 18);
                self.back.round_rect(b, 9, th.accent, 255);
                font::draw_center(&mut self.back, b.x, b.w, b.y + 1, &label, th.on_accent, Style::Small);
            }
            rx -= 4;
        }
        let tray_icon = |me: &mut Self, rx: &mut i32, tag: u32, icon: Icon, color: u32| {
            *rx -= item;
            let r = Rect::new(*rx, y, item, item);
            me.hits.add(r, tag);
            if me.hover == Some(tag) {
                me.back.round_rect(r, 6, th.hover, 255);
            }
            icons::draw(&mut me.back, icon, r.inset(item / 4 + 1), color);
            *rx -= 2;
        };
        // Quick settings: network and battery share one button, like Windows 11
        let battery = crate::acpi::battery();
        if settings::on("tray_network") || battery.is_some() {
            let ns = crate::net::status();
            let net_color = if ns.online() { th.text } else { th.faint };
            let net_icon = if ns.wireless || (!ns.online() && crate::wifi::status().adapter.is_some()) { Icon::Wifi } else { Icon::Network };
            let cell = item * 3 / 4;
            let sound = crate::audio::device().is_some();
            let n = settings::on("tray_network") as i32 + sound as i32 + battery.is_some() as i32;
            let w = cell * n + 12;
            rx -= w;
            let r = Rect::new(rx, y, w, item);
            self.hits.add(r, T_TRAY_NET);
            if self.hover == Some(T_TRAY_NET) || self.flyout == Flyout::Network {
                self.back.round_rect(r, 6, th.hover, 255);
            }
            let mut cx = r.x + 6;
            let isz = item / 2;
            if settings::on("tray_network") {
                icons::draw(&mut self.back, net_icon, Rect::new(cx + (cell - isz) / 2, y + (item - isz) / 2, isz, isz), net_color);
                cx += cell;
            }
            if sound {
                let muted = settings::on("sound_mute") || settings::get("sound_volume") == 0;
                icons::draw(&mut self.back, if muted { Icon::Mute } else { Icon::Speaker }, Rect::new(cx + (cell - isz) / 2, y + (item - isz) / 2, isz, isz), th.text);
                cx += cell;
            }
            if let Some(b) = battery {
                battery_glyph(&mut self.back, Rect::new(cx + (cell - isz) / 2, y + (item - isz) / 2, isz, isz), b.percent, b.charging || crate::acpi::ac_online() == Some(true), th);
            }
            rx -= 2;
        }
        if settings::on("tray_watchdog") {
            let c = if settings::on("wd_enabled") { th.ok } else { th.bad };
            tray_icon(self, &mut rx, T_TRAY_WD, Icon::Shield, c);
        }
        if settings::on("tray_memory") {
            let (used, total) = crate::heap::stats();
            let s = format!("RAM {}%", used * 100 / total.max(1));
            let w = font::width(&s, Style::Body) + 16;
            rx -= w;
            let r = Rect::new(rx, y, w, item);
            self.hits.add(r, T_TRAY_MEM);
            font::draw(&mut self.back, r.x + 8, widgets::text_y(r, Style::Body), &s, th.dim, Style::Body);
        }
    }

    fn home_rect(&self) -> Rect {
        let (w, h) = (660, 620.min(self.h - self.taskbar_h() - 24));
        let x = if settings::get("taskbar_align") == 0 { (self.w - w) / 2 } else { 8 };
        Rect::new(x, self.h - self.taskbar_h() - h - 10, w, h)
    }

    fn draw_home(&mut self, th: &Theme) {
        let r = self.home_rect();
        // The Home (start) menu is always fully solid, whatever the transparency setting.
        let solid = Theme { alpha: 255, ..*th };
        let th = &solid;
        widgets::panel(&mut self.back, th, r);
        self.hits.add(r, T_HOME_PANEL);
        let blink = self.sys.blink;
        let sr = Rect::new(r.x + 24, r.y + 22, r.w - 48, 40);
        widgets::text_field(&mut self.back, th, sr, &self.query, "Type to search apps, settings and files", true, blink);
        icons::draw(&mut self.back, Icon::Search, Rect::new(sr.right() - 32, sr.y + 10, 20, 20), th.dim);

        let mut y = r.y + 84;
        if self.query.is_empty() {
            font::draw(&mut self.back, r.x + 28, y, "Apps", th.text, Style::Bold);
            y += 30;
            let cols = 6;
            let cw = (r.w - 48) / cols;
            for (i, &id) in apps::ALL_APPS.iter().enumerate() {
                let cell = Rect::new(r.x + 24 + (i as i32 % cols) * cw, y + (i as i32 / cols) * 96, cw, 90);
                let tag = T_HOME_APP + i as u32;
                self.hits.add(cell, tag);
                if self.hover == Some(tag) {
                    self.back.round_rect(cell, 8, th.hover, 255);
                }
                icons::draw(&mut self.back, id.icon(), Rect::new(cell.x + (cw - 36) / 2, cell.y + 12, 36, 36), th.accent);
                let name = short_name(id);
                font::draw_center(&mut self.back, cell.x, cell.w, cell.y + 58, &name, th.text, Style::Body);
            }
            y += ((apps::ALL_APPS.len() as i32 + cols - 1) / cols) * 96 + 16;
            if settings::on("home_recent") {
                font::draw(&mut self.back, r.x + 28, y, "Recent", th.text, Style::Bold);
                y += 30;
                if self.sys.recent.is_empty() {
                    font::draw(&mut self.back, r.x + 28, y + 4, "Files you open will show up here.", th.dim, Style::Body);
                }
                let colw = (r.w - 48) / 2;
                let max_rows = ((r.bottom() - 80 - y) / 52).max(0) as usize;
                for (i, p) in self.sys.recent.iter().take(max_rows * 2).enumerate() {
                    let cell = Rect::new(r.x + 24 + (i as i32 % 2) * colw, y + (i as i32 / 2) * 52, colw - 8, 46);
                    let tag = T_HOME_RECENT + i as u32;
                    self.hits.add(cell, tag);
                    if self.hover == Some(tag) {
                        self.back.round_rect(cell, 6, th.hover, 255);
                    }
                    icons::draw(&mut self.back, Icon::File, Rect::new(cell.x + 8, cell.y + 9, 28, 28), th.dim);
                    font::draw_fit(&mut self.back, cell.x + 44, cell.y + 6, crate::fs::file_name(p), th.text, Style::Body, cell.w - 50);
                    font::draw_fit(&mut self.back, cell.x + 44, cell.y + 25, &crate::fs::parent(p), th.faint, Style::Body, cell.w - 50);
                }
            }
        } else {
            let results = self.results.clone();
            font::draw(&mut self.back, r.x + 28, y, if results.is_empty() { "No results" } else { "Best matches" }, th.text, Style::Bold);
            y += 30;
            let max_rows = ((r.bottom() - 80 - y) / 44).max(0) as usize;
            for (i, res) in results.iter().take(max_rows).enumerate() {
                let row = Rect::new(r.x + 24, y + i as i32 * 44, r.w - 48, 40);
                let tag = T_RESULT + i as u32;
                self.hits.add(row, tag);
                if self.hover == Some(tag) || i == 0 {
                    self.back.round_rect(row, 6, th.hover, if i == 0 && self.hover != Some(tag) { 160 } else { 255 });
                }
                let (icon, label, kind) = match res {
                    SearchResult::App(id) => (id.icon(), id.name().to_string(), "App"),
                    SearchResult::File(p) => (Icon::File, p.clone(), "File"),
                    SearchResult::Setting(_, l) => (Icon::Gear, l.to_string(), "Setting"),
                };
                icons::draw(&mut self.back, icon, Rect::new(row.x + 10, row.y + 8, 24, 24), th.accent);
                font::draw_fit(&mut self.back, row.x + 46, widgets::text_y(row, Style::Body), &label, th.text, Style::Body, row.w - 140);
                font::draw(&mut self.back, row.right() - 80, widgets::text_y(row, Style::Body), kind, th.faint, Style::Body);
            }
        }
        // Footer: user + quick buttons + power
        let fy = r.bottom() - 64;
        self.back.hline(r.x + 1, fy, r.w - 2, th.border);
        self.back.circle((r.x + 46) as f32, (fy + 32) as f32, 18.0, th.accent_soft(), 255);
        icons::draw(&mut self.back, Icon::Ghost, Rect::new(r.x + 34, fy + 20, 24, 24), th.accent);
        let name = self.account_name();
        font::draw_fit(&mut self.back, r.x + 74, fy + 15, &name, th.text, Style::Bold, r.w - 74 - 160);
        font::draw(&mut self.back, r.x + 74, fy + 35, "Local account", th.dim, Style::Body);
        let mut bx = r.right() - 60;
        for (tag, icon) in [(T_POWER, Icon::Power), (T_HOME_SETTINGS, Icon::Gear), (T_HOME_FILES, Icon::Folder)] {
            let b = Rect::new(bx, fy + 12, 40, 40);
            self.hits.add(b, tag);
            widgets::icon_button(&mut self.back, th, b, icon, self.hover == Some(tag), tag == T_POWER && self.power_menu);
            bx -= 46;
        }
        if self.power_menu {
            let pm = Rect::new(r.right() - 200, fy - 142, 180, 138);
            widgets::panel(&mut self.back, th, pm);
            self.hits.add(pm, T_HOME_PANEL);
            for (k, (tag, icon, label)) in [(T_POWER_LOCK, Icon::Lock, "Lock"), (T_POWER_RESTART, Icon::Restart, "Restart"), (T_POWER_OFF, Icon::Power, "Shut down")].iter().enumerate() {
                let row = Rect::new(pm.x + 6, pm.y + 6 + k as i32 * 42, pm.w - 12, 40);
                self.hits.add(row, *tag);
                if self.hover == Some(*tag) {
                    self.back.round_rect(row, 6, th.hover, 255);
                }
                icons::draw(&mut self.back, *icon, Rect::new(row.x + 10, row.y + 10, 20, 20), th.text);
                font::draw(&mut self.back, row.x + 40, widgets::text_y(row, Style::Body), label, th.text, Style::Body);
            }
        }
    }

    fn flyout_rect(&self, w: i32, h: i32) -> Rect {
        Rect::new(self.w - w - 10, self.h - self.taskbar_h() - h - 10, w, h)
    }

    /// Click on a Wi-Fi network in the flyout: join it (asking for a password if needed), or
    /// offer Disconnect / Forget for the current or a saved one.
    fn wifi_row_click(&mut self, i: usize) {
        let nets = crate::wifi::networks();
        let Some(n) = nets.get(i).cloned() else { return };
        if n.connected || n.known {
            let mut items = alloc::vec![MenuItem::header(&n.ssid)];
            if n.connected {
                items.push(MenuItem::new("Disconnect", Action::WifiDisconnect).icon(Icon::Wifi));
            } else {
                items.push(MenuItem::new("Connect", Action::WifiConnect { ssid: n.ssid.clone(), password: String::new() }).icon(Icon::Wifi));
            }
            items.push(MenuItem::new("Forget this network", Action::WifiForget(n.ssid.clone())));
            self.open_menu(items);
            return;
        }
        match n.security {
            crate::wifi::ieee80211::Security::Open => crate::wifi::connect(&n.ssid, "", ""),
            crate::wifi::ieee80211::Security::Legacy => self.sys.notify("Can't join this network", &format!("\"{}\" uses outdated security (WEP or TKIP) that GH.OS.T doesn't support.", n.ssid), Level::Warning),
            sec => {
                self.flyout = Flyout::None;
                self.run_action(Action::Ask {
                    title: format!("Connect to {}", n.ssid),
                    body: format!("Enter the network password ({}).", sec.label()),
                    initial: String::new(),
                    ok: "Connect".into(),
                    then: AskThen::WifiPassword(n.ssid.clone()),
                });
            }
        }
    }

    fn signal_bars(&mut self, x: i32, y: i32, bars: u8, on: u32, off: u32) {
        for k in 0..4 {
            let h = 5 + k * 4;
            let r = Rect::new(x + k * 6, y + 18 - h, 4, h);
            self.back.round_rect(r, 1, if (k as u8) < bars { on } else { off }, 255);
        }
    }

    fn draw_network_flyout(&mut self, th: &Theme) {
        use crate::wifi::Phase;
        let adapters = crate::net::adapters();
        let wired: Vec<crate::net::Status> = adapters.iter().filter(|a| !a.wireless).cloned().collect();
        let ws = crate::wifi::status();
        let nets: Vec<crate::wifi::Network> = crate::wifi::networks().into_iter().take(8).collect();
        let unsupported: Vec<(String, String)> = if ws.adapter.is_none() { crate::drivers::wifi::adapters().into_iter().map(|a| (format!("{} ({:04X}:{:04X})", a.name, a.dev.vendor, a.dev.device), a.status())).collect() } else { Vec::new() };
        let wifi_rows = if ws.adapter.is_some() { nets.len().max(1) as i32 } else { 0 };
        let battery = crate::acpi::battery();
        let sound = crate::audio::device();
        let bright = crate::acpi::brightness_control();
        let h = 138 + if battery.is_some() { 84 } else { 0 } + if sound.is_some() { 84 } else { 0 } + if bright { 64 } else { 0 } + wired.len() as i32 * 64 + if ws.adapter.is_some() { 44 + wifi_rows * 48 } else { 0 } + unsupported.len() as i32 * 64 + if wired.is_empty() && ws.adapter.is_none() && unsupported.is_empty() { 30 } else { 0 };
        let r = self.flyout_rect(400, h);
        widgets::panel(&mut self.back, th, r);
        self.hits.add(r, T_FLYOUT);
        font::draw(&mut self.back, r.x + 20, r.y + 18, "Network", th.text, Style::Title);
        let online = crate::net::status();
        let (summary, color) = if online.online() {
            (format!("Connected via {}", if online.wireless { ws.ssid.clone().unwrap_or_else(|| "Wi-Fi".into()) } else { "Ethernet".into() }), th.ok)
        } else if matches!(ws.phase, Some(Phase::Authenticating | Phase::Associating | Phase::Handshake)) || (ws.phase == Some(Phase::Connected)) {
            (format!("Connecting to {}...", ws.ssid.clone().unwrap_or_default()), th.dim)
        } else if let Some(e) = &ws.error {
            (e.clone(), th.warn)
        } else {
            ("Not connected".to_string(), th.warn)
        };
        font::draw_fit(&mut self.back, r.x + 20, r.y + 50, &summary, color, Style::Body, r.w - 40);
        let mut y = r.y + 84;
        for a in &wired {
            let card = Rect::new(r.x + 12, y, r.w - 24, 56);
            let on = a.online();
            self.back.round_rect(card, 8, if on { th.accent_soft() } else { th.surface2 }, 255);
            icons::draw(&mut self.back, Icon::Network, Rect::new(card.x + 14, card.y + 14, 28, 28), if on { th.accent } else { th.dim });
            font::draw_fit(&mut self.back, card.x + 54, card.y + 9, &format!("Ethernet - {}", a.adapter.clone().unwrap_or_default()), th.text, Style::Body, card.w - 66);
            let detail = match (&a.ip, a.link) {
                (Some(ip), _) => format!("{ip}  -  via {}", a.gateway.as_deref().unwrap_or("-")),
                (None, true) => "Getting an address...".into(),
                (None, false) => "Cable unplugged".into(),
            };
            font::draw_fit(&mut self.back, card.x + 54, card.y + 30, &detail, th.faint, Style::Small, card.w - 66);
            y += 64;
        }
        if ws.adapter.is_some() {
            font::draw(&mut self.back, r.x + 20, y + 8, "Wi-Fi", th.text, Style::Bold);
            let sb = Rect::new(r.right() - 102, y + 2, 90, 30);
            self.hits.add(sb, T_WIFI_SCAN);
            let scanning = ws.phase == Some(Phase::Scanning);
            widgets::button(&mut self.back, th, sb, if scanning { "Scanning" } else { "Refresh" }, false, self.hover == Some(T_WIFI_SCAN));
            y += 44;
            if nets.is_empty() {
                font::draw(&mut self.back, r.x + 20, y + 12, if scanning { "Looking for networks..." } else { "No networks found." }, th.dim, Style::Body);
            }
            for (i, n) in nets.iter().enumerate() {
                let row = Rect::new(r.x + 12, y, r.w - 24, 44);
                let tag = T_WIFI_ROW + i as u32;
                self.hits.add(row, tag);
                let connecting = !n.connected && ws.ssid.as_deref() == Some(n.ssid.as_str()) && matches!(ws.phase, Some(Phase::Authenticating | Phase::Associating | Phase::Handshake));
                if n.connected {
                    self.back.round_rect(row, 8, th.accent_soft(), 255);
                } else if self.hover == Some(tag) {
                    self.back.round_rect(row, 8, th.hover, 255);
                }
                let on = if n.connected { th.accent } else { th.text };
                self.signal_bars(row.x + 12, row.y + 12, n.bars, on, th.border);
                font::draw_fit(&mut self.back, row.x + 48, row.y + 5, &n.ssid, th.text, if n.connected { Style::Bold } else { Style::Body }, row.w - 60);
                let band = if n.freq > 5000 { "5 GHz" } else { "2.4 GHz" };
                let state = if n.connected {
                    "Connected"
                } else if connecting {
                    "Connecting..."
                } else if n.known {
                    "Saved"
                } else {
                    ""
                };
                let sub = if state.is_empty() { format!("{}  -  {band}", n.security.label()) } else { format!("{state}  -  {}  -  {band}", n.security.label()) };
                font::draw_fit(&mut self.back, row.x + 48, row.y + 25, &sub, if n.connected { th.accent } else { th.faint }, Style::Small, row.w - 60);
                y += 48;
            }
        }
        for (name, state) in &unsupported {
            let card = Rect::new(r.x + 12, y, r.w - 24, 56);
            self.back.round_rect(card, 8, th.surface2, 255);
            icons::draw(&mut self.back, Icon::Wifi, Rect::new(card.x + 14, card.y + 14, 28, 28), th.dim);
            font::draw_fit(&mut self.back, card.x + 54, card.y + 9, name, th.text, Style::Body, card.w - 66);
            font::draw_fit(&mut self.back, card.x + 54, card.y + 30, state, th.faint, Style::Small, card.w - 66);
            y += 64;
        }
        if wired.is_empty() && ws.adapter.is_none() && unsupported.is_empty() {
            font::draw(&mut self.back, r.x + 20, y, "No network adapters were found.", th.dim, Style::Body);
        }
        let mut card_y = r.bottom() - 48;
        if bright {
            card_y -= 64;
            let card = Rect::new(r.x + 12, card_y, r.w - 24, 56);
            self.back.round_rect(card, 8, th.surface2, 255);
            icons::draw(&mut self.back, Icon::Monitor, Rect::new(card.x + 16, card.y + 16, 24, 24), th.text);
            let v = settings::get("display_brightness").clamp(5, 100);
            let track = Rect::new(card.x + 60, card.y + 22, card.w - 130, 12);
            self.hits.add(track.inset(-6), T_BRIGHT_TRACK);
            let bar = Rect::new(track.x, track.y + 4, track.w, 4);
            self.back.round_rect(bar, 2, th.hover, 255);
            let fill = bar.w * v / 100;
            self.back.round_rect(Rect::new(bar.x, bar.y, fill.max(4), bar.h), 2, th.accent, 255);
            self.back.circle((bar.x + fill) as f32, (bar.y + 2) as f32, 7.0, th.accent, 255);
            font::draw(&mut self.back, card.right() - 58, card.y + 18, &format!("{v}%"), th.text, Style::Body);
        }
        if let Some(dev) = &sound {
            card_y -= 80;
            let card = Rect::new(r.x + 12, card_y, r.w - 24, 70);
            self.back.round_rect(card, 8, th.surface2, 255);
            let muted = settings::on("sound_mute");
            let vol = settings::get("sound_volume").clamp(0, 100);
            let ib = Rect::new(card.x + 8, card.y + 8, 40, 40);
            self.hits.add(ib, T_VOL_MUTE);
            if self.hover == Some(T_VOL_MUTE) {
                self.back.round_rect(ib, 6, th.hover, 255);
            }
            icons::draw(&mut self.back, if muted || vol == 0 { Icon::Mute } else { Icon::Speaker }, ib.inset(8), if muted { th.dim } else { th.text });
            let track = Rect::new(card.x + 60, card.y + 22, card.w - 130, 12);
            self.hits.add(track.inset(-6), T_VOL_TRACK);
            let bar = Rect::new(track.x, track.y + 4, track.w, 4);
            self.back.round_rect(bar, 2, th.hover, 255);
            let fill = bar.w * vol / 100;
            self.back.round_rect(Rect::new(bar.x, bar.y, fill.max(4), bar.h), 2, if muted { th.dim } else { th.accent }, 255);
            self.back.circle((bar.x + fill) as f32, (bar.y + 2) as f32, 7.0, if muted { th.dim } else { th.accent }, 255);
            font::draw(&mut self.back, card.right() - 58, card.y + 16, &if muted { "Muted".to_string() } else { format!("{vol}%") }, th.text, Style::Body);
            font::draw_fit(&mut self.back, card.x + 60, card.y + 44, &format!("{} - {}", dev.output, dev.name), th.faint, Style::Small, card.w - 72);
        }
        if let Some(bat) = battery {
            let plugged = crate::acpi::ac_online() == Some(true) || bat.charging;
            card_y -= 80;
            let card = Rect::new(r.x + 12, card_y, r.w - 24, 70);
            self.back.round_rect(card, 8, th.surface2, 255);
            battery_glyph(&mut self.back, Rect::new(card.x + 12, card.y + 12, 34, 34), bat.percent, plugged, th);
            font::draw(&mut self.back, card.x + 56, card.y + 10, &format!("{}%", bat.percent), th.text, Style::Title);
            let left = bat.minutes.filter(|&m| m > 0 && m < 24 * 60).map(|m| if m >= 60 { format!("{} h {:02} min", m / 60, m % 60) } else { format!("{m} min") });
            let state = match (bat.charging, plugged, left) {
                (true, _, Some(l)) => format!("Charging, {l} until full"),
                (true, _, None) => "Charging".into(),
                (false, true, _) => "Plugged in".into(),
                (false, false, Some(l)) => format!("On battery, about {l} left"),
                (false, false, None) => "On battery".into(),
            };
            font::draw_fit(&mut self.back, card.x + 56, card.y + 40, &state, th.dim, Style::Body, card.w - 68);
            let bar = Rect::new(card.x + 12, card.bottom() - 10, card.w - 24, 4);
            self.back.round_rect(bar, 2, th.hover, 255);
            let fill = bar.w * bat.percent.min(100) as i32 / 100;
            let col = if bat.percent <= 15 && !plugged { th.bad } else { th.accent };
            self.back.round_rect(Rect::new(bar.x, bar.y, fill.max(4), bar.h), 2, col, 255);
        }
        let b = Rect::new(r.x + 12, r.bottom() - 48, r.w - 24, 36);
        self.hits.add(b, T_NET_SETTINGS);
        widgets::button(&mut self.back, th, b, "Network settings", false, self.hover == Some(T_NET_SETTINGS));
    }

    fn draw_toasts(&mut self, th: &Theme) {
        let top = settings::get("notif_position") == 1;
        let mut y = if top { 16 } else { self.h - self.taskbar_h() - 12 };
        let w = 380;
        let x = self.w - w - 16;
        let mut rects = Vec::new();
        // as many as fit on screen; the rest wait their turn (a "+N more" chip says so)
        let limit = if top { self.h - self.taskbar_h() - 40 } else { 44 };
        for t in self.toasts.iter().rev() {
            let lines = widgets::wrap(&t.body, w - 70);
            let h = 56 + lines.len() as i32 * 18 + if t.buttons.is_empty() { 0 } else { 44 } + if t.check.is_some() { 30 } else { 0 };
            let r = if top { Rect::new(x, y, w, h) } else { Rect::new(x, y - h, w, h) };
            if !rects.is_empty() && (if top { r.bottom() > limit } else { r.y < limit }) {
                break;
            }
            rects.push((r, lines));
            y = if top { y + h + 10 } else { y - h - 10 };
        }
        let n = self.toasts.len();
        let waiting = n - rects.len();
        if waiting > 0 {
            let chip = if top { Rect::new(x, y, w, 28) } else { Rect::new(x, y - 28, w, 28) };
            let solid = Theme { alpha: th.alpha.max(248), ..th.clone() };
            widgets::panel(&mut self.back, &solid, chip);
            let label = format!("+{waiting} more {}", if waiting == 1 { "notification" } else { "notifications" });
            font::draw_center(&mut self.back, chip.x, chip.w, chip.y + 6, &label, th.dim, Style::Body);
        }
        for (k, (r, lines)) in rects.into_iter().enumerate() {
            let i = n - 1 - k;
            let t = &self.toasts[i];
            // nearly opaque: the bright wallpaper title showing through looks like a glitch
            let solid = Theme { alpha: th.alpha.max(248), ..th.clone() };
            widgets::panel(&mut self.back, &solid, r);
            let color = match t.level {
                Level::Info => th.accent,
                Level::Success => th.ok,
                Level::Warning => th.warn,
                Level::Danger => th.bad,
            };
            self.back.round_rect(Rect::new(r.x, r.y + 10, 3, r.h - 20), 1, color, 255);
            let icon = match t.level {
                _ if t.check.is_some() => Icon::Usb,
                Level::Danger | Level::Warning => Icon::Shield,
                Level::Success => Icon::Info,
                Level::Info => Icon::Bell,
            };
            icons::draw(&mut self.back, icon, Rect::new(r.x + 16, r.y + 16, 24, 24), color);
            font::draw_fit(&mut self.back, r.x + 52, r.y + 14, &t.title, th.text, Style::Bold, r.w - 90);
            for (j, l) in lines.iter().enumerate() {
                font::draw(&mut self.back, r.x + 52, r.y + 38 + j as i32 * 18, l, th.dim, Style::Body);
            }
            self.hits.add(r, T_TOAST + i as u32 * 10);
            let close = Rect::new(r.right() - 32, r.y + 10, 22, 22);
            self.hits.add(close.inset(-4), T_TOAST + i as u32 * 10 + 8);
            let (cx, cy) = ((close.x + 11) as f32, (close.y + 11) as f32);
            self.back.line(cx - 4.0, cy - 4.0, cx + 4.0, cy + 4.0, 1.2, th.dim);
            self.back.line(cx + 4.0, cy - 4.0, cx - 4.0, cy + 4.0, 1.2, th.dim);
            let check_h = if t.check.is_some() { 30 } else { 0 };
            if let Some((label, on)) = &t.check {
                let cb = Rect::new(r.x + 52, r.bottom() - 34, 18, 18);
                let row = Rect::new(cb.x, cb.y - 4, font::width(label, Style::Body) + 30, 26);
                self.hits.add(row, T_TOAST + i as u32 * 10 + 9);
                self.back.round_stroke(cb, 4, if *on { th.accent } else { th.dim }, 255);
                if *on {
                    self.back.round_rect(cb.inset(3), 2, th.accent, 255);
                }
                font::draw(&mut self.back, cb.right() + 8, cb.y + 1, label, th.dim, Style::Body);
            }
            let mut bx = r.x + 52;
            for (b, (label, _)) in t.buttons.iter().enumerate() {
                let bw = font::width(label, Style::Bold) + 28;
                let br = Rect::new(bx, r.bottom() - 42 - check_h, bw, 32);
                let tag = T_TOAST + i as u32 * 10 + b as u32 + 1;
                self.hits.add(br, tag);
                widgets::button(&mut self.back, th, br, label, b == 0, self.hover == Some(tag));
                bx += bw + 8;
            }
        }
    }

    fn draw_modal(&mut self, th: &Theme) {
        let m = self.modal.as_ref().unwrap();
        self.back.fill_a(self.back.bounds(), 0x000000, 130);
        let lines = widgets::wrap(&m.body, 464);
        let w = 520;
        let input_h = if m.input.is_some() { 52 } else { 0 };
        let buttons_h = if m.buttons.is_empty() { 0 } else { 40 };
        let h = 120 + lines.len() as i32 * 20 + buttons_h + input_h;
        let r = Rect::new((self.w - w) / 2, (self.h - h) / 2, w, h);
        widgets::panel(&mut self.back, th, r);
        self.hits.add(r, T_MODAL);
        font::draw_fit(&mut self.back, r.x + 28, r.y + 26, &m.title, th.text, Style::Title, r.w - 56);
        for (j, l) in lines.iter().enumerate() {
            font::draw(&mut self.back, r.x + 28, r.y + 66 + j as i32 * 20, l, th.dim, Style::Body);
        }
        if let Some(text) = &m.input {
            let f = Rect::new(r.x + 28, r.y + 74 + lines.len() as i32 * 20, r.w - 56, 38);
            // passwords are shown as dots
            let text = if matches!(m.then, Some(AskThen::WifiPassword(_) | AskThen::Unlock(_))) { "\u{2022}".repeat(text.chars().count()) } else { text.clone() };
            widgets::text_field(&mut self.back, th, f, &text, "", true, self.sys.blink);
        }
        if let Some((got, total)) = self.progress {
            let bar = Rect::new(r.x + 28, r.bottom() - 56, r.w - 56, 8);
            self.back.round_rect(bar, 4, th.hover, 255);
            if let Some(t) = total.filter(|&t| t > 0) {
                let fw = (bar.w as i64 * got.min(t) as i64 / t as i64) as i32;
                self.back.round_rect(Rect::new(bar.x, bar.y, fw.max(8), bar.h), 4, th.accent, 255);
            }
            let label = match total {
                Some(t) => format!("{} of {}", crate::fs::human_size(got as u64), crate::fs::human_size(t as u64)),
                None => crate::fs::human_size(got as u64),
            };
            font::draw(&mut self.back, bar.x, bar.y + 16, &label, th.faint, Style::Small);
        }
        let m = self.modal.as_ref().unwrap();
        let mut bx = r.right() - 24;
        let n = m.buttons.len();
        let labels: Vec<String> = m.buttons.iter().map(|b| b.0.clone()).collect();
        for (b, label) in labels.iter().enumerate().rev() {
            let bw = font::width(label, Style::Bold) + 36;
            bx -= bw;
            let br = Rect::new(bx, r.bottom() - 58, bw, 36);
            let tag = T_MODAL_BTN + b as u32;
            self.hits.add(br, tag);
            widgets::button(&mut self.back, th, br, label, b == 0 && n > 1, self.hover == Some(tag));
            bx -= 10;
        }
    }

    fn draw_overlays(&mut self, th: &Theme) {
        let full = self.back.bounds();
        if settings::on("night_light") {
            let a = settings::get("night_light_strength") as u32 * 255 / 100 / 2;
            self.back.fill_a(full, 0xFF8A2A, a);
        }
        let mut dim = settings::get("dim_level") as u32;
        let idle_min = settings::get("idle_dim") as u64;
        if idle_min > 0 && crate::time::uptime_ms() - self.last_input > idle_min * 60_000 {
            dim = dim.max(60);
        }
        if dim > 0 {
            self.back.fill_a(full, 0x000000, dim * 255 / 100);
        }
        let tag = match crate::bootmedia::mode() {
            crate::bootmedia::Mode::Live => Some("LIVE SESSION - nothing is saved"),
            crate::bootmedia::Mode::Safe => Some("SAFE MODE - minimal drivers"),
            crate::bootmedia::Mode::Install => Some("INSTALLER"),
            _ => None,
        };
        if let Some(t) = tag {
            let tw = font::width(t, Style::Bold) + 24;
            let r = Rect::new((self.w - tw) / 2, 10, tw, 28);
            self.back.round_rect(r, 14, th.bg, 200);
            self.back.round_stroke(r, 14, th.warn, 200);
            font::draw(&mut self.back, r.x + 12, r.y + 6, t, th.warn, Style::Bold);
        }
        if settings::on("show_fps") {
            let s = format!("frame {:.1} ms", self.sys.frame_us as f32 / 1000.0);
            let r = Rect::new(self.w - 170, 10, 160, 28);
            self.back.round_rect(r, 6, th.bg, 200);
            font::draw(&mut self.back, r.x + 10, r.y + 6, &s, th.accent, Style::Body);
        }
        if settings::on("dev_redraw") {
            self.back.round_stroke(full.inset(2), 0, 0xFF00FF, 255);
        }
    }
}

static LATER: spin::Mutex<Vec<(String, String, Level)>> = spin::Mutex::new(Vec::new());

/// Queue a notification from code that has no access to the desktop (drivers, network).
pub fn notify_later(title: &str, body: &str, level: Level) {
    LATER.lock().push((title.into(), body.into(), level));
}

pub fn short_name(id: AppId) -> String {
    match id {
        AppId::Explorer => "Files".into(),
        AppId::TaskManager => "Tasks".into(),
        AppId::DiskManager => "Disks".into(),
        AppId::ArchiveManager => "Archives".into(),
        AppId::Editor => "Editor".into(),
        AppId::ImageViewer => "Images".into(),
        other => other.name().into(),
    }
}

/// Wall-clock time adjusted for the time-zone settings.
pub fn local_time() -> rtc::DateTime {
    let off = crate::tz::display_offset();
    rtc::now(off)
}

/// A battery outline filled to `percent`, with a lightning bolt while plugged in.
fn battery_glyph(cv: &mut Canvas, r: Rect, percent: u8, plugged: bool, th: &Theme) {
    let s = r.w.min(r.h);
    let bh = (s * 11 / 20).max(8);
    let body = Rect::new(r.x, r.y + (r.h - bh) / 2, s - s / 8, bh);
    let c = th.text;
    cv.round_stroke(body, (s / 8).max(2), c, 255);
    cv.fill(Rect::new(body.right(), body.y + bh / 3, (s / 10).max(2), bh / 3 + 1), c);
    let inner = body.inset((s / 10).max(2));
    let fill = inner.w * percent.min(100) as i32 / 100;
    let col = if percent <= 15 && !plugged { th.bad } else if plugged { th.ok } else { c };
    cv.round_rect(Rect::new(inner.x, inner.y, fill.max(1), inner.h), 1, col, 255);
    if plugged {
        let (x, y, w, h) = (body.x as f32, body.y as f32, body.w as f32, body.h as f32);
        let lw = (s as f32 / 12.0).max(1.4);
        cv.line(x + w * 0.58, y + h * 0.08, x + w * 0.38, y + h * 0.55, lw, th.surface);
        cv.line(x + w * 0.38, y + h * 0.55, x + w * 0.62, y + h * 0.45, lw, th.surface);
        cv.line(x + w * 0.62, y + h * 0.45, x + w * 0.42, y + h * 0.92, lw, th.surface);
    }
}

/// "2026-12-07 18:30" (seconds optional) -> (year, month, day, hour, minute, second).
pub fn parse_datetime(s: &str) -> Option<(i64, u32, u32, u32, u32, u32)> {
    let s = s.trim().replace('T', " ");
    let (date, time) = s.split_once(' ')?;
    let d: Vec<&str> = date.split(['-', '/', '.']).collect();
    let t: Vec<&str> = time.trim().split(':').collect();
    if d.len() != 3 || t.len() < 2 {
        return None;
    }
    let (y, mo, da) = (d[0].parse::<i64>().ok()?, d[1].parse::<u32>().ok()?, d[2].parse::<u32>().ok()?);
    let (h, mi) = (t[0].parse::<u32>().ok()?, t[1].parse::<u32>().ok()?);
    let se = t.get(2).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let ok = (1980..=2099).contains(&y) && (1..=12).contains(&mo) && (1..=31).contains(&da) && h < 24 && mi < 60 && se < 60;
    ok.then_some((y, mo, da, h, mi, se))
}

pub fn format_date(t: &rtc::DateTime) -> String {
    let base = match settings::get("date_format") {
        1 => format!("{:02}/{:02}/{}", t.day, t.month, t.year),
        2 => format!("{:02}/{:02}/{}", t.month, t.day, t.year),
        3 => format!("{} {}, {}", rtc::MONTHS[(t.month - 1) as usize], t.day, t.year),
        _ => format!("{}-{:02}-{:02}", t.year, t.month, t.day),
    };
    if settings::on("show_weekday") { format!("{} {}", rtc::WEEKDAYS[t.weekday as usize], base) } else { base }
}

pub fn save_settings(sys: &mut Sys) {
    let _ = sys.vfs.write("/system/config/settings.conf", settings::serialize().as_bytes());
}
