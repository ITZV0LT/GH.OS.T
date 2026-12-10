//! Settings: every option in the system, organized by category, plus live info pages.

use super::{Action, App, AppId, Mouse, Sys};
use crate::drivers::State;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect, blend};
use crate::input::{Key, KeyEvent};
use crate::settings::{self, CATEGORIES, Cat, DEFS, Kind};
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

const T_SEARCH: u32 = 1;
const T_RESET: u32 = 2;
const T_CHECK: u32 = 3;
const T_SYNC: u32 = 4;
const T_SETTIME: u32 = 5;
const T_ISO: u32 = 6;
const T_USB: u32 = 7;
const T_TEST_SOUND: u32 = 8;
const T_DEVMGR: u32 = 9;
/// + index into the display mode list (0 = automatic)
const T_MODE: u32 = 2000;
const T_CAT: u32 = 10;
const T_DRV: u32 = 300;
const T_SET: u32 = 1000;

/// Screen modes worth offering (the firmware also lists tiny ones).
fn display_modes() -> Vec<(usize, usize)> {
    crate::DISPLAY_MODES.get().cloned().unwrap_or_default().into_iter().filter(|&(w, h)| w >= 1024 && h >= 600).collect()
}

pub struct SettingsApp {
    cat: usize,
    scroll: i32,
    query: String,
    search_focus: bool,
    hits: Hits,
    hover: Option<u32>,
    drag: Option<(usize, Rect)>,
    highlight: Option<&'static str>,
    content_rect: Rect,
    pending_scroll_to: Option<&'static str>,
}

impl SettingsApp {
    pub fn new(arg: Option<String>) -> Self {
        let mut s = SettingsApp {
            cat: 0,
            scroll: 0,
            query: String::new(),
            search_focus: false,
            hits: Hits::default(),
            hover: None,
            drag: None,
            highlight: None,
            content_rect: Rect::default(),
            pending_scroll_to: None,
        };
        if let Some(a) = arg {
            if let Some(key) = a.strip_prefix("key:") {
                if let Some(d) = settings::def(key) {
                    s.cat = CATEGORIES.iter().position(|c| c.0 == d.cat).unwrap_or(0);
                    s.highlight = Some(d.key);
                    s.pending_scroll_to = Some(d.key);
                }
            } else if let Some(name) = a.strip_prefix("cat:") {
                s.cat = CATEGORIES.iter().position(|c| c.1.eq_ignore_ascii_case(name)).unwrap_or(0);
            }
        }
        s
    }

    fn current(&self) -> Cat {
        CATEGORIES[self.cat].0
    }

    fn defs(&self) -> Vec<usize> {
        let q = self.query.to_lowercase();
        (0..DEFS.len())
            .filter(|&i| {
                let d = &DEFS[i];
                // planned options stay out of the way unless asked for (Developer)
                if !d.live && !settings::on("dev_show_upcoming") {
                    return false;
                }
                if q.is_empty() {
                    d.cat == self.current()
                } else {
                    d.label.to_lowercase().contains(&q) || d.desc.to_lowercase().contains(&q) || d.section.to_lowercase().contains(&q)
                }
            })
            .collect()
    }

    fn set_slider(&self, i: usize, track: Rect, x: i32) {
        if let Kind::Slider { min, max, step, .. } = DEFS[i].kind {
            let f = ((x - track.x) as f32 / track.w.max(1) as f32).clamp(0.0, 1.0);
            let raw = min as f32 + f * (max - min) as f32;
            let v = ((raw - min as f32) / step as f32 + 0.5) as i32 * step + min;
            settings::set(DEFS[i].key, v);
        }
    }

    fn info_card(cv: &mut Canvas, th: &Theme, x: i32, y: &mut i32, w: i32, title: &str, rows: &[(String, String)]) {
        let h = 52 + rows.len() as i32 * 24;
        let r = Rect::new(x, *y, w, h);
        cv.round_rect(r, th.radius, th.surface2, 255);
        cv.round_stroke(r, th.radius, th.border, 255);
        font::draw_fit(cv, r.x + 20, r.y + 16, title, th.text, Style::Bold, r.w - 40);
        for (k, (a, b)) in rows.iter().enumerate() {
            let ry = r.y + 44 + k as i32 * 24;
            // the label column is 200 px; longer labels are shortened instead of overlapping
            font::draw_fit(cv, r.x + 20, ry, a, th.dim, Style::Body, 200);
            font::draw_fit(cv, r.x + 230, ry, b, th.text, Style::Body, r.w - 250);
        }
        *y += h + 14;
    }

