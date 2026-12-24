//! "Install GH.OS.T": the offline setup wizard.
//! Fully keyboard-driven (Tab / arrows / Space / Enter) because touchpads may not work yet.

use super::partedit::Editor;
use super::winremove as win;
use super::{Action, App, AppId, Level, Mouse, Sys};
use crate::drivers::State;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect, blend};
use crate::input::{Key, KeyEvent};
use crate::install::{self, Job, Plan, Target};
use alloc::sync::Arc;
use spin::Mutex;
use crate::settings::{self, Kind};
use crate::storage::volumes;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

const PAGES: &[&str] = &["Welcome", "Date & time", "Account", "Look & feel", "Drivers & security", "Disk", "Your files", "Summary", "Install"];
const P_WELCOME: usize = 0;
const P_REGION: usize = 1;
const P_ACCOUNT: usize = 2;
const P_LOOK: usize = 3;
const P_DRIVERS: usize = 4;
const P_DISK: usize = 5;
/// What to keep from Windows (only when replacing it).
const P_KEEP: usize = 6;
const P_SUMMARY: usize = 7;
const P_INSTALL: usize = 8;

const T_BACK: u32 = 1;
const T_NEXT: u32 = 2;
const T_FIELD: u32 = 100;
const T_PART: u32 = 1000;
// date and time page
const T_CAL_PREV: u32 = 5000;
const T_CAL_NEXT: u32 = 5001;
const T_HOUR_UP: u32 = 5002;
const T_HOUR_DOWN: u32 = 5003;
const T_MIN_UP: u32 = 5004;
const T_MIN_DOWN: u32 = 5005;
const T_AMPM: u32 = 5006;
const T_WIN_YES: u32 = 5007;
const T_WIN_NO: u32 = 5008;
const T_HOUR_BOX: u32 = 5009;
const T_MIN_BOX: u32 = 5010;
const T_DAY: u32 = 5100;
const T_GIVE_DOWN: u32 = 5200;
const T_GIVE_UP: u32 = 5201;
const T_GIVE_BAR: u32 = 5202;
const GIB: u64 = 1 << 30;

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const WEEKDAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

