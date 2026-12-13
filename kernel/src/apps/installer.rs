//! "Install GH.OS.T": the offline setup wizard.
//! Fully keyboard-driven (Tab / arrows / Space / Enter) because touchpads may not work yet.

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

const PAGES: &[&str] = &["Welcome", "Date & time", "Account", "Look & feel", "Drivers & security", "Disk", "Summary", "Install"];
const P_WELCOME: usize = 0;
const P_REGION: usize = 1;
const P_ACCOUNT: usize = 2;
const P_LOOK: usize = 3;
const P_DRIVERS: usize = 4;
const P_DISK: usize = 5;
const P_SUMMARY: usize = 6;
const P_INSTALL: usize = 7;

const T_BACK: u32 = 1;
const T_NEXT: u32 = 2;
const T_FIELD: u32 = 100;
const T_PART: u32 = 1000;

#[derive(Clone, Copy, PartialEq)]
enum FieldKind {
    Setting(&'static str),
    Text(usize),
    Driver(usize),
    Disk(usize),
    Check(usize),
}

#[derive(Clone)]
struct DiskOption {
    disk_id: u32,
    target: Target,
    title: String,
    detail: String,
    erase: bool,
}

/// What the installation task reports back.
#[derive(Default)]
struct Progress {
    /// The step running now (STEPS.len() when finished).
    step: usize,
    log: Vec<String>,
    done: bool,
    error: Option<String>,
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
    /// account.conf that came with custom media (Settings > Create bootable media).
    preset_account: Option<String>,
    drivers_on: Vec<bool>,
    disk_options: Vec<DiskOption>,
    disk_sel: Option<usize>,
    /// 0 = confirm erase, 1 = make default
    checks: [bool; 2],
    error: Option<String>,
    /// The installation running as a background task (crate::task): its progress.
    job: Option<Arc<Mutex<Progress>>>,
    /// The step whose start was last written to the stick's log.
    logged_step: usize,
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
            preset_account,
            drivers_on: sys.drivers.entries.iter().map(|e| e.state != State::Disabled).collect(),
            disk_options: Vec::new(),
            disk_sel: None,
            checks: [false, true],
            error: None,
            job: None,
            logged_step: usize::MAX,
            finished: false,
            failed: None,
        }
    }

    fn scan_disks(&mut self) {
        // never offer the drive GH.OS.T is running from: an installed system (boot id), the
        // partition the firmware started us from, or the installation stick
        let boot_part = crate::bootmedia::boot_partition();
        let mut boot_disks: Vec<u32> = volumes::volumes()
            .iter()
            .filter(|v| v.is_boot || boot_part.is_some_and(|(start, len)| v.part.start_lba == start && v.part.sectors == len))
            .map(|v| v.disk_id)
            .collect();
        boot_disks.extend(crate::hwreport::installer_stick_disk());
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
                });
            }
            opts.push(DiskOption {
                disk_id: d.id,
                target: Target::WholeDisk,
                title: format!("Erase {name}"),
                detail: format!("Everything on this disk is deleted: {contents}"),
                erase: !vols.is_empty(),
            });
        }
        self.disk_options = opts;
        if self.disk_sel.is_some_and(|s| s >= self.disk_options.len()) {
            self.disk_sel = None;
        }
    }

    fn validate(&mut self) -> bool {
        self.error = match self.page {
            P_ACCOUNT if self.text[0].trim().is_empty() => Some("Choose a user name.".into()),
            P_ACCOUNT if self.text[0].chars().any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')) => {
                Some("Use letters, numbers, '-', '_' or '.' in the user name.".into())
            }
            P_ACCOUNT if self.text[1] != self.text[2] => Some("The passwords don't match.".into()),
            P_REGION if self.time_edited && crate::ui::parse_datetime(&self.text[3]).is_none() => {
                Some("Type the date and time like 2026-12-08 14:30 (24-hour clock).".into())
            }
            P_DISK if self.disk_sel.is_none() => Some("Choose where to install GH.OS.T.".into()),
            P_SUMMARY if self.disk_sel.is_some_and(|s| self.disk_options[s].erase) && !self.checks[0] => {
                Some("Tick the box to confirm that the disk will be erased.".into())
            }
            _ => None,
        };
        self.error.is_none()
    }

    fn go(&mut self, page: usize) {
        self.page = page;
        self.focus = 0;
        self.error = None;
        if page == P_DISK {
            self.scan_disks();
        }
    }

    fn next(&mut self, sys: &mut Sys) {
        if self.page >= P_INSTALL || !self.validate() {
            return;
        }
        if self.page == P_SUMMARY {
            self.start(sys);
        }
        if self.page == P_REGION && self.time_edited {
            self.apply_time();
        }
        self.go(self.page + 1);
    }

    fn start(&mut self, sys: &mut Sys) {
        let Some(opt) = self.disk_sel.and_then(|s| self.disk_options.get(s)).cloned() else { return };
        // Unmount anything we're about to change.
        for v in volumes::volumes().into_iter().filter(|v| v.disk_id == opt.disk_id && v.mount.is_some()) {
            let _ = volumes::unmount(&mut sys.vfs, &v.id);
        }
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
        };
        crate::klog!("install: starting on disk{}", opt.disk_id);
        // the steps write gigabytes' worth of disk structures: a background task, so the
        // desktop (and this page's progress) keeps going
        let progress = Arc::new(Mutex::new(Progress::default()));
        let shared = progress.clone();
        crate::task::spawn("installer", move || {
            let mut job = Job::new(plan);
            loop {
                let r = job.run_step();
                let mut p = shared.lock();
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
            FieldKind::Disk(k) => self.disk_sel = Some(k),
            FieldKind::Check(k) => self.checks[k] = !self.checks[k],
            FieldKind::Text(_) => {}
        }
    }

    /// Set the clock to the typed local date and time (in the chosen time zone).
    fn apply_time(&mut self) {
        let Some((y, mo, d, h, mi, se)) = crate::ui::parse_datetime(&self.text[3]) else { return };
        crate::drivers::rtc::set_utc(crate::drivers::rtc::local_to_utc(y, mo, d, h, mi, se));
        // a typed time stays put: internet time would replace it using a zone that may be wrong
        settings::set("ntp", 0);
        self.time_edited = false;
    }

    fn draw_clock(&mut self, cv: &mut Canvas, th: &Theme, sys: &Sys, x: i32, y: &mut i32, w: i32) {
        font::draw(cv, x, *y, "Date and time", th.accent, Style::Bold);
        *y += 26;
        if !self.time_edited {
            let t = crate::ui::local_time();
            self.text[3] = format!("{}-{:02}-{:02} {:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute);
        }
        let idx = self.fields.len();
        let r = Rect::new(x, *y, w.min(360), 40);
        self.fields.push((r, FieldKind::Text(3)));
        self.hits.add(r, T_FIELD + idx as u32);
        widgets::text_field(cv, th, r, &self.text[3], "2026-12-08 14:30", idx == self.focus, sys.blink);
        *y += 50;
        let hint = if self.time_edited {
            "This time is set when you press Next. Year-month-day, then hour:minute on a 24-hour clock."
        } else {
            "If this is wrong, type the correct date and time (year-month-day hour:minute, 24-hour clock)."
        };
        *y += font::draw_wrapped(cv, x, *y, hint, th.faint, Style::Body, w) + 18;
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
            if step == install::BOOT_MENU_STEP {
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
        for (i, p) in PAGES.iter().enumerate() {
            let y = rail.y + 110 + i as i32 * 46;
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
            P_DISK => "Where should GH.OS.T go?",
            P_SUMMARY => "Ready to install",
            _ => if self.finished { "All done" } else if self.failed.is_some() { "Installation stopped" } else { "Installing" },
        };
        font::draw_fit(cv, x, y, title, th.text, Style::Huge, r.right() - x - 24);
        y += 58;
        let old = cv.set_clip(Rect::new(x - 8, y - 4, r.right() - x, r.bottom() - 90 - y).intersect(&cv.clip()));
        match self.page {
            P_WELCOME => {
                for line in [
                    "This wizard sets up GH.OS.T on this computer. Nothing is changed until the very last step,",
                    "and you can go back at any time before then.",
                    "",
                    "You'll set the date and time, an account, the look, drivers and Watchdog protection,",
                    "and then where to install: a whole disk, or free space next to another system.",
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
                self.draw_clock(cv, th, sys, x, &mut y, w);
                for k in ["date_format", "tray_24h", "rtc_local", "timezone"] {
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
            P_DISK => {
                if self.disk_options.is_empty() {
                    let h = font::draw_wrapped(cv, x, y, "No usable disk was found (at least 2 GiB, not the installation media).", th.warn, Style::Body, w);
                    font::draw_wrapped(cv, x, y + h + 4, "SATA and NVMe disks are supported; USB target disks need the upcoming USB driver.", th.faint, Style::Body, w);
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
                    icons::draw(cv, Icon::Disk, Rect::new(row.x + 50, row.y + 22, 26, 26), if o.erase { th.warn } else { th.accent });
                    font::draw_fit(cv, row.x + 90, row.y + 13, &o.title, th.text, Style::Bold, row.w - 110);
                    font::draw_fit(cv, row.x + 90, row.y + 38, &o.detail, if o.erase { th.warn } else { th.dim }, Style::Body, row.w - 110);
                    y += 80;
                }
                y += 6;
                self.check_row(cv, th, x, &mut y, "Start GH.OS.T by default when the computer turns on", 1);
                font::draw_wrapped(cv, x, y + 4, "GH.OS.T never resizes existing partitions. 'Alongside' only uses unallocated space.", th.faint, Style::Body, w);
            }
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
                    ("Boot menu", if self.checks[1] { "GH.OS.T starts by default".to_string() } else { "Added to the firmware boot menu".to_string() }),
                ];
                for (a, b) in rows {
                    font::draw(cv, x, y, a, th.dim, Style::Body);
                    font::draw_fit(cv, x + 180, y, &b, th.text, Style::Body, w - 180);
                    y += 30;
                }
                y += 16;
                if let Some(o) = &opt {
                    if o.erase {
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
                let job_step = self.job.as_ref().map(|j| j.lock().step).unwrap_or(0);
                for (i, s) in install::STEPS.iter().enumerate() {
                    let (c, mark) = if i < job_step {
                        (th.ok, "done")
                    } else if i == job_step && self.failed.is_some() {
                        (th.bad, "failed")
                    } else if i == job_step && !self.finished {
                        (th.accent, "working...")
                    } else {
                        (th.faint, "")
                    };
                    font::draw(cv, x, y, s, if i <= job_step { th.text } else { th.faint }, Style::Body);
                    font::draw(cv, x + 420, y, mark, c, Style::Body);
                    y += 30;
                }
                let bar = Rect::new(x, y + 10, w, 10);
                cv.round_rect(bar, 5, th.bg, 255);
                let frac = job_step as f32 / install::STEPS.len() as f32;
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

        // ---- footer
        let fy = r.bottom() - 70;
        cv.hline(rail.right(), fy, r.right() - rail.right(), th.border);
        if let Some(e) = &self.error {
            font::draw_fit(cv, x, fy + 24, e, th.warn, Style::Bold, w - 300);
        }
        let installing = self.page == P_INSTALL && !self.finished && self.failed.is_none();
        let next_label = match self.page {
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
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Down { x, y, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    Some(T_NEXT) => self.key(KeyEvent { key: Key::Enter, mods: Default::default() }, sys),
                    Some(T_BACK) => {
                        let p = if self.page == P_INSTALL { P_SUMMARY } else { self.page.saturating_sub(1) };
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
        let n = self.fields.len().max(1);
        let focused = self.fields.get(self.focus).map(|f| f.1);
        match k.key {
            Key::Tab if k.mods.shift => self.focus = (self.focus + n - 1) % n,
            Key::Tab | Key::Down => self.focus = (self.focus + 1) % n,
            Key::Up => self.focus = (self.focus + n - 1) % n,
            Key::Left => self.act(self.focus, -1),
            Key::Right => self.act(self.focus, 1),
            Key::Char(' ') if !matches!(focused, Some(FieldKind::Text(_))) => self.act(self.focus, 1),
            Key::Escape if self.page > 0 && self.page < P_INSTALL => {
                let p = self.page - 1;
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