    /// Category-specific header content (live info). Returns nothing; advances y.
    fn draw_page_header(&mut self, cv: &mut Canvas, th: &Theme, x: i32, y: &mut i32, w: i32, sys: &mut Sys) {
        let info = crate::boot_info();
        match self.current() {
            Cat::System => {
                let (used, total) = crate::heap::stats();
                let up = crate::time::uptime_ms() / 1000;
                let smb = crate::smbios::computer();
                let get = |k: &str| smb.iter().find(|p| p.0 == k).map(|p| p.1.clone());
                let computer = match (get("Manufacturer"), get("Model")) {
                    (Some(a), Some(b)) if b.starts_with(&a) => b,
                    (Some(a), Some(b)) => format!("{a} {b}"),
                    (a, b) => a.or(b).unwrap_or_else(|| "Unknown (no SMBIOS)".into()),
                };
                let missing = crate::devinfo::unsupported_count(sys);
                let mut rows = alloc::vec![
                    ("Computer".into(), computer),
                    ("Operating system".into(), format!("GH.OS.T {}", env!("CARGO_PKG_VERSION"))),
                    ("Processor".into(), info.cpu.clone()),
                    ("Kernel heap".into(), format!("{} used of {}", crate::fs::human_size(used as u64), crate::fs::human_size(total as u64))),
                    ("Installed memory".into(), crate::fs::human_size(info.total_ram)),
                    ("Display".into(), format!("{} x {}", info.fb.width, info.fb.height)),
                    ("Uptime".into(), format!("{}h {:02}m {:02}s", up / 3600, up / 60 % 60, up % 60)),
                ];
                if let Some(s) = get("Serial number") {
                    rows.insert(1, ("Serial number".into(), s));
                }
                rows.push(("Devices without a driver".into(), if missing == 0 { "None".into() } else { format!("{missing}: see Device Manager") }));
                Self::info_card(cv, th, x, y, w, "This device", &rows);
                let d = Rect::new(x, *y, 230, 36);
                self.hits.add(d, T_DEVMGR);
                widgets::button(cv, th, d, "Open Device Manager", true, self.hover == Some(T_DEVMGR));
                let b = Rect::new(x + 244, *y, 200, 36);
                self.hits.add(b, T_RESET);
                widgets::button(cv, th, b, "Reset all settings", false, self.hover == Some(T_RESET));
                *y += 54;
            }
            Cat::About => {
                let r = Rect::new(x, *y, w, 150);
                cv.round_rect(r, th.radius, th.surface2, 255);
                cv.round_stroke(r, th.radius, th.border, 255);
                icons::draw(cv, Icon::Ghost, Rect::new(r.x + 28, r.y + 30, 88, 88), th.accent);
                font::draw_fit(cv, r.x + 140, r.y + 34, "GH.OS.T", th.text, Style::Huge, r.w - 160);
                font::draw_fit(cv, r.x + 140, r.y + 76, &format!("Version {}", env!("CARGO_PKG_VERSION")), th.dim, Style::Body, r.w - 160);
                font::draw_fit(cv, r.x + 140, r.y + 98, "Open source (MIT license) - written in Rust", th.dim, Style::Body, r.w - 160);
                *y += 164;
                let rows = alloc::vec![
                    ("Firmware".into(), info.firmware.clone()),
                    ("UEFI revision".into(), info.uefi_rev.clone()),
                    ("CPU vendor".into(), crate::arch::cpu_vendor()),
                    ("TSC frequency".into(), format!("{} MHz", crate::time::tsc_hz() / 1_000_000)),
                    ("PCI devices".into(), format!("{}", crate::drivers::pci::DEVICES.lock().len())),
                    ("Drivers loaded".into(), format!("{}", sys.drivers.entries.iter().filter(|e| e.state == State::Running).count())),
                    ("Source".into(), "kernel/src (see README.md)".into()),
                ];
                Self::info_card(cv, th, x, y, w, "System information", &rows);
            }
            Cat::Network => {
                let st = crate::net::status();
                let mut rows: Vec<(String, String)> = Vec::new();
                match &st.adapter {
                    Some(a) => {
                        let state = if !st.link {
                            "Cable unplugged".to_string()
                        } else if st.ip.is_some() {
                            "Connected to the internet".to_string()
                        } else {
                            "Getting an address...".to_string()
                        };
                        rows.push(("Status".into(), state));
                        rows.push(("Ethernet adapter".into(), a.clone()));
                        rows.push(("Hardware address".into(), st.mac.clone()));
                        rows.push(("IPv4 address".into(), st.ip.clone().unwrap_or_else(|| "-".into())));
                        rows.push(("Gateway".into(), st.gateway.clone().unwrap_or_else(|| "-".into())));
                        rows.push(("DNS servers".into(), if st.dns.is_empty() { "-".into() } else { st.dns.join(", ") }));
                        let c = &st.counters;
                        rows.push(("Traffic".into(), format!("{} received, {} sent", crate::fs::human_size(c.rx_bytes), crate::fs::human_size(c.tx_bytes))));
                    }
                    None => rows.push(("Ethernet".into(), "No supported adapter found".into())),
                }
                Self::info_card(cv, th, x, y, w, "Ethernet", &rows);
                // one row per fact: an adapter's name can be long, and the label column is narrow
                let mut wifi: Vec<(String, String)> = crate::drivers::wifi::adapters()
                    .into_iter()
                    .flat_map(|a| {
                        [
                            ("Adapter".into(), a.name.clone()),
                            ("PCI ID".into(), format!("{:04X}:{:04X}", a.dev.vendor, a.dev.device)),
                            ("Driver".into(), a.driver.unwrap_or("none built in").into()),
                            ("Status".into(), a.status()),
                        ]
                    })
                    .collect();
                if let Some(d) = crate::drivers::rtl8188e::usb_dongle() {
                    let id = crate::drivers::rtl8188e::USB_ID;
                    let status = match &d.error {
                        Some(e) => format!("Didn't start: {e}"),
                        None => crate::drivers::wifi::running_status(id).unwrap_or_else(|| "Starting".into()),
                    };
                    wifi.push(("Adapter".into(), format!("{} (USB)", d.name)));
                    wifi.push(("USB ID".into(), format!("{:04X}:{:04X}", d.vid, d.pid)));
                    wifi.push(("Driver".into(), id.into()));
                    wifi.push(("Status".into(), status));
                }
                let wifi = if wifi.is_empty() { alloc::vec![("Wi-Fi".into(), "No wireless adapter found".into())] } else { wifi };
                Self::info_card(cv, th, x, y, w, "Wi-Fi", &wifi);
            }
            Cat::Update => {
                let r = Rect::new(x, *y, w, 110);
                cv.round_rect(r, th.radius, th.surface2, 255);
                cv.round_stroke(r, th.radius, th.border, 255);
                icons::draw(cv, Icon::Restart, Rect::new(r.x + 26, r.y + 31, 48, 48), th.accent);
                let last = crate::update::LAST_CHECK.lock().clone();
                let (headline, sub) = match last {
                    Some((t, msg)) => {
                        let mins = (crate::time::uptime_ms() - t) / 60_000;
                        (msg, if mins == 0 { "Last checked just now".to_string() } else { format!("Last checked {mins} min ago") })
                    }
                    None => ("Updates".to_string(), "Not checked since GH.OS.T started".to_string()),
                };
                font::draw_fit(cv, r.x + 96, r.y + 26, &headline, th.text, Style::Title, r.w - 330);
                font::draw_fit(cv, r.x + 96, r.y + 58, &format!("Installed version {}  -  {}", crate::VERSION, sub), th.dim, Style::Body, r.w - 330);
                let b = Rect::new(r.right() - 200, r.y + 37, 176, 36);
                self.hits.add(b, T_CHECK);
                widgets::button(cv, th, b, "Check for updates", true, self.hover == Some(T_CHECK));
                *y += 124;
                *y += font::draw_wrapped(cv, x, *y, "Updates come from ghost-os-two.vercel.app and are signed; GH.OS.T refuses anything that isn't signed by the release key or isn't newer than what's installed.", th.faint, Style::Body, w) + 14;
            }
            Cat::Storage => {
                let devs = crate::drivers::pci::DEVICES.lock().clone();
                let mut rows: Vec<(String, String)> = devs
                    .iter()
                    .filter(|d| d.class == 0x01 || (d.class == 0x0C && d.subclass == 0x03))
                    .map(|d| (d.class_name().to_string(), format!("{} - driver planned", d.friendly())))
                    .collect();
                for m in &sys.vfs.mounts {
                    rows.push((format!("Mounted at {}", m.point), format!("{} ({}, {})", m.label, m.fs.fs_type(), if m.fs.read_only() { "ro" } else { "rw" })));
                }
                Self::info_card(cv, th, x, y, w, "Controllers and volumes", &rows);
            }
            Cat::DateTime => {
                let t = crate::ui::local_time();
                let rows = alloc::vec![
                    ("Date".into(), crate::ui::format_date(&t)),
                    ("Time".into(), format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second)),
                    ("Time zone".into(), format!("{} ({})", crate::tz::short(crate::tz::zone().name), crate::tz::current_label())),
                    ("Internet time".into(), crate::timesync::status()),
                ];
                Self::info_card(cv, th, x, y, w, "Date and time", &rows);
                let b1 = Rect::new(x, *y, 210, 36);
                self.hits.add(b1, T_SETTIME);
                widgets::button(cv, th, b1, "Set date and time...", true, self.hover == Some(T_SETTIME));
                let b2 = Rect::new(x + 222, *y, 130, 36);
                self.hits.add(b2, T_SYNC);
                widgets::button(cv, th, b2, "Sync now", false, self.hover == Some(T_SYNC));
                *y += 54;
            }
            Cat::Watchdog => {
                let st = crate::watchdog::STATS.lock();
                let rows = alloc::vec![
                    ("Status".into(), if settings::on("wd_enabled") { "Protected".into() } else { "Protection is off".to_string() }),
                    ("Files scanned".into(), format!("{}", st.scanned)),
                    ("Threats found".into(), format!("{}", st.threats)),
                    ("Quarantined".into(), format!("{}", st.quarantined)),
                ];
                drop(st);
                Self::info_card(cv, th, x, y, w, "Watchdog", &rows);
            }
            Cat::Drivers => self.draw_drivers(cv, th, x, y, w, sys),
            Cat::Display => {
                let fb = &info.fb;
                // anything that isn't "WIDTHxHEIGHT" means automatic (as at boot)
                let chosen = sys.vfs.read_string("/system/config/display.txt").ok().map(|s| s.trim().to_string()).filter(|s| {
                    s.split_once('x').is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok())
                });
                let rows = alloc::vec![
                    ("Resolution".into(), format!("{} x {}", fb.width, fb.height)),
                    ("Chosen".into(), match chosen.clone() {
                        Some(c) if c == format!("{}x{}", fb.width, fb.height) => format!("{} (in use)", c.replace('x', " x ")),
                        Some(c) => format!("{} (from the next start)", c.replace('x', " x ")),
                        None => "Automatic: the largest up to 1920 x 1080".into(),
                    }),
                ];
                Self::info_card(cv, th, x, y, w, "Screen", &rows);
                font::draw(cv, x, *y, "Screen resolution (takes effect after a restart)", th.dim, Style::Small);
                *y += 24;
                let modes = display_modes();
                let mut labels: Vec<(String, bool)> = alloc::vec![("Automatic".into(), chosen.is_none())];
                for (mw, mh) in &modes {
                    let s = format!("{mw}x{mh}");
                    labels.push((format!("{mw} x {mh}"), chosen.as_deref() == Some(s.as_str())));
                }
                let (mut bx, mut by) = (x, *y);
                for (i, (label, on)) in labels.iter().enumerate() {
                    let bw = font::width(label, Style::Bold) + 28;
                    if bx + bw > x + w {
                        bx = x;
                        by += 42;
                    }
                    let b = Rect::new(bx, by, bw, 34);
                    let tag = T_MODE + i as u32;
                    self.hits.add(b, tag);
                    widgets::button(cv, th, b, label, *on, self.hover == Some(tag));
                    bx += bw + 8;
                }
                *y = by + 54;
            }
            Cat::Power => {
                let bat = crate::acpi::battery();
                let rows = alloc::vec![
                    ("Processor temperature".into(), crate::hwmon::cpu_temp().map(|t| format!("{t} °C")).unwrap_or_else(|| "no sensor GH.OS.T can read".into())),
                    ("Battery".into(), match bat {
                        Some(b) => format!("{}%{}", b.percent, if b.charging { ", charging" } else if crate::acpi::ac_online() == Some(true) { ", plugged in" } else { "" }),
                        None => "none".into(),
                    }),
                    ("Lid".into(), match crate::acpi::lid_open() {
                        Some(true) => "open".to_string(),
                        Some(false) => "closed".to_string(),
                        None => "none".to_string(),
                    }),
                    ("Brightness control".into(), if crate::acpi::brightness_control() { "available".to_string() } else { "not available on this computer yet".to_string() }),
                ];
                Self::info_card(cv, th, x, y, w, "Power", &rows);
            }
            Cat::Sound => {
                let dev = crate::audio::device();
                let rows = match &dev {
                    Some(d) => alloc::vec![
                        ("Sound card".into(), d.name.clone()),
                        ("Playing through".into(), d.output.to_string()),
                        ("Microphone".into(), if d.has_input { format!("available (level {}%)", crate::audio::mic_level()) } else { "none found".to_string() }),
                    ],
                    None => alloc::vec![("Sound card".into(), "No sound card was found (see Settings > Drivers)".to_string())],
                };
                Self::info_card(cv, th, x, y, w, "Sound", &rows);
                if dev.is_some() {
                    let b = Rect::new(x, *y, 190, 36);
                    self.hits.add(b, T_TEST_SOUND);
                    widgets::button(cv, th, b, "Play test sound", true, self.hover == Some(T_TEST_SOUND));
                    *y += 50;
                }
            }
            Cat::Media => {
                let chosen = crate::bootmaker::chosen();
                let size = crate::bootmedia::payload().map(|p| crate::fs::human_size(p.len() as u64)).unwrap_or_else(|| "not available".into());
                let usb = crate::bootmaker::usb_drives();
                let rows = alloc::vec![
                    ("System".into(), format!("GH.OS.T {} ({size})", crate::VERSION)),
                    ("Carries over".into(), if chosen.is_empty() { "nothing: a standard installation ISO".to_string() } else { chosen.join(", ") }),
                    ("USB drives and SD cards".into(), if usb.is_empty() { "none plugged in".to_string() } else { usb.iter().map(|u| u.1.clone()).collect::<Vec<_>>().join(", ") }),
                    ("Last result".into(), crate::bootmaker::last().unwrap_or_else(|| "-".into())),
                ];
                Self::info_card(cv, th, x, y, w, "Bootable media", &rows);
                let b1 = Rect::new(x, *y, 190, 36);
                self.hits.add(b1, T_ISO);
                widgets::button(cv, th, b1, "Save ISO file...", true, self.hover == Some(T_ISO));
                let b2 = Rect::new(x + 202, *y, font::width("Write to a USB drive or SD card...", Style::Bold) + 32, 36);
                if !usb.is_empty() {
                    self.hits.add(b2, T_USB);
                }
                widgets::button(cv, th, b2, "Write to a USB drive or SD card...", false, !usb.is_empty() && self.hover == Some(T_USB));
                *y += 50;
                *y += font::draw_wrapped(
                    cv,
                    x,
                    *y,
                    "The media boots any UEFI PC with Secure Boot off, from a DVD or a USB stick (write the ISO with Rufus in DD mode or balenaEtcher, or here), and opens the usual Live / Install menu with what you carry over already applied.",
                    th.faint,
                    Style::Body,
                    w,
                ) + 14;
            }
            _ => {}
        }
    }

    fn draw_drivers(&mut self, cv: &mut Canvas, th: &Theme, x: i32, y: &mut i32, w: i32, sys: &mut Sys) {
        *y += font::draw_wrapped(cv, x, *y, "Each driver is an independent module. Turn one off to stop it and keep it disabled. Add drivers in kernel/src/drivers (see docs/DRIVERS.md).", th.dim, Style::Body, w) + 14;
        for (i, e) in sys.drivers.entries.iter().enumerate() {
            let m = e.driver.manifest();
            // description and live details get full-width lines of their own, so they never collide
            let text_w = w - 62 - 20;
            let mut desc = font::wrap(m.description, text_w, Style::Body);
            desc.truncate(2);
            // "0 card(s)" and the like say nothing for a driver without hardware
            let details = if e.state == State::NoDevice { String::new() } else { e.driver.details() };
            let h = 62 + desc.len() as i32 * 20 + if details.is_empty() { 0 } else { 22 } + 8;
            let r = Rect::new(x, *y, w, h);
            cv.round_rect(r, th.radius, th.surface2, 255);
            cv.round_stroke(r, th.radius, th.border, 255);
            icons::draw(cv, Icon::Chip, Rect::new(r.x + 18, r.y + 18, 28, 28), th.accent);
            let (fg, bg) = match &e.state {
                State::Running => (th.on_accent, th.ok),
                State::Failed(_) => (0xFFFFFF, th.bad),
                State::Disabled | State::Stopped => (th.text, th.hover),
                State::NoDevice => (th.text, th.hover),
            };
            let mut label = e.state.label();
            if font::width(&label, Style::Body) > 220 {
                label = String::from("Failed");
            }
            let pw = font::width(&label, Style::Body) + 14;
            let head_w = r.w - 62 - 100 - pw;
            font::draw_fit(cv, r.x + 62, r.y + 14, m.name, th.text, Style::Bold, head_w);
            let meta = format!("{}  ·  v{}  ·  {}", m.id, m.version, m.kind.name());
            font::draw_fit(cv, r.x + 62, r.y + 36, &meta, th.faint, Style::Body, head_w);
            let mut ly = r.y + 60;
            for l in &desc {
                font::draw_fit(cv, r.x + 62, ly, l, th.dim, Style::Body, text_w);
                ly += 20;
            }
            if !details.is_empty() {
                let shown = match &e.state {
                    State::Failed(why) => format!("{why}  ·  {details}"),
                    _ => details.clone(),
                };
                font::draw_fit(cv, r.x + 62, ly + 2, &shown, if matches!(e.state, State::Failed(_)) { th.bad } else { th.accent }, Style::Body, text_w);
            } else if let State::Failed(why) = &e.state {
                font::draw_fit(cv, r.x + 62, ly + 2, why, th.bad, Style::Body, text_w);
            }
            widgets::pill(cv, r.right() - 90 - pw, r.y + 16, &label, fg, bg);
            let tr = Rect::new(r.right() - 70, r.y + 10, 50, 36);
            self.hits.add(tr, T_DRV + i as u32);
            widgets::toggle(cv, th, tr, e.state == State::Running, true);
            *y += h + 10;
        }
    }

    fn toggle_driver(&mut self, i: usize, sys: &mut Sys) {
        let e = &sys.drivers.entries[i];
        let m = e.driver.manifest();
        if e.state == State::Running {
            if m.essential && !settings::on("dev_driver_notify") {
                sys.actions.push(Action::Prompt {
                    title: format!("Disable {}?", m.name),
                    body: format!("{} is marked essential. Disabling it may leave the system without {}. It can be re-enabled here.", m.name, m.kind.name().to_lowercase()),
                    buttons: alloc::vec![("Disable".into(), Action::StopDriver(i, true)), ("Cancel".into(), Action::Nothing)],
                });
            } else {
                sys.actions.push(Action::StopDriver(i, true));
            }
        } else {
            sys.actions.push(Action::StartDriver(i));
        }
    }
}