/// Day of the week (0 = Sunday).
fn weekday(y: i64, m: u32, d: u32) -> usize {
    (crate::drivers::rtc::days_from_civil(y, m as i64, d as i64) + 4).rem_euclid(7) as usize
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum FieldKind {
    Setting(&'static str),
    Text(usize),
    Driver(usize),
    Disk(usize),
    Check(usize),
    /// An item on the "Your files" page.
    Keep(usize),
    /// Open the partition editor.
    EditParts,
}

#[derive(Clone)]
struct DiskOption {
    disk_id: u32,
    target: Target,
    title: String,
    detail: String,
    erase: bool,
    /// Folder installation: the partition, and the EFI system partition to boot from.
    volume: Option<String>,
    esp: Option<String>,
    /// Why this option can't be used right now (shown; Next refuses it).
    blocked: Option<String>,
    /// Shrinking installation: the partition and how far it can shrink.
    shrink: Option<ShrinkOpt>,
}

impl DiskOption {
    /// What makes this option the same one after another look at the disks.
    fn key(&self) -> (u32, usize, Option<String>) {
        (self.disk_id, self.target.clone() as usize, self.volume.clone())
    }
}

/// A partition the installer can shrink to make room for GH.OS.T.
#[derive(Clone)]
struct ShrinkOpt {
    name: String,
    size: u64,
    used: u64,
    /// The most GH.OS.T can get (the partition keeps its files and some room).
    max_give: u64,
}

impl ShrinkOpt {
    /// What GH.OS.T gets unless the user says otherwise: half the free space, at least the
    /// minimum and no more than there is.
    fn default_give(&self) -> u64 {
        ((self.size - self.used) / 2 / GIB * GIB).clamp(install::MIN_BYTES, self.max_give)
    }
    fn step(&self) -> u64 {
        if self.max_give > 256 * GIB { 8 * GIB } else if self.max_give > 64 * GIB { 4 * GIB } else { GIB }
    }
}

/// What the installation task reports back.
#[derive(Default)]
struct Progress {
    /// The step running now (STEPS.len() when finished).
    step: usize,
    log: Vec<String>,
    done: bool,
    error: Option<String>,
    /// A long step's progress: (bytes done, bytes in all).
    moved: Option<(u64, u64)>,
}

pub struct Installer {
    page: usize,
    focus: usize,
    fields: Vec<(Rect, FieldKind)>,
    hits: Hits,
    hover: Option<u32>,
    /// 0 = user name, 1 = password, 2 = confirm, 3 = date and time
    text: [String; 4],
    /// The date and time field was typed in (otherwise it follows the clock).
    time_edited: bool,
    /// The month the calendar shows, and whether the user moved it away from the chosen date.
    cal: (i64, u32),
    cal_moved: bool,
    /// The chosen local date and time (follows the clock until the user changes it).
    date: (i64, u32, u32),
    hour: u32,
    minute: u32,
    /// Windows was found on this PC's disks (asked once, as the hardware clock question's default).
    windows_found: Option<bool>,
    /// account.conf that came with custom media (Settings > Create bootable media).
    preset_account: Option<String>,
    drivers_on: Vec<bool>,
    disk_options: Vec<DiskOption>,
    disk_sel: Option<usize>,
    /// 0 = confirm erase, 1 = make default, 2 = only GH.OS.T in the boot order, 3 = delete
    /// Windows' recovery partition
    checks: [bool; 4],
    /// Shrinking installation: bytes GH.OS.T gets.
    give: u64,
    /// Another system's boot loader was found (the "only GH.OS.T" choice is offered).
    other_os: Vec<String>,
    /// Replacing Windows: what's on its drive (and what's kept), Windows' recovery partitions.
    keep_scan: Option<Arc<Mutex<win::Scan>>>,
    keep_items: Vec<crate::winremove::Item>,
    keep_volume: Option<String>,
    /// The partition editor (its plan is kept when it's closed), and whether it's open.
    editor: Option<Editor>,
    editing: bool,
    recovery_bytes: u64,
    /// Another drive with (maybe) Windows: start files, boot entries and recovery stay for it.
    other_windows: Option<String>,
    /// How far the page is scrolled (long lists of disks or folders).
    scroll: i32,
    /// The focus moved by keyboard: scroll to it.
    follow: bool,
    error: Option<String>,
    /// The installation running as a background task (crate::task): its progress.
    job: Option<Arc<Mutex<Progress>>>,
    /// The step whose start was last written to the stick's log.
    logged_step: usize,
    /// The kind of installation running (its steps).
    job_target: Option<Target>,
    finished: bool,
    failed: Option<String>,
}

impl Installer {
    pub fn new(sys: &mut Sys) -> Self {
        let preset_account = crate::bootmedia::presets().iter().any(|p| p.0 == "account.conf").then(|| sys.vfs.read_string("/system/config/account.conf").ok()).flatten();
        let preset_name = preset_account.as_deref().and_then(|a| a.lines().find_map(|l| l.strip_prefix("name="))).map(|n| n.trim().to_string());
        Installer {
            page: 0,
            focus: 0,
            fields: Vec::new(),
            hits: Hits::default(),
            hover: None,
            text: [preset_name.unwrap_or_else(|| String::from("ghost")), String::new(), String::new(), String::new()],
            time_edited: false,
            cal: (2026, 1),
            cal_moved: false,
            date: (2026, 1, 1),
            hour: 0,
            minute: 0,
            windows_found: None,
            preset_account,
            drivers_on: sys.drivers.entries.iter().map(|e| e.state != State::Disabled).collect(),
            disk_options: Vec::new(),
            disk_sel: None,
            checks: [false, true, true, true],
            give: 0,
            other_os: Vec::new(),
            keep_scan: None,
            keep_items: Vec::new(),
            keep_volume: None,
            editor: None,
            editing: false,
            recovery_bytes: 0,
            other_windows: None,
            scroll: 0,
            follow: false,
            error: None,
            job: None,
            logged_step: usize::MAX,
            job_target: None,
            finished: false,
            failed: None,
        }
    }

    /// The disks GH.OS.T runs from (never offered): an installed system's (boot id), the one
    /// the firmware started us from, the installation stick.
    fn boot_disks() -> Vec<u32> {
        let boot_part = crate::bootmedia::boot_partition();
        let mut boot_disks: Vec<u32> = volumes::volumes()
            .iter()
            .filter(|v| v.is_boot || boot_part.is_some_and(|(start, len)| v.part.start_lba == start && v.part.sectors == len))
            .map(|v| v.disk_id)
            .collect();
        boot_disks.extend(crate::hwreport::installer_stick_disk());
        boot_disks
    }

    /// "Edit partitions": every disk GH.OS.T could go on, as it is and as planned so far.
    fn open_editor(&mut self) {
        if self.editor.is_none() {
            let boot = Self::boot_disks();
            let disks = volumes::disks().into_iter().filter(|(d, _)| !boot.contains(&d.id) && d.bytes >= install::MIN_BYTES && !d.write_protected).filter_map(|(d, _)| crate::partplan::Layout::read(d.id)).collect();
            self.editor = Some(Editor::new(disks));
        }
        self.editing = true;
        self.scroll = 0;
        self.error = None;
    }

    /// The plan made in the editor as an option on the Disk page.
    fn custom_option(&self) -> Option<DiskOption> {
        let e = self.editor.as_ref()?;
        let l = e.ghost_disk()?;
        let changes: Vec<String> = e.changed().iter().flat_map(|l| l.changes()).collect();
        Some(DiskOption {
            disk_id: l.disk_id,
            target: Target::Custom,
            title: format!("Your partition plan on {}", l.name),
            detail: changes.join("; "),
            erase: e.changed().iter().any(|l| l.fresh || !l.gone.is_empty()),
            volume: None,
            esp: None,
            blocked: None,
            shrink: None,
        })
    }

    fn scan_disks(&mut self) {
        let boot_disks = Self::boot_disks();
        let chosen = self.disk_sel.and_then(|s| self.disk_options.get(s)).map(DiskOption::key);
        let all_vols = volumes::volumes();
        let esps: Vec<volumes::Volume> = all_vols
            .iter()
            .filter(|v| v.part.type_name == "EFI System" && v.fs_type.is_some_and(|f| f.starts_with("FAT")) && v.part.uuid.contains('-') && !boot_disks.contains(&v.disk_id))
            .cloned()
            .collect();
        let mut opts = Vec::new();
        for (d, vols) in volumes::disks() {
            if boot_disks.contains(&d.id) || d.bytes < install::MIN_BYTES {
                continue;
            }
            let contents = if vols.is_empty() {
                String::from("empty")
            } else {
                vols.iter().map(|v| format!("{} ({})", v.display_name(), v.fs_type.or(v.part.fs).unwrap_or("unknown"))).collect::<Vec<_>>().join(", ")
            };
            let name = format!("{} {} ({})", d.bus.name(), d.model, crate::fs::human_size(d.bytes));
            if let Some((_, _, bytes)) = install::free_space(d.id).filter(|f| f.2 >= install::MIN_BYTES && !vols.is_empty()) {
                opts.push(DiskOption {
                    disk_id: d.id,
                    target: Target::FreeSpace,
                    title: format!("Install alongside on {name}"),
                    detail: format!("Uses {} of free space. Existing partitions are not touched: {contents}", crate::fs::human_size(bytes)),
                    erase: false,
                    volume: None,
                    esp: None,
                    blocked: None,
                    shrink: None,
                });
            }
            // make room: shrink a partition (its files stay) and install in the space it frees
            // an encrypted partition can't be shrunk from here: say so and how to fix it
            for v in vols.iter().filter(|v| !v.part.system && v.encryption().is_some()) {
                let why = match v.encryption() {
                    Some("BitLocker") => format!("{} is encrypted with BitLocker. In Windows, turn it off (Settings > Privacy & security > Device encryption, or Control Panel > BitLocker), wait until it's decrypted, then start this installer again.", v.display_name()),
                    Some(e) => format!("{} is encrypted ({e}); GH.OS.T can't shrink encrypted partitions.", v.display_name()),
                    None => continue,
                };
                opts.push(DiskOption {
                    disk_id: d.id,
                    target: Target::Shrink,
                    title: format!("Make room on {} ({}, {}) and install alongside", v.display_name(), v.encryption().unwrap_or("encrypted"), crate::fs::human_size(v.part.sectors * v.part.sector_size as u64)),
                    detail: why.clone(),
                    erase: false,
                    volume: Some(v.id.clone()),
                    esp: None,
                    blocked: Some(why),
                    shrink: None,
                });
            }
            for v in vols.iter().filter(|v| !v.part.system && v.encryption().is_none() && v.locked.is_empty()) {
                let Some(fs) = v.fs_type.filter(|f| matches!(*f, "NTFS" | "exFAT" | "FAT32")) else { continue };
                let size = v.part.sectors * v.part.sector_size as u64;
                let vname = v.display_name();
                let mut blocked = if !v.part.uuid.contains('-') {
                    Some("This disk uses the older MBR partition table; GH.OS.T makes room only on GPT disks (or install into a folder).".to_string())
                } else {
                    v.write_refusal.clone()
                };
                let mut so = ShrinkOpt { name: vname.clone(), size, used: 0, max_give: 0 };
                if blocked.is_none() {
                    let info = volumes::io(v).ok_or("gone".to_string()).and_then(|io| crate::fs::diskfs::Driver::open(|| io.clone(), true)).and_then(|mut dr| dr.fs().shrink_info().unwrap_or(Err("can't be shrunk".into())));
                    match info {
                        Ok((_, used, min)) => {
                            // the partition keeps its files and room to breathe
                            let keep = min.max(used + used / 10 + GIB);
                            so.used = used;
                            so.max_give = size.saturating_sub(keep) / GIB * GIB;
                            if so.max_give < install::MIN_BYTES {
                                blocked = Some(format!("{vname} has only {} free; GH.OS.T needs 2 GiB and {vname} needs room too.", crate::fs::human_size(size.saturating_sub(used))));
                            }
                        }
                        Err(e) => blocked = Some(format!("GH.OS.T can't shrink {vname}: {e}")),
                    }
                }
                // (Windows' own kind of drive says why it can't; small data drives aren't offered)
                if fs != "NTFS" && blocked.is_some() {
                    continue;
                }
                opts.push(DiskOption {
                    disk_id: d.id,
                    target: Target::Shrink,
                    title: format!("Make room on {vname} ({fs}, {}) and install alongside", crate::fs::human_size(size)),
                    detail: blocked.clone().unwrap_or_default(),
                    erase: false,
                    volume: Some(v.id.clone()),
                    esp: None,
                    blocked,
                    shrink: Some(so),
                });
                // replace Windows: it goes, the user's files stay on its drive (GH.OS.T's now)
                let windows = volumes::io(v).and_then(|io| crate::fs::diskfs::Driver::open(|| io.clone(), true).ok()).is_some_and(|mut dr| crate::winremove::has_windows(dr.fs()));
                if windows {
                    // GH.OS.T starts from this disk's EFI system partition (Windows' own)
                    let esp = esps.iter().find(|e| e.disk_id == v.disk_id).or(esps.first());
                    let blocked = if !v.part.uuid.contains('-') {
                        Some("This disk uses the older MBR partition table; GH.OS.T replaces Windows only on GPT disks (or install into a folder).".to_string())
                    } else if esp.is_none() {
                        Some("This PC has no EFI system partition on a GPT disk for GH.OS.T to start from.".to_string())
                    } else {
                        v.write_refusal.clone()
                    };
                    opts.push(DiskOption {
                        disk_id: d.id,
                        target: Target::Replace,
                        title: format!("Replace Windows on {vname} ({})", crate::fs::human_size(size)),
                        detail: blocked.clone().unwrap_or_else(|| "Windows is deleted. You pick which of your files to keep: they move into GH.OS.T's home.".to_string()),
                        erase: false,
                        volume: Some(v.id.clone()),
                        esp: esp.map(|e| e.id.clone()),
                        blocked,
                        shrink: None,
                    });
                }
            }
            opts.push(DiskOption {
                disk_id: d.id,
                target: Target::WholeDisk,
                title: format!("Erase {name}"),
                detail: format!("Everything on this disk is deleted: {contents}"),
                erase: !vols.is_empty(),
                volume: None,
                esp: None,
                blocked: None,
                shrink: None,
            });
        }
        // Folder installations: GH.OS.T into \GHOST on a partition that stays as it is, booting
        // from the PC's EFI system partition (an internal GPT disk's, not the drive we run from).
        let vols = all_vols;
        let esp = esps.iter().min_by_key(|v| (v.removable, v.disk_id)).cloned();
        for v in vols.iter().filter(|v| !v.part.system && !boot_disks.contains(&v.disk_id) && v.locked.is_empty() && v.encryption().is_none()) {
            let Some(fs) = v.fs_type else { continue };
            if !v.can_write && v.write_refusal.is_none() {
                continue; // a filesystem GH.OS.T only reads
            }
            let blocked = match (&esp, &v.write_refusal) {
                (None, _) => Some("This PC has no EFI system partition on a GPT disk for GH.OS.T to start from.".to_string()),
                (_, Some(why)) => Some(why.clone()),
                _ => None,
            };
            let size = crate::fs::human_size(v.part.sectors * v.part.sector_size as u64);
            let esp_on = esp.as_ref().map(|e| e.disk_model.trim().to_string()).unwrap_or_default();
            opts.push(DiskOption {
                disk_id: v.disk_id,
                target: Target::Folder,
                title: format!("Install into a folder on {} ({fs}, {size})", v.display_name()),
                detail: blocked.clone().unwrap_or_else(|| format!("Keeps every file on it: GH.OS.T goes into \\GHOST; its start file goes on the EFI system partition of {esp_on}.")),
                erase: false,
                volume: Some(v.id.clone()),
                esp: esp.as_ref().map(|e| e.id.clone()),
                blocked,
                shrink: None,
            });
        }
        if let Some(o) = self.custom_option() {
            opts.insert(0, o);
        }
        // the choice stays on the same option, wherever it is now
        self.disk_sel = chosen.and_then(|k| opts.iter().position(|o| o.key() == k));
        self.disk_options = opts;
        // other systems this PC starts (the "only GH.OS.T" choice is about them)
        let entries = crate::firmware::call("reading the boot menu", crate::bootmgr::entries).unwrap_or_default();
        for (n, d, loader, in_order) in &entries {
            crate::klog!("install: boot entry Boot{n:04X} \"{d}\"{}{}", if *loader { ", a system's loader" } else { "" }, if *in_order { "" } else { " (not in the boot order)" });
        }
        self.other_os.clear();
        for (n, d, loader, _) in entries {
            if loader && n != crate::bootmgr::ENTRY && d != "GH.OS.T" && !self.other_os.contains(&d) {
                self.other_os.push(d);
            }
        }
    }

    fn validate(&mut self) -> bool {
        self.error = match self.page {
            P_ACCOUNT if self.text[0].trim().is_empty() => Some("Choose a user name.".into()),
            P_ACCOUNT if self.text[0].chars().any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')) => {
                Some("Use letters, numbers, '-', '_' or '.' in the user name.".into())
            }
            P_ACCOUNT if self.text[1] != self.text[2] => Some("The passwords don't match.".into()),
            P_DISK if self.disk_sel.is_none() => Some("Choose where to install GH.OS.T.".into()),
            P_DISK if self.disk_sel.and_then(|s| self.disk_options.get(s)).is_some_and(|o| o.blocked.is_some()) => {
                self.disk_sel.and_then(|s| self.disk_options.get(s)).and_then(|o| o.blocked.clone())
            }
            P_KEEP if self.keep_volume.is_none() => Some("Wait until GH.OS.T has looked at what's on the drive.".into()),
            P_SUMMARY if self.disk_sel.is_some_and(|s| self.disk_options[s].erase) && !self.checks[0] => {
                Some("Tick the box to confirm what will be erased.".into())
            }
            P_SUMMARY if self.replacing() && !self.checks[0] => Some("Tick the box to confirm that Windows will be deleted.".into()),
            _ => None,
        };
        self.error.is_none()
    }

    /// The chosen option replaces Windows.
    fn replacing(&self) -> bool {
        self.disk_sel.and_then(|s| self.disk_options.get(s)).is_some_and(|o| matches!(o.target, Target::Replace))
    }

    /// The page before this one ("Your files" only when replacing Windows).
    fn prev_page(&self) -> usize {
        match self.page {
            P_INSTALL => P_SUMMARY,
            P_SUMMARY if !self.replacing() => P_DISK,
            p => p.saturating_sub(1),
        }
    }

    /// Start looking at what's on the Windows drive (once per drive).
    fn start_keep_scan(&mut self) {
        let Some(opt) = self.disk_sel.and_then(|s| self.disk_options.get(s)).cloned() else { return };
        let Some(vid) = opt.volume.clone() else { return };
        self.other_windows = crate::winremove::other_windows(&vid);
        // (a recovery partition isn't offered for deletion when it may be that other Windows')
        self.recovery_bytes = if self.other_windows.is_some() { 0 } else { crate::winremove::recovery_partitions(opt.disk_id).iter().map(|r| r.2).sum() };
        if self.keep_scan.as_ref().is_some_and(|s| s.lock().volume == vid) {
            return;
        }
        self.keep_items.clear();
        self.keep_volume = None;
        self.keep_scan = Some(win::start_scan(&vid, true));
    }

    fn go(&mut self, page: usize) {
        self.page = page;
        self.focus = 0;
        self.scroll = 0;
        self.error = None;
        if page == P_DISK {
            self.scan_disks();
        }
        if page == P_KEEP {
            self.start_keep_scan();
        }
        if page == P_REGION && self.windows_found.is_none() {
            // Windows keeps local time in the hardware clock; Linux and macOS keep UTC. Start
            // from what this PC's disks say, so the time shown is right without a question.
            let windows = volumes::volumes().iter().any(|v| v.fs_type == Some("NTFS") || v.bitlocker.is_some() || v.part.type_name.contains("Microsoft"));
            self.windows_found = Some(windows);
            if windows != settings::on("rtc_local") {
                crate::tz::set_setting("rtc_local", windows as i32);
            }
        }
    }

    /// The editor's "Done": its plan becomes the chosen option.
    fn finish_editing(&mut self) {
        if self.editor.as_ref().is_none_or(|e| e.ghost_disk().is_none()) {
            self.error = Some("GH.OS.T needs a place: choose free space, then \"Put GH.OS.T here\".".into());
            return;
        }
        self.editing = false;
        self.go(P_DISK);
        self.disk_sel = self.disk_options.iter().position(|o| matches!(o.target, Target::Custom));
        self.checks[0] = false;
    }

    fn next(&mut self, sys: &mut Sys) {
        if self.editing {
            self.finish_editing();
            return;
        }
        if self.page >= P_INSTALL || !self.validate() {
            return;
        }
        if self.page == P_SUMMARY {
            self.start(sys);
        }
        if self.page == P_REGION && self.time_edited {
            self.apply_time();
        }
        if self.page == P_DISK && !self.replacing() {
            self.go(P_SUMMARY);
            return;
        }
        self.go(self.page + 1);
    }

    fn start(&mut self, sys: &mut Sys) {
        let Some(opt) = self.disk_sel.and_then(|s| self.disk_options.get(s)).cloned() else { return };
        // Unmount anything we're about to change (a folder installation: just its partition
        // and the EFI system partition; other installations: the whole disk).
        let folder = matches!(opt.target, Target::Folder | Target::Replace);
        let layouts = if matches!(opt.target, Target::Custom) { self.editor.as_ref().map(|e| e.changed()).unwrap_or_default() } else { Vec::new() };
        for v in volumes::volumes().into_iter().filter(|v| v.mount.is_some()) {
            let touched = if folder { Some(&v.id) == opt.volume.as_ref() || Some(&v.id) == opt.esp.as_ref() } else { v.disk_id == opt.disk_id || layouts.iter().any(|l| l.disk_id == v.disk_id) };
            if touched {
                let _ = volumes::unmount(&mut sys.vfs, &v.id);
            }
        }
        self.job_target = Some(opt.target.clone());
        let disabled: Vec<String> = sys
            .drivers
            .entries
            .iter()
            .zip(self.drivers_on.iter())
            .filter(|(_, on)| !**on)
            .map(|(e, _)| e.driver.manifest().id.to_string())
            .collect();
        let plan = Plan {
            disk_id: opt.disk_id,
            target: opt.target.clone(),
            make_default: self.checks[1],
            user: self.text[0].trim().to_string(),
            password: self.text[1].clone(),
            settings_conf: settings::serialize(),
            drivers_conf: disabled.join("\n"),
            // an account that came with the media keeps its password unless a new one was typed
            account_conf: self.preset_account.as_ref().filter(|_| self.text[1].is_empty()).map(|a| {
                let name = self.text[0].trim();
                a.lines().map(|l| if l.starts_with("name=") { format!("name={name}") } else { l.to_string() }).collect::<Vec<_>>().join("\n") + "\n"
            }),
            wifi_conf: sys.vfs.read_string("/system/config/wifi.conf").ok(),
            volume: opt.volume.clone(),
            esp_volume: opt.esp.clone(),
            give: self.give,
            only_ghost: self.checks[2],
            keep: if matches!(opt.target, Target::Replace) { self.keep_items.clone() } else { Vec::new() },
            drop_recovery: self.checks[3] && self.recovery_bytes > 0,
            layouts,
        };
        crate::klog!("install: starting on disk{}", opt.disk_id);
        // the steps write gigabytes' worth of disk structures: a background task, so the
        // desktop (and this page's progress) keeps going
        let progress = Arc::new(Mutex::new(Progress::default()));
        let shared = progress.clone();
        crate::task::spawn("installer", move || {
            let mut job = Job::new(plan);
            let moved = shared.clone();
            loop {
                let r = job.run_step(&mut |done, total| moved.lock().moved = Some((done, total)));
                let mut p = shared.lock();
                if p.step != job.step() {
                    p.moved = None; // a long step's figures belong to that step
                }
                p.step = job.step();
                p.log = job.log.clone();
                match r {
                    Err(e) => {
                        p.error = Some(e);
                        break;
                    }
                    Ok(()) if job.done() => {
                        p.done = true;
                        break;
                    }
                    Ok(()) => {}
                }
                drop(p);
                crate::task::yield_now();
            }
        });
        self.logged_step = usize::MAX;
        self.job = Some(progress);
    }

    fn act(&mut self, i: usize, delta: i32) {
        let Some(&(_, kind)) = self.fields.get(i) else { return };
        match kind {
            FieldKind::Setting(key) => {
                let Some(d) = settings::def(key) else { return };
                let v = settings::get(key);
                let nv = match d.kind {
                    Kind::Toggle => (v == 0) as i32,
                    Kind::Choice(_) => v + if delta < 0 { -1 } else { 1 },
                    Kind::Slider { step, .. } => v + delta.signum() * step,
                };
                crate::tz::set_setting(key, nv);
            }
            FieldKind::Driver(k) => {
                if let Some(b) = self.drivers_on.get_mut(k) {
                    *b = !*b;
                }
            }
            FieldKind::Disk(k) => {
                if self.disk_sel != Some(k) {
                    self.checks[0] = false;
                    if let Some(so) = self.disk_options.get(k).and_then(|o| o.shrink.as_ref()) {
                        self.give = so.default_give();
                    }
                }
                self.disk_sel = Some(k);
            }
            FieldKind::Check(k) => self.checks[k] = !self.checks[k],
            FieldKind::EditParts => self.open_editor(),
            FieldKind::Keep(k) => {
                if let Some(i) = self.keep_items.get_mut(k) {
                    i.keep = !i.keep;
                    self.checks[0] = false; // what it confirms just changed
                }
            }
            FieldKind::Text(_) => {}
        }
    }

    /// Set the clock to the chosen local date and time (in the chosen time zone).
    fn apply_time(&mut self) {
        let (y, mo, d) = self.date;
        crate::drivers::rtc::set_utc(crate::drivers::rtc::local_to_utc(y, mo, d, self.hour, self.minute, 0));
        // a typed time stays put: internet time would replace it using a zone that may be wrong
        settings::set("ntp", 0);
        self.time_edited = false;
    }

    /// Change the chosen time by `dh` hours and `dm` minutes (wrapping, the date stays).
    fn bump_time(&mut self, dh: i32, dm: i32) {
        self.hour = (self.hour as i32 + dh).rem_euclid(24) as u32;
        self.minute = (self.minute as i32 + dm).rem_euclid(60) as u32;
        self.time_edited = true;
    }

    /// The date and time page: a sentence with the time GH.OS.T will use, a month calendar to
    /// pick the day, an hour and minute to step or scroll, and whether Windows is on this PC.
    fn draw_datetime(&mut self, cv: &mut Canvas, th: &Theme, x: i32, y: &mut i32, w: i32) {
        let now = crate::ui::local_time();
        if !self.time_edited {
            self.date = (now.year as i64, now.month, now.day);
            self.hour = now.hour;
            self.minute = now.minute;
            if !self.cal_moved {
                self.cal = (now.year as i64, now.month);
            }
        }
        let h24 = settings::on("tray_24h");
        let (yy, mm, dd) = self.date;
        let clock = if h24 {
            format!("{:02}:{:02}", self.hour, self.minute)
        } else {
            format!("{}:{:02} {}", (self.hour + 11) % 12 + 1, self.minute, if self.hour < 12 { "AM" } else { "PM" })
        };
        let sentence = format!("{}, {} {} {}, {}", WEEKDAYS[weekday(yy, mm, dd)], dd, MONTHS[(mm as usize).clamp(1, 12) - 1], yy, clock);
        font::draw_fit(cv, x, *y, &sentence, th.text, Style::Title, w);
        *y += 36;
        let note = if self.time_edited { "You changed this: GH.OS.T sets its clock to it when you press Next." } else { "From this PC's clock. If it's wrong, pick the right day and time below." };
        font::draw_fit(cv, x, *y, note, th.faint, Style::Body, w);
        *y += 34;

        // ---- calendar
        let cell = 40;
        let cw = cell * 7;
        let top = *y;
        let (cy, cm) = self.cal;
        for (tag, r, label) in [(T_CAL_PREV, Rect::new(x, top, 32, 32), "<"), (T_CAL_NEXT, Rect::new(x + cw - 36, top, 32, 32), ">")] {
            self.hits.add(r, tag);
            cv.round_rect(r, 8, if self.hover == Some(tag) { th.hover } else { th.surface2 }, 255);
            font::draw_center(cv, r.x, r.w, r.y + 7, label, th.text, Style::Bold);
        }
        font::draw_center(cv, x, cw, top + 7, &format!("{} {}", MONTHS[(cm as usize).clamp(1, 12) - 1], cy), th.text, Style::Bold);
        let sunday_first = settings::get("date_format") == 2;
        let names = if sunday_first { ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"] } else { ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"] };
        for (k, n) in names.iter().enumerate() {
            font::draw_center(cv, x + k as i32 * cell, cell - 4, top + 44, n, th.faint, Style::Small);
        }
        let first = weekday(cy, cm, 1);
        let offset = if sunday_first { first } else { (first + 6) % 7 };
        for day in 1..=days_in_month(cy, cm) {
            let k = offset + day as usize - 1;
            let r = Rect::new(x + (k % 7) as i32 * cell, top + 66 + (k / 7) as i32 * cell, cell - 4, cell - 4);
            let tag = T_DAY + day;
            self.hits.add(r, tag);
            let chosen = (cy, cm, day) == self.date;
            let today = (cy, cm, day) == (now.year as i64, now.month, now.day);
            if chosen {
                cv.round_rect(r, 8, th.accent, 255);
            } else if self.hover == Some(tag) {
                cv.round_rect(r, 8, th.hover, 255);
            } else if today {
                cv.round_stroke(r, 8, th.accent, 160);
            }
            font::draw_center(cv, r.x, r.w, r.y + (r.h - 16) / 2, &day.to_string(), if chosen { th.on_accent } else { th.text }, Style::Body);
        }

        // ---- clock: hour and minute, stepped with the arrows or the scroll wheel
        let cx = x + cw + 56;
        font::draw(cv, cx, top + 7, "Time", th.text, Style::Bold);
        let shown_hour = if h24 { self.hour } else { (self.hour + 11) % 12 + 1 };
        for (k, (value, up, down, boxtag)) in [(shown_hour, T_HOUR_UP, T_HOUR_DOWN, T_HOUR_BOX), (self.minute, T_MIN_UP, T_MIN_DOWN, T_MIN_BOX)].into_iter().enumerate() {
            let bx = cx + k as i32 * 96;
            let up_r = Rect::new(bx, top + 44, 76, 28);
            let box_r = Rect::new(bx, top + 76, 76, 60);
            let down_r = Rect::new(bx, top + 140, 76, 28);
            for (tag, r, plus) in [(up, up_r, true), (down, down_r, false)] {
                self.hits.add(r, tag);
                cv.round_rect(r, 8, if self.hover == Some(tag) { th.hover } else { th.surface2 }, 255);
                // drawn, not typed: the font's minus is too small to see
                let (mx, my) = (r.x + r.w / 2, r.y + r.h / 2);
                cv.fill(Rect::new(mx - 6, my - 1, 12, 2), th.text);
                if plus {
                    cv.fill(Rect::new(mx - 1, my - 6, 2, 12), th.text);
                }
            }
            self.hits.add(box_r, boxtag);
            cv.round_rect(box_r, 10, th.surface2, 255);
            cv.round_stroke(box_r, 10, if self.hover == Some(boxtag) { th.accent } else { th.border }, 255);
            font::draw_center(cv, box_r.x, box_r.w, box_r.y + 16, &format!("{value:02}"), th.text, Style::Title);
            if k == 0 {
                font::draw(cv, bx + 82, box_r.y + 16, ":", th.text, Style::Title);
            }
        }
        if !h24 {
            let r = Rect::new(cx + 196, top + 90, 64, 32);
            self.hits.add(r, T_AMPM);
            cv.round_rect(r, 16, if self.hover == Some(T_AMPM) { th.hover } else { th.surface2 }, 255);
            font::draw_center(cv, r.x, r.w, r.y + 7, if self.hour < 12 { "AM" } else { "PM" }, th.text, Style::Bold);
        }
        font::draw_wrapped(cv, cx, top + 182, "Click + or -, or scroll over the hours or minutes.", th.faint, Style::Small, (w - cw - 56).max(160));
        *y = top + 66 + 6 * cell + 14;

        // ---- Windows on this PC? (it keeps local time in the hardware clock)
        font::draw(cv, x, *y, "Is Windows also on this PC?", th.text, Style::Bold);
        let on = settings::on("rtc_local");
        for (k, (tag, label, chosen)) in [(T_WIN_YES, "Yes", on), (T_WIN_NO, "No", !on)].into_iter().enumerate() {
            let r = Rect::new(x + 260 + k as i32 * 84, *y - 6, 76, 32);
            self.hits.add(r, tag);
            cv.round_rect(r, 16, if chosen { th.accent } else if self.hover == Some(tag) { th.hover } else { th.surface2 }, 255);
            font::draw_center(cv, r.x, r.w, r.y + 7, label, if chosen { th.on_accent } else { th.text }, Style::Bold);
        }
        *y += 34;
        let why = match self.windows_found {
            Some(true) => "Windows was found on this PC. Windows keeps the hardware clock in local time, so GH.OS.T does the same and both show the right time.",
            _ => "No Windows found on this PC, so the hardware clock keeps universal time (UTC), like Linux and macOS. Choose Yes if Windows is on another drive.",
        };
        *y += font::draw_wrapped(cv, x, *y, why, th.faint, Style::Body, w) + 18;
    }

    // ------------------------------------------------------------------ drawing helpers

    fn focus_ring(&self, cv: &mut Canvas, th: &Theme, r: Rect, idx: usize) {
        if idx == self.focus {
            cv.round_stroke(r.inset(-3), th.radius.min(8) + 3, th.accent, 255);
        }
    }

    fn setting_row(&mut self, cv: &mut Canvas, th: &Theme, x: i32, y: &mut i32, w: i32, key: &'static str) {
        let Some(d) = settings::def(key) else { return };
        let idx = self.fields.len();
        let row = Rect::new(x, *y, w, 58);
        self.fields.push((row, FieldKind::Setting(key)));
        self.hits.add(row, T_FIELD + idx as u32);
        cv.round_rect(row, th.radius.min(8), th.surface2, 255);
        self.focus_ring(cv, th, row, idx);
        font::draw(cv, row.x + 18, row.y + 10, d.label, th.text, Style::Bold);
        let sub = if !d.live { "Coming soon - stored for later" } else if d.desc.is_empty() { "" } else { d.desc };
        font::draw_fit(cv, row.x + 18, row.y + 32, sub, th.faint, Style::Body, row.w - 360);
        let v = settings::get(key);
        let base = T_PART + idx as u32 * 4;
        match d.kind {
            Kind::Toggle => {
                widgets::toggle(cv, th, Rect::new(row.right() - 70, row.y, 50, row.h), v != 0, true);
            }
            _ => {
                let cr = Rect::new(row.right() - 300, row.y + 12, 280, 34);
                let (p, n) = widgets::choice(cv, th, cr, &settings::value_label(d, v), true);
                self.hits.add(p, base + 1);
                self.hits.add(n, base + 2);
            }
        }
        *y += 66;
    }

    fn text_row(&mut self, cv: &mut Canvas, th: &Theme, sys: &Sys, x: i32, y: &mut i32, w: i32, label: &str, which: usize, secret: bool) {
        let idx = self.fields.len();
        font::draw(cv, x, *y, label, th.dim, Style::Body);
        let r = Rect::new(x, *y + 22, w.min(520), 40);
        self.fields.push((r, FieldKind::Text(which)));
        self.hits.add(r, T_FIELD + idx as u32);
        let shown = if secret { "*".repeat(self.text[which].chars().count()) } else { self.text[which].clone() };
        widgets::text_field(cv, th, r, &shown, if secret { "optional" } else { "" }, idx == self.focus, sys.blink);
        *y += 80;
    }

    /// How much GH.OS.T gets when a partition is shrunk: a bar split between the partition and
    /// GH.OS.T (click to set), with - and + (and the mouse wheel). Returns the y below it.
    fn draw_give(&mut self, cv: &mut Canvas, th: &Theme, x: i32, y: i32, w: i32, so: &ShrinkOpt) -> i32 {
        self.give = self.give.clamp(install::MIN_BYTES, so.max_give);
        let bw = 34;
        let down = Rect::new(x, y + 6, bw, 30);
        let up = Rect::new(x + w - bw, y + 6, bw, 30);
        let bar = Rect::new(down.right() + 10, y + 6, up.x - down.right() - 20, 30);
        for (r, t, plus) in [(down, T_GIVE_DOWN, false), (up, T_GIVE_UP, true)] {
            cv.round_rect(r, 6, if self.hover == Some(t) { th.hover } else { th.surface2 }, 255);
            cv.round_stroke(r, 6, th.border, 255);
            let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
            cv.fill(Rect::new(cx - 7, cy - 1, 14, 3), th.text);
            if plus {
                cv.fill(Rect::new(cx - 1, cy - 7, 3, 14), th.text);
            }
            self.hits.add(r, t);
        }
        // the partition's part: its files, then the room it keeps; GH.OS.T's part on the right
        let px = |b: u64| (b as f64 / so.size as f64 * bar.w as f64) as i32;
        cv.round_rect(bar, 6, th.surface2, 255);
        let keep = so.size - self.give;
        let used_w = px(so.used).max(2);
        cv.fill(Rect::new(bar.x, bar.y, used_w, bar.h), blend(th.surface2, th.dim, 120));
        let ghost = Rect::new(bar.x + px(keep), bar.y, bar.w - px(keep), bar.h);
        cv.round_rect(ghost, 6, th.accent, 255);
        cv.round_stroke(bar, 6, th.border, 255);
        let left = format!("{} {}", so.name, crate::fs::human_size(keep));
        font::draw_fit(cv, bar.x + 10, bar.y + 7, &left, th.text, Style::Body, px(keep) - 16);
        let right = format!("GH.OS.T {}", crate::fs::human_size(self.give));
        let rw = font::width(&right, Style::Bold);
        if rw + 16 < ghost.w {
            font::draw(cv, ghost.right() - rw - 10, ghost.y + 7, &right, th.on_accent, Style::Bold);
        }
        self.hits.add(bar, T_GIVE_BAR);
        // what the bar can't say
        let note = format!("Click the bar, or use - and + or the mouse wheel: GH.OS.T can get {} to {}.", crate::fs::human_size(install::MIN_BYTES), crate::fs::human_size(so.max_give));
        font::draw_fit(cv, x, bar.bottom() + 8, &note, th.faint, Style::Body, w);
        bar.bottom() + 30
    }

    /// Change GH.OS.T's share by `steps` (the selected option's step size).
    fn bump_give(&mut self, steps: i32) {
        let Some(so) = self.disk_sel.and_then(|s| self.disk_options.get(s)).and_then(|o| o.shrink.clone()) else { return };
        let step = so.step() as i64;
        let g = (self.give as i64 + steps as i64 * step).max(0) as u64 / so.step() * so.step();
        self.give = g.clamp(install::MIN_BYTES, so.max_give);
    }

    /// "What to keep from Windows": each of the user's folders with its size and where it goes,
    /// ticked to keep; Windows' recovery partition; what's deleted.
    fn draw_keep(&mut self, cv: &mut Canvas, th: &Theme, x: i32, y: &mut i32, w: i32) {
        let name = self.disk_sel.and_then(|s| self.disk_options.get(s)).map(|o| o.title.trim_start_matches("Replace Windows on ").to_string()).unwrap_or_default();
        if self.keep_volume.is_none() {
            let p = self.keep_scan.as_ref().map(|s| s.lock().progress).unwrap_or((0, 0));
            win::draw_scanning(cv, th, x, *y, w, &name, p);
            return;
        }
        let h = font::draw_wrapped(cv, x, *y, "Ticked folders move into your GH.OS.T home (on the same drive, so it takes no time and no extra space). Everything else is deleted for good: the Windows folder, programs, their settings, the page file, anything not ticked.", th.dim, Style::Body, w);
        *y += h + 14;
        if self.keep_items.is_empty() {
            font::draw(cv, x, *y, "No files of your own were found on this drive.", th.faint, Style::Body);
            *y += 34;
        }
        let items = self.keep_items.clone();
        for (k, it) in items.iter().enumerate() {
            let idx = self.fields.len();
            let row = Rect::new(x, *y, w, win::item_height(it) - 2);
            self.fields.push((row, FieldKind::Keep(k)));
            self.hits.add(row, T_FIELD + idx as u32);
            win::draw_item(cv, th, row, it);
            self.focus_ring(cv, th, row, idx);
            *y += win::item_height(it);
        }
        *y += 8;
        if self.recovery_bytes > 0 {
            let label = format!("Also delete Windows' recovery partition ({}); {name} gets the space if it's next to it", crate::fs::human_size(self.recovery_bytes));
            self.check_row(cv, th, x, y, &label, 3);
        }
        if let Some(o) = &self.other_windows {
            *y += font::draw_wrapped(cv, x, *y, &format!("{o} has (or may have) Windows too: the start files, boot menu entry and recovery partition stay for it."), th.warn, Style::Body, w) + 8;
        }
        let kept: u64 = self.keep_items.iter().filter(|i| i.keep).map(|i| i.bytes).sum();
        font::draw_fit(cv, x, *y + 4, &format!("Keeping {} of your files.", crate::fs::human_size(kept)), th.faint, Style::Body, w);
        *y += 24;
    }

    fn check_row(&mut self, cv: &mut Canvas, th: &Theme, x: i32, y: &mut i32, label: &str, which: usize) {
        let idx = self.fields.len();
        let r = Rect::new(x, *y, font::width(label, Style::Body) + 46, 32);
        self.fields.push((r, FieldKind::Check(which)));
        self.hits.add(r, T_FIELD + idx as u32);
        let b = Rect::new(r.x + 6, r.y + 7, 18, 18);
        cv.round_stroke(b, 4, if self.checks[which] { th.accent } else { th.dim }, 255);
        if self.checks[which] {
            cv.round_rect(b.inset(3), 2, th.accent, 255);
        }
        font::draw(cv, b.right() + 12, r.y + 7, label, th.text, Style::Body);
        self.focus_ring(cv, th, r, idx);
        *y += 42;
    }
}

