//! Built-in applications and the interface they implement.

pub mod archive;
pub mod browser;
pub mod devmgr;
pub mod winremove;
pub mod diskmgr;
pub mod editor;
pub mod explorer;
pub mod fileops;
pub mod imageview;
pub mod installer;
pub mod partedit;
pub mod music;
pub mod recorder;
pub mod recycle;
pub mod run;
pub mod settings_app;
pub mod taskmgr;
pub mod terminal;
pub mod transfers;
pub mod watchdog_app;

use crate::drivers::Registry;
use crate::fs::Vfs;
use crate::gfx::icons::Icon;
use crate::gfx::{Canvas, Rect};
use crate::input::KeyEvent;
use crate::ui::theme::Theme;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AppId {
    Browser,
    Explorer,
    Settings,
    TaskManager,
    Watchdog,
    DiskManager,
    ArchiveManager,
    Terminal,
    Editor,
    ImageViewer,
    Installer,
    /// The Run dialog (Win+R).
    Run,
    Music,
    Recorder,
    DeviceManager,
    /// Copy and move progress.
    Transfers,
    RecycleBin,
    /// Remove Windows from a drive (Disk Manager opens it).
    RemoveWindows,
}

pub const ALL_APPS: &[AppId] = &[
    AppId::Browser,
    AppId::Explorer,
    AppId::Settings,
    AppId::Terminal,
    AppId::TaskManager,
    AppId::Watchdog,
    AppId::DiskManager,
    AppId::DeviceManager,
    AppId::ArchiveManager,
    AppId::Editor,
    AppId::ImageViewer,
    AppId::Music,
    AppId::Recorder,
    AppId::RecycleBin,
];

impl AppId {
    /// Stable identifier used in config files.
    pub fn key(self) -> &'static str {
        match self {
            AppId::Explorer => "explorer",
            AppId::Settings => "settings",
            AppId::TaskManager => "taskmgr",
            AppId::Watchdog => "watchdog",
            AppId::DiskManager => "disks",
            AppId::ArchiveManager => "archives",
            AppId::Terminal => "terminal",
            AppId::Editor => "editor",
            AppId::Browser => "browser",
            AppId::ImageViewer => "images",
            AppId::Installer => "installer",
            AppId::Run => "run",
            AppId::Music => "music",
            AppId::Recorder => "recorder",
            AppId::DeviceManager => "devmgr",
            AppId::Transfers => "transfers",
            AppId::RecycleBin => "recycle",
            AppId::RemoveWindows => "winremove",
        }
    }
    pub fn from_key(k: &str) -> Option<AppId> {
        ALL_APPS.iter().copied().find(|a| a.key() == k.trim())
    }
    pub fn name(self) -> &'static str {
        match self {
            AppId::Explorer => "Files",
            AppId::Settings => "Settings",
            AppId::TaskManager => "Task Manager",
            AppId::Watchdog => "Watchdog",
            AppId::DiskManager => "Disk Manager",
            AppId::ArchiveManager => "Archive Manager",
            AppId::Terminal => "Terminal",
            AppId::Editor => "Text Editor",
            AppId::Browser => "Browser",
            AppId::ImageViewer => "Image Viewer",
            AppId::Installer => "Install GH.OS.T",
            AppId::Run => "Run",
            AppId::Music => "Music",
            AppId::Recorder => "Sound Recorder",
            AppId::DeviceManager => "Device Manager",
            AppId::Transfers => "Transfers",
            AppId::RecycleBin => "Recycle Bin",
            AppId::RemoveWindows => "Remove Windows",
        }
    }
    pub fn icon(self) -> Icon {
        match self {
            AppId::Explorer => Icon::Folder,
            AppId::Settings => Icon::Gear,
            AppId::TaskManager => Icon::Chart,
            AppId::Watchdog => Icon::Shield,
            AppId::DiskManager => Icon::Disk,
            AppId::ArchiveManager => Icon::Archive,
            AppId::Terminal => Icon::Terminal,
            AppId::Editor => Icon::Text,
            AppId::Browser => Icon::Globe,
            AppId::ImageViewer => Icon::Image,
            AppId::Installer => Icon::Disk,
            AppId::Run => Icon::Forward,
            AppId::Music => Icon::Music,
            AppId::Recorder => Icon::Mic,
            AppId::DeviceManager => Icon::Chip,
            AppId::Transfers => Icon::Forward,
            AppId::RecycleBin => Icon::Trash,
            AppId::RemoveWindows => Icon::Disk,
        }
    }
    pub fn keywords(self) -> &'static str {
        match self {
            AppId::Explorer => "files file explorer folders browse documents this pc",
            AppId::Settings => "preferences options control panel configure",
            AppId::TaskManager => "processes performance memory drivers devices",
            AppId::Watchdog => "antivirus security scan quarantine malware",
            AppId::DiskManager => "partitions drives volumes gpt mbr mount format",
            AppId::ArchiveManager => "zip tar gzip extract compress 7z rar",
            AppId::Terminal => "shell command console cli",
            AppId::Editor => "notepad text write code",
            AppId::Browser => "web internet browser tor search www http",
            AppId::ImageViewer => "photos pictures images",
            AppId::Installer => "install setup installer disk",
            AppId::Run => "run command open program",
            AppId::Music => "music songs mp3 flac audio player",
            AppId::Recorder => "sound recorder microphone voice memo record",
            AppId::DeviceManager => "device manager hardware ids pci usb vendor drivers serial number devmgmt system information",
            AppId::Transfers => "copy move transfer progress",
            AppId::RecycleBin => "recycle bin trash deleted restore undelete",
            AppId::RemoveWindows => "remove delete uninstall windows cleanse",
        }
    }
}