impl App for SettingsApp {
    fn id(&self) -> AppId {
        AppId::Settings
    }
    fn default_size(&self) -> (i32, i32) {
        (1120, 740)
    }

    fn tick(&mut self, _sys: &mut Sys) -> bool {
        // Live pages (uptime, memory, stats) refresh periodically.
        matches!(self.current(), Cat::System | Cat::Watchdog | Cat::Drivers | Cat::Network) && crate::time::uptime_ms() % 1000 < 100
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        // ---- sidebar
        let sb = Rect::new(r.x, r.y, 270, r.h);
        cv.fill(sb, th.bg);
        cv.vline(sb.right(), sb.y, sb.h, th.border);
        let sr = Rect::new(sb.x + 14, sb.y + 14, sb.w - 28, 36);
        self.hits.add(sr, T_SEARCH);
        widgets::text_field(cv, th, sr, &self.query, "Find a setting", self.search_focus, sys.blink);
        let mut y = sb.y + 62;
        let row_h = ((sb.h - 70) / CATEGORIES.len() as i32).clamp(26, 34);
        for (i, (_, name, icon)) in CATEGORIES.iter().enumerate() {
            let row = Rect::new(sb.x + 8, y, sb.w - 16, row_h - 2);
            let tag = T_CAT + i as u32;
            self.hits.add(row, tag);
            let active = self.query.is_empty() && i == self.cat;
            if active || self.hover == Some(tag) {
                cv.round_rect(row, 6, if active { th.accent_soft() } else { th.hover }, 255);
            }
            if active {
                cv.round_rect(Rect::new(row.x, row.y + 6, 3, row.h - 12), 1, th.accent, 255);
            }
            let isz = (row_h - 12).min(18);
            icons::draw(cv, *icon, Rect::new(row.x + 12, row.y + (row.h - isz) / 2, isz, isz), if active { th.accent } else { th.dim });
            font::draw_fit(cv, row.x + 42, widgets::text_y(row, Style::Body), name, th.text, Style::Body, row.w - 50);
            y += row_h;
        }

        // ---- content
        let content = Rect::new(sb.right() + 1, r.y, r.w - sb.w - 1, r.h);
        self.content_rect = content;
        let old = cv.set_clip(content.intersect(&cv.clip()));
        let x = content.x + 36;
        let w = (content.w - 72).min(900);
        let mut y = content.y + 28 - self.scroll;
        let title = if self.query.is_empty() { CATEGORIES[self.cat].1.to_string() } else { format!("Results for \"{}\"", self.query) };
        font::draw(cv, x, y, &title, th.text, Style::Huge);
        y += 56;
        if self.query.is_empty() {
            self.draw_page_header(cv, th, x, &mut y, w, sys);
        }
        let defs = self.defs();
        if defs.is_empty() && self.query.is_empty() && !matches!(self.current(), Cat::Drivers | Cat::About) {
            font::draw(cv, x, y, "Nothing to configure here yet.", th.faint, Style::Body);
        } else if defs.is_empty() && !self.query.is_empty() {
            font::draw(cv, x, y, "No settings match your search.", th.faint, Style::Body);
        }
        let mut section = "";
        for i in defs {
            let d = &DEFS[i];
            let sec_label = if self.query.is_empty() {
                d.section
            } else {
                CATEGORIES.iter().find(|c| c.0 == d.cat).map(|c| c.1).unwrap_or("")
            };
            if sec_label != section {
                section = sec_label;
                y += 6;
                font::draw(cv, x + 2, y, section, th.accent, Style::Bold);
                y += 28;
            }
            if self.pending_scroll_to == Some(d.key) {
                self.scroll = (y + self.scroll - content.y - 120).max(0);
                self.pending_scroll_to = None;
            }
            // the control on the right decides how much room the label and description get
            let ctrl_w = match d.kind {
                Kind::Toggle if d.key == "auto_update" => 280,
                Kind::Toggle => 130,
                Kind::Choice(_) => 310,
                Kind::Slider { .. } => 320,
            };
            let text_w = w - ctrl_w - 30;
            // long descriptions wrap (up to three lines) instead of being cut off
            let mut desc = if d.desc.is_empty() { Vec::new() } else { font::wrap(d.desc, text_w, Style::Body) };
            if desc.len() > 3 {
                desc.truncate(3);
                let last = desc[2].clone() + " ...";
                desc[2] = last;
            }
            let card = Rect::new(x, y, w, if desc.is_empty() { 52 } else { 48 + desc.len() as i32 * 18 });
            let hl = self.highlight == Some(d.key);
            cv.round_rect(card, th.radius, if hl { blend(th.surface2, th.accent, 40) } else { th.surface2 }, 255);
            cv.round_stroke(card, th.radius, if hl { th.accent } else { th.border }, 255);
            let pill_w = if d.live { 0 } else { font::width("coming soon", Style::Body) + 26 };
            let lw = font::draw_fit(cv, card.x + 20, card.y + if desc.is_empty() { 17 } else { 13 }, d.label, th.text, Style::Body, text_w - pill_w);
            if !d.live {
                widgets::pill(cv, card.x + 32 + lw, card.y + if desc.is_empty() { 16 } else { 12 }, "coming soon", th.dim, th.hover);
            }
            for (k, line) in desc.iter().enumerate() {
                font::draw_fit(cv, card.x + 20, card.y + 36 + k as i32 * 18, line, th.faint, Style::Body, text_w);
            }
            let v = settings::get(d.key);
            let base = T_SET + i as u32 * 4;
            match d.kind {
                Kind::Toggle => {
                    if d.key == "auto_update" {
                        let b = Rect::new(card.right() - 260, card.y + (card.h - 34) / 2, 130, 34);
                        self.hits.add(b, T_CHECK);
                        widgets::button(cv, th, b, "Check now", false, self.hover == Some(T_CHECK));
                    }
                    let tr = Rect::new(card.right() - 110, card.y, 100, card.h);
                    self.hits.add(tr, base);
                    font::draw(cv, tr.x, widgets::text_y(card, Style::Body), if v != 0 { "On" } else { "Off" }, th.dim, Style::Body);
                    widgets::toggle(cv, th, Rect::new(tr.x + 40, card.y, 44, card.h), v != 0, true);
                }
                Kind::Choice(opts) => {
                    let cr = Rect::new(card.right() - 290, card.y + (card.h - 34) / 2, 270, 34);
                    let (p, n) = widgets::choice(cv, th, cr, opts.get(v as usize).copied().unwrap_or("?"), opts.len() > 1);
                    self.hits.add(Rect::new(cr.x + 28, cr.y, cr.w - 56, cr.h), base);
                    self.hits.add(p, base + 1);
                    self.hits.add(n, base + 2);
                }
                Kind::Slider { min, max, .. } => {
                    let label = settings::value_label(d, v);
                    let lw2 = font::width(&label, Style::Body);
                    font::draw(cv, card.right() - 20 - lw2, widgets::text_y(card, Style::Body), &label, th.text, Style::Body);
                    let sr = Rect::new(card.right() - 300, card.y, 200, card.h);
                    let f = (v - min) as f32 / (max - min).max(1) as f32;
                    let track = widgets::slider(cv, th, sr, f, true);
                    self.hits.add(Rect::new(track.x - 8, card.y + 8, track.w + 16, card.h - 16), base + 3);
                }
            }
            y += card.h + 8;
        }
        let content_h = y + self.scroll - content.y + 40;
        cv.set_clip(old);
        self.scroll = self.scroll.clamp(0, (content_h - content.h).max(0));
        widgets::scrollbar(cv, th, content, self.scroll, content_h);
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, held } => {
                if let (true, Some((i, track))) = (held, self.drag) {
                    self.set_slider(i, track, x);
                    return true;
                }
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Up { .. } => {
                if self.drag.take().is_some() {
                    crate::ui::save_settings(sys);
                }
                false
            }
            Mouse::Wheel { lines, .. } => {
                self.scroll -= lines * 24;
                true
            }
            Mouse::Down { x, y, right, .. } => {
                let Some((tag, rect)) = self.hits.at(x, y) else {
                    self.search_focus = false;
                    return true;
                };
                self.search_focus = tag == T_SEARCH;
                match tag {
                    T_CHECK => sys.actions.push(Action::CheckUpdates(true)),
                    T_SYNC => match crate::timesync::sync() {
                        Ok(d) => sys.notify("Clock synced", &if d.abs() <= 1 { "Your clock was already right.".to_string() } else { format!("Your clock was off by {} s.", d.abs()) }, crate::apps::Level::Success),
                        Err(e) => sys.notify("Couldn't sync the clock", &e, crate::apps::Level::Warning),
                    },
                    t if (T_MODE..T_MODE + 200).contains(&t) => {
                        let i = (t - T_MODE) as usize;
                        let modes = display_modes();
                        let text = if i == 0 { String::new() } else { modes.get(i - 1).map(|(mw, mh)| format!("{mw}x{mh}")).unwrap_or_default() };
                        let ok = if text.is_empty() { sys.vfs.remove("/system/config/display.txt").is_ok() || sys.vfs.read("/system/config/display.txt").is_err() } else { sys.vfs.write("/system/config/display.txt", text.as_bytes()).is_ok() };
                        let msg = if !ok { "Couldn't save the choice (is the boot drive read-only?)".to_string() } else if text.is_empty() { "Automatic resolution from the next start".to_string() } else { format!("{} from the next start", text.replace('x', " x ")) };
                        sys.notify("Screen resolution", &msg, if ok { crate::apps::Level::Success } else { crate::apps::Level::Warning });
                    }
                    T_TEST_SOUND => {
                        crate::audio::play(&crate::audio::sounds::clip(crate::audio::sounds::Sys::Startup));
                    }
                    T_ISO => sys.actions.push(Action::Ask {
                        title: "Save a bootable ISO".into(),
                        body: "Save the ISO file as:".into(),
                        initial: crate::bootmaker::default_path(),
                        ok: "Create".into(),
                        then: crate::apps::AskThen::SaveIso,
                    }),
                    T_USB => {
                        let drives = crate::bootmaker::usb_drives();
                        let mut buttons: Vec<(String, Action)> = drives.iter().map(|(id, name)| (name.clone(), Action::WriteMedia(*id))).collect();
                        buttons.push(("Cancel".into(), Action::Nothing));
                        sys.actions.push(Action::Prompt {
                            title: "Write GH.OS.T to a USB drive".into(),
                            body: "Pick the drive. Everything on it will be replaced by GH.OS.T.".into(),
                            buttons,
                        });
                    }
                    T_SETTIME => {
                        let t = crate::ui::local_time();
                        sys.actions.push(Action::Ask {
                            title: "Set the date and time".into(),
                            body: "Type the date and time (year-month-day hour:minute):".into(),
                            initial: format!("{}-{:02}-{:02} {:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute),
                            ok: "Set".into(),
                            then: crate::apps::AskThen::SetTime,
                        });
                    }
                    T_DEVMGR => sys.actions.push(Action::Open(AppId::DeviceManager, None)),
                    T_RESET => sys.actions.push(Action::Prompt {
                        title: "Reset all settings?".into(),
                        body: "Every setting returns to its default value.".into(),
                        buttons: alloc::vec![
                            ("Reset".into(), Action::SetSetting("__reset__", 0)),
                            ("Cancel".into(), Action::Nothing),
                        ],
                    }),
                    t if (T_CAT..T_DRV).contains(&t) => {
                        self.cat = (t - T_CAT) as usize;
                        self.query.clear();
                        self.scroll = 0;
                        self.highlight = None;
                    }
                    t if (T_DRV..T_SET).contains(&t) => self.toggle_driver((t - T_DRV) as usize, sys),
                    t if t >= T_SET => {
                        let i = ((t - T_SET) / 4) as usize;
                        let part = (t - T_SET) % 4;
                        let d = &DEFS[i];
                        let v = settings::get(d.key);
                        match (part, &d.kind) {
                            (0, Kind::Toggle) => crate::tz::set_setting(d.key, (v == 0) as i32),
                            (0, Kind::Choice(opts)) => {
                                // Dropdown with every option; the current one is checked.
                                let items = opts
                                    .iter()
                                    .enumerate()
                                    .map(|(k, o)| crate::ui::menu::MenuItem::new(*o, Action::SetSetting(d.key, k as i32)).checked(k as i32 == v))
                                    .collect();
                                sys.actions.push(Action::ContextMenu(items));
                            }
                            (1, Kind::Choice(_)) => crate::tz::set_setting(d.key, v - 1),
                            (2, Kind::Choice(_)) => crate::tz::set_setting(d.key, if right { v - 1 } else { v + 1 }),
                            (3, Kind::Slider { .. }) => {
                                let track = Rect::new(rect.x + 8, rect.y, rect.w - 16, rect.h);
                                self.set_slider(i, track, x);
                                self.drag = Some((i, track));
                            }
                            _ => {}
                        }
                        self.highlight = Some(d.key);
                        crate::ui::save_settings(sys);
                    }
                    _ => {}
                }
                true
            }
        }
    }

    fn key(&mut self, k: KeyEvent, _sys: &mut Sys) -> bool {
        if self.search_focus {
            match k.key {
                Key::Escape => {
                    self.search_focus = false;
                    self.query.clear();
                }
                Key::Enter => self.search_focus = false,
                key => {
                    widgets::edit_line(&mut self.query, key);
                    self.scroll = 0;
                }
            }
            return true;
        }
        match k.key {
            Key::Down => self.cat = (self.cat + 1) % CATEGORIES.len(),
            Key::Up => self.cat = (self.cat + CATEGORIES.len() - 1) % CATEGORIES.len(),
            Key::PageDown => self.scroll += 300,
            Key::PageUp => self.scroll -= 300,
            Key::Char('f') if k.mods.ctrl => self.search_focus = true,
            Key::Char(c) if !k.mods.ctrl && !c.is_control() => {
                self.search_focus = true;
                self.query.push(c);
            }
            _ => return false,
        }
        self.scroll = self.scroll.max(0);
        true
    }
}