impl App for Installer {
    fn id(&self) -> AppId {
        AppId::Installer
    }
    fn default_size(&self) -> (i32, i32) {
        (1280, 820)
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        if self.keep_volume.is_none() {
            if let Some(scan) = &self.keep_scan {
                let mut s = scan.lock();
                if let Some(r) = s.result.take() {
                    match r {
                        Ok(items) => {
                            self.keep_items = items;
                            self.keep_volume = Some(s.volume.clone());
                        }
                        Err(e) => self.error = Some(format!("GH.OS.T couldn't look at the drive: {e}")),
                    }
                }
                drop(s);
                if self.page == P_KEEP {
                    return true;
                }
            }
        }
        let Some(job) = &self.job else { return false };
        if self.finished || self.failed.is_some() {
            return false;
        }
        let (step, done, error) = {
            let p = job.lock();
            (p.step, p.done, p.error.clone())
        };
        if step != self.logged_step && !done && error.is_none() {
            // the log on the stick before each step, so a step that takes the machine down
            // (the firmware's boot menu entry) is still on record
            self.logged_step = step;
            if self.job_target.as_ref().is_some_and(|t| step == install::boot_menu_step(t)) {
                crate::klog!("install: asking the firmware to add GH.OS.T to its boot menu");
            }
            crate::hwreport::installer_logs(sys, "boot-log.txt", crate::syslog::text().as_bytes());
        }
        if done {
            self.finished = true;
            volumes::mark_dirty();
            sys.notify("GH.OS.T is installed", "Remove the installation media and restart.", Level::Success);
            crate::hwreport::installer_logs(sys, "boot-log.txt", crate::syslog::text().as_bytes());
        } else if let Some(e) = error {
            crate::klog!("install: failed: {e}");
            self.failed = Some(e);
            crate::hwreport::installer_logs(sys, "boot-log.txt", crate::syslog::text().as_bytes());
        }
        true
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        self.fields.clear();
        cv.fill(r, th.surface);
        // ---- step rail
        let rail = Rect::new(r.x, r.y, 280, r.h);
        cv.fill(rail, th.bg);
        icons::draw(cv, Icon::Ghost, Rect::new(rail.x + 28, rail.y + 28, 40, 40), th.accent);
        font::draw(cv, rail.x + 80, rail.y + 30, "GH.OS.T", th.text, Style::Title);
        font::draw(cv, rail.x + 80, rail.y + 54, "Setup", th.dim, Style::Body);
        let replacing = self.replacing();
        let mut row = 0;
        for (i, p) in PAGES.iter().enumerate() {
            if i == P_KEEP && !replacing {
                continue;
            }
            let y = rail.y + 110 + row * 46;
            row += 1;
            let done = i < self.page;
            let cur = i == self.page;
            let (cx, cy) = ((rail.x + 40) as f32, (y + 14) as f32);
            if done {
                cv.circle(cx, cy, 11.0, th.accent, 255);
                cv.line(cx - 5.0, cy, cx - 1.0, cy + 4.0, 1.8, th.on_accent);
                cv.line(cx - 1.0, cy + 4.0, cx + 5.0, cy - 4.0, 1.8, th.on_accent);
            } else {
                cv.ring(cx, cy, 10.0, 1.6, if cur { th.accent } else { th.faint });
                if cur {
                    cv.circle(cx, cy, 5.0, th.accent, 255);
                }
            }
            if i + 1 < PAGES.len() {
                cv.vline(rail.x + 40, y + 27, 20, if done { th.accent } else { th.faint });
            }
            font::draw(cv, rail.x + 64, y + 5, p, if cur { th.text } else if done { th.dim } else { th.faint }, if cur { Style::Bold } else { Style::Body });
        }
        font::draw(cv, rail.x + 28, rail.bottom() - 40, "Works completely offline", th.faint, Style::Body);
        cv.vline(rail.right(), rail.y, rail.h, th.border);

        // ---- page
        let x = rail.right() + 48;
        let w = (r.right() - x - 48).min(860);
        let mut y = r.y + 40;
        let title = match self.page {
            P_WELCOME => "Welcome to GH.OS.T",
            P_REGION => "Date & time",
            P_ACCOUNT => "Your account",
            P_LOOK => "Look & feel",
            P_DRIVERS => "Drivers & security",
            P_DISK if self.editing => "Edit partitions",
            P_DISK => "Where should GH.OS.T go?",
            P_KEEP => "What to keep from Windows",
            P_SUMMARY => "Ready to install",
            _ => if self.finished { "All done" } else if self.failed.is_some() { "Installation stopped" } else { "Installing" },
        };
        font::draw_fit(cv, x, y, title, th.text, Style::Huge, r.right() - x - 24);
        y += 58;
        let view = Rect::new(x - 8, y - 4, r.right() - x, r.bottom() - 90 - y);
        let old = cv.set_clip(view.intersect(&cv.clip()));
        let top = y;
        y -= self.scroll;
        match self.page {
            P_WELCOME => {
                for line in [
                    "This wizard sets up GH.OS.T on this computer. Nothing is changed until the very last step,",
                    "and you can go back at any time before then.",
                    "",
                    "You'll set the date and time, an account, the look, drivers and Watchdog protection,",
                    "and then where to install: next to another system, in a folder on a drive you use, or on a whole disk.",
                    "",
                    "Keyboard: Tab moves between options, arrows change them, Space toggles, Enter continues.",
                ] {
                    font::draw(cv, x, y, line, th.dim, Style::Body);
                    y += 24;
                }
                y += 20;
                let (u, t) = crate::heap::stats();
                let info = format!(
                    "{}  ·  {} RAM  ·  {} disk(s) found  ·  system image {} KiB",
                    crate::boot_info().cpu,
                    crate::fs::human_size(crate::boot_info().total_ram),
                    volumes::disks().len(),
                    crate::bootmedia::payload().map(|p| p.len() / 1024).unwrap_or(0)
                );
                let _ = (u, t);
                font::draw_fit(cv, x, y, &info, th.faint, Style::Body, w);
            }
            P_REGION => {
                self.draw_datetime(cv, th, x, &mut y, w);
                for k in ["timezone", "date_format", "tray_24h"] {
                    self.setting_row(cv, th, x, &mut y, w, k);
                }
                font::draw_wrapped(
                    cv,
                    x,
                    y + 4,
                    "The time zone is optional: it's only needed for daylight saving changes and for setting the time from the internet later.",
                    th.faint,
                    Style::Body,
                    w,
                );
            }
            P_ACCOUNT => {
                self.text_row(cv, th, sys, x, &mut y, w, "User name", 0, false);
                self.text_row(cv, th, sys, x, &mut y, w, "Password (leave empty for no password)", 1, true);
                self.text_row(cv, th, sys, x, &mut y, w, "Confirm password", 2, true);
                let msg = if self.text[1].is_empty() && self.preset_account.is_some() {
                    "This account came with the installation media: its password is kept. Type a new password to replace it."
                } else if self.text[1].is_empty() {
                    "No password: GH.OS.T will start straight to the desktop."
                } else {
                    "GH.OS.T will show a lock screen at startup. The password is stored only as a salted hash."
                };
                font::draw_wrapped(cv, x, y, msg, th.faint, Style::Body, w);
            }
            P_LOOK => {
                for k in ["accent", "wallpaper", "transparency", "glow", "corners", "taskbar_align"] {
                    self.setting_row(cv, th, x, &mut y, w, k);
                }
                font::draw(cv, x, y + 4, "Changes preview live behind this window.", th.faint, Style::Body);
            }
            P_DRIVERS => {
                font::draw(cv, x, y, "Drivers", th.accent, Style::Bold);
                y += 30;
                let names: Vec<(&'static str, &'static str, bool)> =
                    sys.drivers.entries.iter().map(|e| (e.driver.manifest().name, e.driver.manifest().description, e.driver.manifest().essential)).collect();
                for (k, (name, desc, essential)) in names.into_iter().enumerate() {
                    let idx = self.fields.len();
                    let row = Rect::new(x, y, w, 46);
                    self.fields.push((row, FieldKind::Driver(k)));
                    self.hits.add(row, T_FIELD + idx as u32);
                    cv.round_rect(row, th.radius.min(8), th.surface2, 255);
                    self.focus_ring(cv, th, row, idx);
                    font::draw(cv, row.x + 16, row.y + 6, name, th.text, Style::Bold);
                    let d = if essential { format!("{desc}  (essential)") } else { desc.to_string() };
                    font::draw_fit(cv, row.x + 16, row.y + 25, &d, th.faint, Style::Body, row.w - 110);
                    widgets::toggle(cv, th, Rect::new(row.right() - 64, row.y, 50, row.h), self.drivers_on[k], true);
                    y += 52;
                }
                y += 10;
                font::draw(cv, x, y, "Watchdog", th.accent, Style::Bold);
                y += 30;
                for k in ["wd_enabled", "wd_sensitivity", "wd_action", "automount"] {
                    self.setting_row(cv, th, x, &mut y, w, k);
                }
            }
            P_DISK if self.editing => {
                if let Some(e) = &mut self.editor {
                    y = e.draw(cv, th, x, y, w);
                }
            }
            P_DISK => {
                if self.disk_options.is_empty() {
                    let h = font::draw_wrapped(cv, x, y, "No usable disk was found (at least 2 GiB, not the installation media).", th.warn, Style::Body, w);
                    font::draw_wrapped(cv, x, y + h + 4, "SATA, NVMe and USB disks are supported.", th.faint, Style::Body, w);
                }
                let opts = self.disk_options.clone();
                for (k, o) in opts.iter().enumerate() {
                    let idx = self.fields.len();
                    let row = Rect::new(x, y, w, 70);
                    self.fields.push((row, FieldKind::Disk(k)));
                    self.hits.add(row, T_FIELD + idx as u32);
                    let sel = self.disk_sel == Some(k);
                    cv.round_rect(row, th.radius.min(8), if sel { blend(th.surface2, th.accent, 40) } else { th.surface2 }, 255);
                    cv.round_stroke(row, th.radius.min(8), if sel { th.accent } else { th.border }, 255);
                    self.focus_ring(cv, th, row, idx);
                    let (cx, cy) = ((row.x + 26) as f32, (row.y + 35) as f32);
                    cv.ring(cx, cy, 9.0, 1.6, if sel { th.accent } else { th.dim });
                    if sel {
                        cv.circle(cx, cy, 4.5, th.accent, 255);
                    }
                    let icon = match o.target {
                        Target::Folder => Icon::Folder,
                        _ => Icon::Disk,
                    };
                    let destructive = o.erase || matches!(o.target, Target::Replace);
                    icons::draw(cv, icon, Rect::new(row.x + 50, row.y + 22, 26, 26), if o.blocked.is_some() { th.faint } else if destructive { th.warn } else { th.accent });
                    font::draw_fit(cv, row.x + 90, row.y + 13, &o.title, if o.blocked.is_some() { th.dim } else { th.text }, Style::Bold, row.w - 110);
                    let detail = match (&o.shrink, &o.blocked) {
                        (Some(so), None) if sel => format!("{} keeps {} ({} of files); GH.OS.T gets {}. Files on {} stay.", so.name, crate::fs::human_size(so.size - self.give.min(so.max_give)), crate::fs::human_size(so.used), crate::fs::human_size(self.give.min(so.max_give)), so.name),
                        (Some(so), None) => format!("{} keeps its files ({}); GH.OS.T can get up to {}.", so.name, crate::fs::human_size(so.used), crate::fs::human_size(so.max_give)),
                        _ => o.detail.clone(),
                    };
                    font::draw_fit(cv, row.x + 90, row.y + 38, &detail, if destructive || o.blocked.is_some() { th.warn } else { th.dim }, Style::Body, row.w - 110);
                    y += 80;
                    if let (true, Some(so), None) = (sel, &o.shrink, &o.blocked) {
                        y = self.draw_give(cv, th, x + 40, y - 6, w - 40, so) + 8;
                    }
                }
                let idx = self.fields.len();
                let label = if self.editor.as_ref().is_some_and(|e| e.ghost_disk().is_some()) { "Change your partition plan..." } else { "Edit partitions..." };
                let eb = Rect::new(x, y + 2, font::width(label, Style::Bold) + 40, 36);
                self.fields.push((eb, FieldKind::EditParts));
                self.hits.add(eb, T_FIELD + idx as u32);
                widgets::button(cv, th, eb, label, false, self.hover == Some(T_FIELD + idx as u32));
                self.focus_ring(cv, th, eb, idx);
                font::draw_fit(cv, eb.right() + 14, eb.y + 10, "Shrink, delete and make partitions yourself, and choose where GH.OS.T goes.", th.dim, Style::Body, w - eb.w - 14);
                y += 54;
                self.check_row(cv, th, x, &mut y, "Start GH.OS.T by default when the computer turns on", 1);
                if self.checks[1] && !self.other_os.is_empty() {
                    let label = format!("Only GH.OS.T: take {} out of the boot order", self.other_os.join(", "));
                    self.check_row(cv, th, x + 30, &mut y, &label, 2);
                }
                font::draw_wrapped(cv, x, y + 4, "'Alongside' uses unallocated space; 'into a folder' leaves the drive's partitions and files as they are.", th.faint, Style::Body, w);
            }
            P_KEEP => self.draw_keep(cv, th, x, &mut y, w),
            P_SUMMARY => {
                let opt = self.disk_sel.and_then(|s| self.disk_options.get(s)).cloned();
                let enabled = self.drivers_on.iter().filter(|b| **b).count();
                let rows = [
                    ("Install to", opt.as_ref().map(|o| o.title.clone()).unwrap_or_default()),
                    ("Account", format!("{}{}", self.text[0], if self.text[1].is_empty() { "  (no password)" } else { "  (password protected)" })),
                    ("Date & time", {
                        let t = crate::ui::local_time();
                        format!("{} {:02}:{:02}  ({})", crate::ui::format_date(&t), t.hour, t.minute, crate::tz::current_label())
                    }),
                    ("Look", format!("{}, {}", settings::ACCENTS[settings::get("accent") as usize % settings::ACCENTS.len()].0, crate::gfx::wallpaper::NAMES[settings::get("wallpaper") as usize % crate::gfx::wallpaper::NAMES.len()])),
                    ("Drivers", format!("{enabled} of {} enabled", self.drivers_on.len())),
                    ("Watchdog", if settings::on("wd_enabled") { settings::value_label(settings::def("wd_sensitivity").unwrap(), settings::get("wd_sensitivity")) } else { "off".to_string() }),
                    ("Boot menu", match (self.checks[1], self.checks[2] && !self.other_os.is_empty()) {
                        _ if self.replacing() && self.other_windows.is_none() => "Only GH.OS.T starts (Windows' entry is deleted)".to_string(),
                        (true, true) => format!("Only GH.OS.T starts ({} stays on the disk)", self.other_os.join(", ")),
                        (true, false) => "GH.OS.T starts by default".to_string(),
                        _ => "Added to the firmware boot menu".to_string(),
                    }),
                ];
                let mut rows = Vec::from(rows);
                if self.replacing() {
                    let kept: Vec<&crate::winremove::Item> = self.keep_items.iter().filter(|i| i.keep).collect();
                    let bytes: u64 = kept.iter().map(|i| i.bytes).sum();
                    rows.insert(1, ("Keeping", if kept.is_empty() { "nothing from Windows".to_string() } else { format!("{} in {} item(s) from Windows", crate::fs::human_size(bytes), kept.len()) }));
                }
                for (a, b) in rows {
                    font::draw(cv, x, y, a, th.dim, Style::Body);
                    font::draw_fit(cv, x + 180, y, &b, th.text, Style::Body, w - 180);
                    y += 30;
                }
                y += 16;
                if let Some(o) = opt.as_ref().filter(|o| matches!(o.target, Target::Replace)) {
                    let warn = Rect::new(x, y, w, 72);
                    cv.round_rect(warn, th.radius.min(8), blend(th.surface2, th.bad, 40), 255);
                    icons::draw(cv, Icon::Shield, Rect::new(warn.x + 14, warn.y + 23, 26, 26), th.bad);
                    let name = o.title.trim_start_matches("Replace Windows on ").to_string();
                    let text = format!("Windows is deleted from {name}, with every file you didn't tick{}. This can't be undone: back up anything important first.", if self.checks[3] && self.recovery_bytes > 0 { " and the recovery partition" } else { "" });
                    font::draw_wrapped(cv, warn.x + 52, warn.y + 14, &text, th.text, Style::Body, warn.w - 72);
                    y += 86;
                    self.check_row(cv, th, x, &mut y, "I understand that Windows and the files I didn't keep will be deleted", 0);
                }
                if let Some(o) = &opt {
                    if let Some(so) = &o.shrink {
                        let note = Rect::new(x, y, w, 52);
                        cv.round_rect(note, th.radius.min(8), blend(th.surface2, th.warn, 30), 255);
                        icons::draw(cv, Icon::Shield, Rect::new(note.x + 14, note.y + 13, 26, 26), th.warn);
                        let text = format!("{} is shrunk to {}: files past that point are moved first. Back up anything important before you start.", so.name, crate::fs::human_size(so.size - self.give));
                        font::draw_fit(cv, note.x + 52, note.y + 16, &text, th.text, Style::Body, note.w - 64);
                        y += 66;
                    }
                    if matches!(o.target, Target::Custom) {
                        font::draw(cv, x, y, "Your partition plan", th.accent, Style::Bold);
                        y += 26;
                        let planned = self.editor.as_ref().map(|e| e.changed()).unwrap_or_default();
                        for l in &planned {
                            for c in l.changes() {
                                let t = if planned.len() > 1 { format!("- {}: {c}", l.name) } else { format!("- {c}") };
                                y += font::draw_wrapped(cv, x, y, &t, th.text, Style::Body, w) + 4;
                            }
                        }
                        y += 10;
                        if o.erase {
                            self.check_row(cv, th, x, &mut y, "I understand that everything in the deleted partitions will be gone", 0);
                        } else {
                            y += font::draw_wrapped(cv, x, y, "Partitions that get smaller keep their files. Back up anything important before you start.", th.warn, Style::Body, w) + 8;
                        }
                    } else if o.erase {
                        let warn = Rect::new(x, y, w, 52);
                        cv.round_rect(warn, th.radius.min(8), blend(th.surface2, th.bad, 40), 255);
                        icons::draw(cv, Icon::Shield, Rect::new(warn.x + 14, warn.y + 13, 26, 26), th.bad);
                        font::draw_fit(cv, warn.x + 52, warn.y + 16, &o.detail, th.text, Style::Body, warn.w - 64);
                        y += 66;
                        self.check_row(cv, th, x, &mut y, "I understand that everything on this disk will be erased", 0);
                    }
                }
            }
            _ => {
                let (job_step, moved) = self.job.as_ref().map(|j| {
                    let p = j.lock();
                    (p.step, p.moved)
                }).unwrap_or((0, None));
                let steps = self.job_target.as_ref().map(install::steps).unwrap_or(install::STEPS);
                for (i, s) in steps.iter().enumerate() {
                    let working = match moved {
                        Some((d, t)) if t > 0 => format!("working... {} of {}", crate::fs::human_size(d), crate::fs::human_size(t)),
                        _ => "working...".to_string(),
                    };
                    let (c, mark) = if i < job_step {
                        (th.ok, "done".to_string())
                    } else if i == job_step && self.failed.is_some() {
                        (th.bad, "failed".to_string())
                    } else if i == job_step && !self.finished {
                        (th.accent, working)
                    } else {
                        (th.faint, String::new())
                    };
                    font::draw(cv, x, y, s, if i <= job_step { th.text } else { th.faint }, Style::Body);
                    font::draw(cv, x + 420, y, &mark, c, Style::Body);
                    y += 30;
                }
                let bar = Rect::new(x, y + 10, w, 10);
                cv.round_rect(bar, 5, th.bg, 255);
                let frac = job_step as f32 / steps.len() as f32;
                cv.round_rect(Rect::new(bar.x, bar.y, (bar.w as f32 * frac) as i32, bar.h), 5, if self.failed.is_some() { th.bad } else { th.accent }, 255);
                y += 44;
                if let Some(e) = &self.failed {
                    font::draw_fit(cv, x, y, &format!("Error: {e}"), th.bad, Style::Bold, w);
                    font::draw_wrapped(cv, x, y + 26, "Nothing else was changed after this step. You can go back and try another option.", th.dim, Style::Body, w);
                } else if self.finished {
                    font::draw_fit(cv, x, y, "GH.OS.T is installed. Remove the installation media, then restart.", th.ok, Style::Bold, w);
                    if let Some(j) = &self.job {
                        for (k, l) in j.lock().log.iter().enumerate() {
                            font::draw_fit(cv, x, y + 28 + k as i32 * 22, l, th.warn, Style::Body, w);
                        }
                    }
                }
            }
        }
        cv.set_clip(old);
        // what a page doesn't fit is scrolled to (y ends below the lists on those pages)
        if matches!(self.page, P_DISK | P_KEEP | P_SUMMARY) {
            let content = y + self.scroll - top + 50;
            let max = (content - view.h).max(0);
            if core::mem::take(&mut self.follow) {
                let f = if self.editing { self.editor.as_ref().and_then(|e| e.focus_rect()) } else { self.fields.get(self.focus).map(|f| f.0) };
                if let Some(f) = f {
                    if f.y < view.y {
                        self.scroll -= view.y - f.y + 8;
                    } else if f.bottom() > view.bottom() {
                        self.scroll += f.bottom() - view.bottom() + 8;
                    }
                }
            }
            self.scroll = self.scroll.clamp(0, max);
            widgets::scrollbar(cv, th, view, self.scroll, content);
            // rows under the title or the footer can't be clicked
            self.hits.add(Rect::new(rail.right(), r.y, r.right() - rail.right(), view.y - r.y), 0);
            self.hits.add(Rect::new(rail.right(), view.bottom(), r.right() - rail.right(), r.bottom() - view.bottom()), 0);
        } else {
            self.scroll = 0;
        }

        // ---- footer
        let fy = r.bottom() - 70;
        cv.hline(rail.right(), fy, r.right() - rail.right(), th.border);
        if let Some(e) = &self.error {
            font::draw_fit(cv, x, fy + 24, e, th.warn, Style::Bold, w - 300);
        }
        let installing = self.page == P_INSTALL && !self.finished && self.failed.is_none();
        let next_label = match self.page {
            P_DISK if self.editing => "Done",
            P_SUMMARY => "Install",
            P_INSTALL if self.finished => "Restart now",
            P_INSTALL => "Please wait",
            _ => "Next",
        };
        let nb = Rect::new(r.right() - 48 - 150, fy + 16, 150, 40);
        self.hits.add(nb, T_NEXT);
        widgets::button(cv, th, nb, next_label, !installing, self.hover == Some(T_NEXT));
        if self.page > 0 && !installing && !self.finished {
            let bb = Rect::new(nb.x - 130, fy + 16, 116, 40);
            self.hits.add(bb, T_BACK);
            widgets::button(cv, th, bb, "Back", false, self.hover == Some(T_BACK));
        }
        if self.focus >= self.fields.len() {
            self.focus = 0;
        }
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        if self.editing {
            // what isn't the title or the footer is the editor's
            let over = match ev {
                Mouse::Down { x, y, .. } | Mouse::Move { x, y, .. } | Mouse::Wheel { x, y, .. } => self.hits.at(x, y).is_some(),
                Mouse::Up { .. } => false,
            };
            if let Some(e) = self.editor.as_mut() {
                match ev {
                    Mouse::Up { .. } => e.up(),
                    Mouse::Move { held: false, .. } => e.up(),
                    _ => {}
                }
                let used = match ev {
                    Mouse::Move { x, y, held } if !over || held => e.moved(x, y),
                    Mouse::Down { x, y, .. } if !over => e.down(x, y),
                    Mouse::Wheel { x, y, lines } if !over => e.wheel(x, y, lines),
                    _ => false,
                };
                self.error = e.error.clone().or(if used { None } else { self.error.take() });
                if used {
                    return true;
                }
            }
        }
        match ev {
            Mouse::Wheel { x, y, lines } => match self.hits.at(x, y).map(|(t, _)| t) {
                Some(T_HOUR_BOX) => {
                    self.bump_time(lines.signum(), 0);
                    true
                }
                Some(T_MIN_BOX) => {
                    self.bump_time(0, lines.signum());
                    true
                }
                Some(T_GIVE_BAR | T_GIVE_UP | T_GIVE_DOWN) => {
                    self.bump_give(-lines.signum());
                    true
                }
                _ if matches!(self.page, P_DISK | P_KEEP | P_SUMMARY) => {
                    self.scroll -= lines * 40;
                    true
                }
                _ => false,
            },
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Down { x, y, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    Some(T_NEXT) if self.editing => {
                        self.finish_editing();
                        true
                    }
                    Some(T_NEXT) => self.key(KeyEvent { key: Key::Enter, mods: Default::default() }, sys),
                    Some(t @ (T_CAL_PREV | T_CAL_NEXT)) => {
                        let (y, m) = self.cal;
                        self.cal = if t == T_CAL_PREV { if m == 1 { (y - 1, 12) } else { (y, m - 1) } } else if m == 12 { (y + 1, 1) } else { (y, m + 1) };
                        self.cal_moved = true;
                        true
                    }
                    Some(t) if (T_DAY + 1..=T_DAY + 31).contains(&t) => {
                        self.date = (self.cal.0, self.cal.1, t - T_DAY);
                        self.time_edited = true;
                        true
                    }
                    Some(T_HOUR_UP) => {
                        self.bump_time(1, 0);
                        true
                    }
                    Some(T_HOUR_DOWN) => {
                        self.bump_time(-1, 0);
                        true
                    }
                    Some(T_MIN_UP) => {
                        self.bump_time(0, 1);
                        true
                    }
                    Some(T_MIN_DOWN) => {
                        self.bump_time(0, -1);
                        true
                    }
                    Some(T_AMPM) => {
                        self.bump_time(12, 0);
                        true
                    }
                    Some(T_GIVE_DOWN) => {
                        self.bump_give(-1);
                        true
                    }
                    Some(T_GIVE_UP) => {
                        self.bump_give(1);
                        true
                    }
                    Some(T_GIVE_BAR) => {
                        // a click puts the split there
                        if let (Some(so), Some((_, r))) = (self.disk_sel.and_then(|s| self.disk_options.get(s)).and_then(|o| o.shrink.clone()), self.hits.at(x, y)) {
                            let frac = ((x - r.x) as f64 / r.w.max(1) as f64).clamp(0.0, 1.0);
                            let keep = (frac * so.size as f64) as u64;
                            self.give = (so.size.saturating_sub(keep) / so.step() * so.step()).clamp(install::MIN_BYTES, so.max_give);
                        }
                        true
                    }
                    Some(t @ (T_WIN_YES | T_WIN_NO)) => {
                        crate::tz::set_setting("rtc_local", (t == T_WIN_YES) as i32);
                        true
                    }
                    Some(T_BACK) if self.editing => {
                        self.editing = false;
                        self.go(P_DISK);
                        true
                    }
                    Some(T_BACK) => {
                        let p = self.prev_page();
                        self.job = None;
                        self.failed = None;
                        self.go(p);
                        true
                    }
                    Some(t) if t >= T_PART => {
                        let i = ((t - T_PART) / 4) as usize;
                        self.focus = i;
                        self.act(i, if (t - T_PART) % 4 == 1 { -1 } else { 1 });
                        true
                    }
                    Some(t) if t >= T_FIELD => {
                        let i = (t - T_FIELD) as usize;
                        self.focus = i;
                        if !matches!(self.fields.get(i).map(|f| f.1), Some(FieldKind::Text(_))) {
                            self.act(i, 1);
                        }
                        true
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        if self.editing {
            self.follow = true;
            if k.key == Key::Escape {
                self.editing = false;
                self.go(P_DISK);
                return true;
            }
            // Enter on a control uses it; "Done" is Ctrl+Enter or the button
            if k.key == Key::Enter && k.mods.ctrl {
                self.finish_editing();
                return true;
            }
            let Some(e) = self.editor.as_mut() else { return false };
            let used = e.key(k.key, k.mods.shift);
            self.error = e.error.clone();
            return used;
        }
        let n = self.fields.len().max(1);
        let focused = self.fields.get(self.focus).map(|f| f.1);
        self.follow = true;
        match k.key {
            Key::Tab if k.mods.shift => self.focus = (self.focus + n - 1) % n,
            Key::Tab | Key::Down => self.focus = (self.focus + 1) % n,
            Key::Up => self.focus = (self.focus + n - 1) % n,
            Key::Left => self.act(self.focus, -1),
            Key::Right => self.act(self.focus, 1),
            Key::Char(' ') if !matches!(focused, Some(FieldKind::Text(_))) => self.act(self.focus, 1),
            Key::Escape if self.page > 0 && self.page < P_INSTALL => {
                let p = self.prev_page();
                self.go(p);
            }
            Key::Enter => {
                if self.page == P_INSTALL {
                    if self.finished {
                        sys.actions.push(Action::Reboot);
                    }
                    return true;
                }
                if let Some(FieldKind::Disk(d)) = focused {
                    if self.disk_sel != Some(d) {
                        self.disk_sel = Some(d);
                        return true;
                    }
                }
                if let Some(FieldKind::EditParts) = focused {
                    self.open_editor();
                    return true;
                }
                self.next(sys);
            }
            key => {
                if let Some(FieldKind::Text(which)) = focused {
                    if which == 3 {
                        self.time_edited = true;
                    }
                    widgets::edit_line(&mut self.text[which], key);
                } else {
                    return false;
                }
            }
        }
        true
    }
}