pub fn create(id: AppId, arg: Option<String>, sys: &mut Sys) -> Box<dyn App> {
    match id {
        AppId::Explorer => Box::new(explorer::Explorer::new(arg, sys)),
        AppId::Settings => Box::new(settings_app::SettingsApp::new(arg)),
        AppId::TaskManager => Box::new(taskmgr::TaskManager::new()),
        AppId::Watchdog => Box::new(watchdog_app::WatchdogApp::new()),
        AppId::DiskManager => Box::new(diskmgr::DiskManager::new()),
        AppId::ArchiveManager => Box::new(archive::ArchiveManager::new(arg, sys)),
        AppId::Terminal => {
            let mut t = terminal::Terminal::new(sys);
            if let Some(dir) = arg.filter(|d| sys.vfs.is_dir(d)) {
                t.set_cwd(dir);
            }
            Box::new(t)
        }
        AppId::Editor => Box::new(editor::Editor::new(arg, sys)),
        AppId::Browser => Box::new(browser::Browser::new(arg, sys)),
        AppId::ImageViewer => Box::new(imageview::ImageViewer::new(arg, sys)),
        AppId::Installer => Box::new(installer::Installer::new(sys)),
        AppId::Run => Box::new(run::Run::new()),
        AppId::Music => Box::new(music::Music::new(arg, sys)),
        AppId::Recorder => Box::new(recorder::Recorder::new(sys)),
        AppId::DeviceManager => Box::new(devmgr::DeviceManager::new()),
        AppId::Transfers => Box::new(transfers::TransfersApp::new()),
        AppId::RecycleBin => Box::new(recycle::RecycleBin::new()),
        AppId::RemoveWindows => Box::new(winremove::RemoveWindows::new(arg)),
    }
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // Up carries its position for apps that need it (drag-and-drop)
pub enum Mouse {
    Down { x: i32, y: i32, right: bool, double: bool },
    Up { x: i32, y: i32 },
    Move { x: i32, y: i32, held: bool },
    Wheel { x: i32, y: i32, lines: i32 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Success,
    Warning,
    Danger,
}

pub enum Action {
    Open(AppId, Option<String>),
    Notify { title: String, body: String, level: Level },
    /// Modal dialog with buttons; each button triggers an action.
    Prompt { title: String, body: String, buttons: Vec<(String, Action)> },
    Shutdown,
    Reboot,
    /// Shut down (true) or restart now, cancelling any copy still running.
    PowerNow(bool),
    /// Delete everything in every drive's Recycle Bin for good.
    EmptyRecycleBin,
    /// Ask for a name, then format / make a partition / erase a disk with this filesystem.
    DiskOp(crate::storage::parted::Op, crate::storage::parted::FsKind),
    /// Ask how big a new partition in this free space should be, then go on as DiskOp.
    PartSize { disk: u32, first: u64, last: u64, kind: crate::storage::parted::FsKind },
    /// Do it (after the "please wait" screen is up).
    DiskOpNow(crate::storage::parted::Op, crate::storage::parted::FsKind, String),
    /// Check a volume for problems (with `fix`: repair them), after a "please wait".
    CheckVolume { id: String, fix: bool },
    CheckVolumeNow { id: String, fix: bool },
    /// Unlock a BitLocker volume: asks for its password or recovery key (not when suspended).
    Unlock(String),
    UnlockNow { id: String, secret: String },
    /// Lock an unlocked BitLocker volume again.
    LockDrive(String),
    /// Delete a partition (by volume id).
    DeletePartition(String),
    /// Run an action once the next frame has been drawn (so a "please wait" shows first).
    Later(alloc::boxed::Box<Action>),
    /// Attach a disk image file as a drive.
    AttachImage(String),
    /// Detach an attached disk image (by disk id).
    DetachImage(u32),
    /// Join a Wi-Fi network (empty password = use the saved one / open network).
    WifiConnect { ssid: String, password: String },
    WifiDisconnect,
    WifiForget(String),
    /// Look for a GH.OS.T update (true = asked by the user, so report "up to date" too).
    CheckUpdates(bool),
    /// Settings > Create bootable media: confirm, then write the ISO over this USB disk.
    WriteMedia(u32),
    WriteMediaNow(u32),
    /// Lock and blank the screen until a key, the mouse or opening the lid wakes it.
    ScreenOff,
    /// Download, verify and install the update found by the last check.
    InstallUpdate,
    StopDriver(usize, bool),
    StartDriver(usize),
    DeletePaths(Vec<String>),
    SetSetting(&'static str, i32),
    CloseWindow(u32),
    SetWallpaper(String),
    /// Mount (or ignore) a volume; `remember` stores the choice for next time.
    MountVolume { id: String, choice: crate::storage::volumes::Choice, remember: bool },
    Unmount(String),
    /// Show a context menu at the pointer.
    ContextMenu(Vec<crate::ui::menu::MenuItem>),
    /// Ask for a line of text (rename, new folder...).
    Ask { title: String, body: String, initial: String, ok: String, then: AskThen },
    Paste(String),
    /// Put a path on the clipboard (true = cut).
    Clipboard(String, bool),
    Compress(String),
    ExtractHere(String),
    SendToDesktop(String),
    CreateLink { target: String, dir: String },
    OpenPath(String),
    Scan(String),
    /// Pin (true) or unpin (false) an app on the taskbar.
    Pin(AppId, bool),
    /// Show (true) or hide (false) a desktop entry: "pc", "home" or "app:<key>".
    DesktopEntry(String, bool),
    Win(u32, WinCmd),
    ShowDesktop,
    Lock,
    /// A command for the focused window, sent by its own menus.
    App(AppCmd),
    /// Put text on the clipboard.
    CopyText(String),
    Nothing,
}

/// Commands a window's menus send back to it (see [`App::command`]).
pub enum AppCmd {
    SelectAll,
    SelectNone,
    InvertSelection,
    Compress,
    Refresh,
    Properties,
    /// Pin (true) or unpin (false) a folder in Quick access.
    Pin(String, bool),
    NewFolder,
    NewFile,
    NewTab(String),
    /// Music: add this file (or folder) to the playlist and play it.
    Enqueue(String),
    /// Browser menu entries (its own numbers), with what they're about.
    Browser(u32, String),
}

static TEXT_CLIP: spin::Mutex<String> = spin::Mutex::new(String::new());

/// Put text on the clipboard.
pub fn copy_text(s: &str) {
    *TEXT_CLIP.lock() = s.into();
}

/// The text on the clipboard.
#[allow(dead_code)]
pub fn clip_text() -> String {
    TEXT_CLIP.lock().clone()
}

pub enum AskThen {
    /// New name for the bookmark with this address.
    BookmarkName(String),
    /// Address of a new shortcut on the browser's new-tab page.
    Shortcut,
    /// Password for this Wi-Fi network.
    WifiPassword(String),
    Rename(String),
    NewFolder(String),
    NewFile(String),
    /// "YYYY-MM-DD HH:MM" local date and time to set the clock to.
    SetTime,
    /// Path to save a bootable GH.OS.T ISO at.
    SaveIso,
    /// Password or recovery key for a BitLocker volume.
    Unlock(String),
    /// Name for the volume a disk operation makes.
    DiskOp(crate::storage::parted::Op, crate::storage::parted::FsKind),
    /// Size of a new partition in free space (first..=last LBA).
    PartSize { disk: u32, first: u64, last: u64, kind: crate::storage::parted::FsKind },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WinCmd {
    Minimize,
    ToggleMax,
    SnapLeft,
    SnapRight,
    Close,
    CloseAll,
    Focus,
}

#[derive(Clone)]
pub enum Clip {
    Copy(String),
    Cut(String),
}

/// Shared system state handed to apps.
pub struct Sys {
    pub vfs: Vfs,
    pub drivers: Registry,
    pub actions: Vec<Action>,
    pub recent: VecDeque<String>,
    pub clipboard: Option<Clip>,
    pub frame_us: u64,
    pub mem_history: VecDeque<f32>,
    pub frame_history: VecDeque<f32>,
    pub cpu_history: VecDeque<f32>,
    /// (window id, title, app) snapshot for Task Manager.
    pub windows: Vec<(u32, String, AppId, bool)>,
    pub blink: bool,
    pub term_history: Vec<String>,
    pub last_explorer_dir: String,
    /// Apps pinned to the taskbar, in order.
    pub pinned: Vec<AppId>,
    /// Desktop entries that aren't files: "pc", "home", "app:<key>".
    pub desktop_entries: Vec<String>,
    /// Copies and moves under way.
    pub transfers: transfers::Transfers,
}

impl Sys {
    pub fn notify(&mut self, title: &str, body: &str, level: Level) {
        self.actions.push(Action::Notify { title: title.into(), body: body.into(), level });
    }

    pub fn add_recent(&mut self, path: &str) {
        if !crate::settings::on("recent_files") {
            return;
        }
        self.recent.retain(|p| p != path);
        self.recent.push_front(path.into());
        self.recent.truncate(12);
    }

    /// Open a file with the right app, chosen by its real content (not its extension).
    pub fn open_file(&mut self, path: &str) {
        use crate::fs::magic::Category;
        if let Some(target) = fileops::link_target(self, path) {
            if !self.vfs.exists(&target) {
                return self.notify("Shortcut is broken", &alloc::format!("{target} no longer exists."), Level::Warning);
            }
            if self.vfs.is_dir(&target) {
                self.actions.push(Action::Open(AppId::Explorer, Some(target)));
            } else {
                self.open_file(&target);
            }
            return;
        }
        // big files are identified (and scanned) from their start, not read whole
        let big = self.vfs.stat(path).map(|e| e.size > 64 << 20).unwrap_or(false);
        let data = match if big { self.vfs.read_head(path, 1 << 20) } else { self.vfs.read(path) } {
            Ok(d) => d,
            Err(e) => return self.notify("Can't open file", &e.msg(), Level::Warning),
        };
        match crate::watchdog::check_access(&mut self.vfs, path, &data) {
            crate::watchdog::Verdict::Blocked(f, action) => {
                let body = alloc::format!("{}: {} ({action})", f[0].rule, f[0].detail);
                if crate::settings::on("notif_watchdog") {
                    self.notify("Watchdog blocked a threat", &body, Level::Danger);
                }
                return;
            }
            crate::watchdog::Verdict::Warn(f) => {
                if crate::settings::on("notif_watchdog") {
                    self.notify("Watchdog warning", &alloc::format!("{}: {}", f[0].rule, f[0].detail), Level::Warning);
                }
            }
            crate::watchdog::Verdict::Clean => {}
        }
        self.add_recent(path);
        let t = crate::fs::magic::identify_named(path, &data);
        let app = match t.category {
            Category::Image if imageview::supported(&data) => AppId::ImageViewer,
            Category::Audio if music::is_audio(path) => AppId::Music,
            Category::Archive if archive::supported(&data) => AppId::ArchiveManager,
            // disk images open as drives, as Windows does with an ISO
            Category::DiskImage | Category::Filesystem => {
                self.actions.push(Action::AttachImage(path.into()));
                return;
            }
            Category::Executable => {
                return self.notify(
                    "Programs can't run yet",
                    &alloc::format!("{} detected. The program loader arrives in a later phase.", t.name),
                    Level::Info,
                );
            }
            _ => AppId::Editor,
        };
        self.actions.push(Action::Open(app, Some(path.into())));
    }
}

pub trait App {
    fn id(&self) -> AppId;
    fn title(&self) -> String {
        self.id().name().into()
    }
    fn default_size(&self) -> (i32, i32) {
        (900, 600)
    }
    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys);
    /// Mouse events in screen coordinates. Return true if a redraw is needed.
    fn mouse(&mut self, ev: Mouse, r: Rect, sys: &mut Sys) -> bool;
    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool;
    /// Called ~10 times per second. Return true if a redraw is needed.
    fn tick(&mut self, _sys: &mut Sys) -> bool {
        false
    }
    /// A command from the window's own menus.
    fn command(&mut self, _c: AppCmd, _sys: &mut Sys) {}
    fn wants_close(&self) -> bool {
        false
    }
}
