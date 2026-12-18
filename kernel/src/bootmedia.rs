//! Everything that has to happen while the firmware is still in charge: identifying the boot
//! medium, keeping a copy of the GH.OS.T binary for the installer, and the boot menu.

use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, FrameBuffer, Rect, blend};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use uefi::boot;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Media {
    /// Installation DVD / USB stick (has \GHOST\media.cfg).
    Installer,
    /// A disk GH.OS.T was installed to (has \GHOST\install.cfg).
    Installed,
    /// A development / portable stick (neither file).
    Portable,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Normal,
    Live,
    Install,
    Safe,
}

pub struct Probe {
    pub media: Media,
    pub boot_id: Option<String>,
    pub install_cfg: Option<String>,
}

static PAYLOAD: spin::Once<Vec<u8>> = spin::Once::new();
/// The partition GH.OS.T was started from: (first block, blocks), from UEFI's device path.
static BOOT_PART: spin::Once<(u64, u64)> = spin::Once::new();

/// Where the boot partition starts and how many blocks it has (None if the firmware didn't say).
/// The installer uses it to keep the drive it runs from off its list of targets.
pub fn boot_partition() -> Option<(u64, u64)> {
    BOOT_PART.get().copied()
}

/// Read the boot partition's place on its disk from the loaded image's device path.
fn find_boot_partition() -> Option<(u64, u64)> {
    use uefi::proto::device_path::DevicePath;
    use uefi::proto::device_path::media::HardDrive;
    use uefi::proto::loaded_image::LoadedImage;
    let dev = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle()).ok()?.device()?;
    let dp = boot::open_protocol_exclusive::<DevicePath>(dev).ok()?;
    for node in dp.node_iter() {
        if let Ok(hd) = <&HardDrive>::try_from(node) {
            return Some((hd.partition_start(), hd.partition_size()));
        }
    }
    None
}
/// The EFI system partition we started from, as a boot menu entry names it (GPT disks only).
fn boot_esp() -> Option<crate::bootmgr::Esp> {
    use uefi::proto::device_path::DevicePath;
    use uefi::proto::device_path::media::{HardDrive, PartitionSignature};
    use uefi::proto::loaded_image::LoadedImage;
    let dev = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle()).ok()?.device()?;
    let dp = boot::open_protocol_exclusive::<DevicePath>(dev).ok()?;
    for node in dp.node_iter() {
        if let Ok(hd) = <&HardDrive>::try_from(node) {
            let PartitionSignature::Guid(g) = hd.partition_signature() else { return None };
            return Some(crate::bootmgr::Esp { slot: hd.partition_number(), start: hd.partition_start(), size: hd.partition_size(), guid: g.to_bytes() });
        }
    }
    None
}

/// An installed GH.OS.T keeps the boot menu the way the installation asked (install.cfg
/// "boot=only|default|keep"): its entry there, first, other systems out of the boot order.
/// Done now, while the firmware is in charge, so it also works on firmware that fails when
/// asked later, and it undoes a Windows update that put Windows Boot Manager back on top.
fn keep_boot_menu(cfg: &str) {
    let Some(policy) = cfg.lines().find_map(|l| l.strip_prefix("boot=")).and_then(crate::bootmgr::Policy::parse) else { return };
    let Some(esp) = boot_esp() else {
        crate::klog!("boot menu: started from a disk without GPT; left as it is");
        return;
    };
    match crate::bootmgr::ensure(&esp, policy) {
        Ok(c) if c.is_empty() => crate::klog!("boot menu: as it should be ({})", policy.name()),
        Ok(c) => {
            for l in c {
                crate::klog!("boot menu: {l}");
            }
        }
        Err(e) => crate::klog!("boot menu: {e}"),
    }
}

static PRESETS: spin::Once<Vec<(&'static str, Vec<u8>)>> = spin::Once::new();
static MODE: spin::Once<(Media, Mode)> = spin::Once::new();

/// The GH.OS.T binary we booted from (what the installer copies to the target disk).
pub fn payload() -> Option<&'static [u8]> {
    PAYLOAD.get().map(|v| v.as_slice())
}

/// Files baked into custom installation media by Settings > Create bootable media
/// (settings.conf, wifi.conf, account.conf, drivers.conf from \GHOST\preset).
pub fn presets() -> &'static [(&'static str, Vec<u8>)] {
    PRESETS.get().map(|v| v.as_slice()).unwrap_or(&[])
}

/// Give a session from custom media its presets: they become this session's configuration
/// (the media itself is read-only, so the files only live in memory) and the installer
/// carries them to the new system.
pub fn apply_presets(vfs: &mut crate::fs::Vfs) {
    for (name, data) in presets() {
        let path = alloc::format!("/system/config/{name}");
        if vfs.read(&path).is_err() {
            let _ = vfs.write(&path, data);
            crate::klog!("boot media: preset {name} applied");
        }
    }
}

pub fn media() -> Media {
    MODE.get().map(|m| m.0).unwrap_or(Media::Portable)
}

pub fn mode() -> Mode {
    MODE.get().map(|m| m.1).unwrap_or(Mode::Normal)
}

pub fn set_mode(media: Media, mode: Mode) {
    MODE.call_once(|| (media, mode));
}

/// Look at the boot volume through the firmware's filesystem driver.
pub fn probe() -> Probe {
    let mut p = Probe { media: Media::Portable, boot_id: None, install_cfg: None };
    if let Some(part) = find_boot_partition() {
        crate::klog!("boot media: partition at block {} ({} blocks)", part.0, part.1);
        BOOT_PART.call_once(|| part);
    }
    let sfs = match boot::get_image_file_system(boot::image_handle()) {
        Ok(s) => s,
        Err(e) => {
            crate::klog!("boot media: no filesystem on the boot device: {e:?}");
            return p;
        }
    };
    let mut fs = uefi::fs::FileSystem::new(sfs);
    if fs.read(uefi::cstr16!("GHOST\\media.cfg")).is_ok() {
        p.media = Media::Installer;
    } else if let Ok(d) = fs.read(uefi::cstr16!("GHOST\\install.cfg")) {
        p.media = Media::Installed;
        let cfg = String::from_utf8_lossy(&d).into_owned();
        keep_boot_menu(&cfg);
        p.install_cfg = Some(cfg);
    }
    // Keep our own binary: once the firmware is gone we may not be able to read this medium
    // (USB sticks need the xHCI driver), but the installer still needs to copy it.
    let own = fs.read(uefi::cstr16!("EFI\\GHOST\\ghost.efi")).or_else(|_| fs.read(uefi::cstr16!("EFI\\BOOT\\BOOTX64.EFI")));
    if let Ok(bin) = own {
        crate::klog!("boot media: {:?}, kernel image {} KiB kept for installation", p.media, bin.len() / 1024);
        PAYLOAD.call_once(|| bin);
    }
    if p.media == Media::Installer {
        let mut found = Vec::new();
        for (name, path) in [
            ("settings.conf", uefi::cstr16!("GHOST\\preset\\settings.conf")),
            ("wifi.conf", uefi::cstr16!("GHOST\\preset\\wifi.conf")),
            ("account.conf", uefi::cstr16!("GHOST\\preset\\account.conf")),
            ("drivers.conf", uefi::cstr16!("GHOST\\preset\\drivers.conf")),
        ] {
            if let Ok(d) = fs.read(path) {
                found.push((name, d));
            }
        }
        if !found.is_empty() {
            crate::klog!("boot media: custom media with presets {:?}", found.iter().map(|f| f.0).collect::<Vec<_>>());
            PRESETS.call_once(|| found);
        }
        return p; // read-only by design; never write to the installer
    }
    let path = uefi::cstr16!("GHOST\\boot.id");
    if let Ok(d) = fs.read(path) {
        let s = String::from_utf8_lossy(&d).trim().to_string();
        if !s.is_empty() {
            p.boot_id = Some(s);
            return p;
        }
    }
    let id = alloc::format!("{:016x}", crate::arch::rdtsc().wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x6057_0000_0000);
    if fs.create_dir_all(uefi::cstr16!("GHOST")).is_ok() && fs.write(path, id.as_bytes()).is_ok() {
        p.boot_id = Some(id);
    } else {
        crate::klog!("boot media: read-only medium, running from RAM");
    }
    p
}

// ------------------------------------------------------------------ boot menu

const ITEMS: &[(&str, &str)] = &[
    ("Live", "Try GH.OS.T without installing. Nothing on this computer is changed."),
    ("Install GH.OS.T", "Set up GH.OS.T on a disk of this computer. Works completely offline."),
    ("Safe mode", "Minimal drivers and default settings, for troubleshooting."),
    ("Reboot", "Restart the computer."),
    ("Power off", "Turn the computer off."),
];

fn draw_menu(fb: &FrameBuffer, sel: usize, countdown: Option<u64>) {
    let (w, h) = (fb.width as i32, fb.height as i32);
    let mut c = Canvas::new(w, h);
    let accent = 0x3EE6FF;
    crate::gfx::wallpaper::render(&mut c, 4, accent);
    let (cx, cy) = (w / 2, h / 2);
    let top = cy - 260;
    for k in 0..5 {
        c.circle(cx as f32, (top + 60) as f32, 70.0 + k as f32 * 16.0, accent, 8);
    }
    icons::draw(&mut c, Icon::Ghost, Rect::new(cx - 48, top + 12, 96, 96), accent);
    font::draw_center(&mut c, 0, w, top + 130, "GH.OS.T", 0xCFEFFF, Style::Huge);
    font::draw_center(&mut c, 0, w, top + 172, &alloc::format!("installation media  -  version {}", env!("CARGO_PKG_VERSION")), 0x86A3B4, Style::Body);
    let pw = 620;
    let panel = Rect::new(cx - pw / 2, top + 214, pw, ITEMS.len() as i32 * 56 + 24);
    c.round_rect(panel, 14, 0x0C1118, 230);
    c.round_stroke(panel, 14, blend(0x1A2632, accent, 40), 255);
    for (i, (label, _)) in ITEMS.iter().enumerate() {
        let row = Rect::new(panel.x + 12, panel.y + 12 + i as i32 * 56, panel.w - 24, 50);
        if i == sel {
            c.round_rect(row, 10, blend(0x121A24, accent, 70), 255);
            c.round_rect(Rect::new(row.x, row.y + 12, 4, 26), 2, accent, 255);
        }
        let icon = [Icon::Ghost, Icon::Disk, Icon::Shield, Icon::Restart, Icon::Power][i];
        icons::draw(&mut c, icon, Rect::new(row.x + 20, row.y + 13, 24, 24), if i == sel { accent } else { 0x86A3B4 });
        font::draw(&mut c, row.x + 62, row.y + 15, label, if i == sel { 0xFFFFFF } else { 0xCFEFFF }, if i == sel { Style::Bold } else { Style::Body });
        font::draw(&mut c, row.right() - 40, row.y + 15, &alloc::format!("{}", i + 1), 0x4F6676, Style::Body);
    }
    let desc_y = panel.bottom() + 22;
    font::draw_center(&mut c, 0, w, desc_y, ITEMS[sel].1, 0xCFEFFF, Style::Body);
    let hint = match countdown {
        Some(s) => alloc::format!("Up/Down to choose  -  Enter to start  -  Live starts automatically in {s} s"),
        None => String::from("Up/Down to choose  -  Enter to start  -  1-5 for quick select"),
    };
    font::draw_center(&mut c, 0, w, desc_y + 32, &hint, 0x4F6676, Style::Body);
    font::draw_center(&mut c, 0, w, h - 40, "Secure Boot must be off. Everything here works without an internet connection.", 0x4F6676, Style::Body);
    fb.present(&c, c.bounds());
}

/// Show the menu (only on installer media) and return the chosen mode.
pub fn menu(fb: &FrameBuffer) -> Mode {
    use uefi::proto::console::text::{Key, ScanCode};
    let mut sel = 0usize;
    let mut deadline = Some(crate::time::uptime_ms() + 10_000);
    let mut last_sec = u64::MAX;
    let _ = uefi::system::with_stdin(|s| s.reset(false));
    loop {
        let now = crate::time::uptime_ms();
        let remaining = deadline.map(|d| d.saturating_sub(now) / 1000 + 1);
        if remaining != Some(last_sec) {
            draw_menu(fb, sel, remaining);
            last_sec = remaining.unwrap_or(u64::MAX - 1);
        }
        if deadline.is_some_and(|d| now >= d) {
            return Mode::Live;
        }
        let key = uefi::system::with_stdin(|s| s.read_key()).ok().flatten();
        let Some(key) = key else {
            boot::stall(core::time::Duration::from_millis(15));
            continue;
        };
        deadline = None;
        let prev = sel;
        let mut choose = false;
        match key {
            Key::Special(ScanCode::UP) => sel = (sel + ITEMS.len() - 1) % ITEMS.len(),
            Key::Special(ScanCode::DOWN) => sel = (sel + 1) % ITEMS.len(),
            Key::Special(ScanCode::HOME) => sel = 0,
            Key::Special(ScanCode::END) => sel = ITEMS.len() - 1,
            Key::Printable(c) => {
                let ch = char::from(c);
                if ch == '\r' || ch == '\n' || ch == ' ' {
                    choose = true;
                } else if let Some(d) = ch.to_digit(10) {
                    if (1..=ITEMS.len() as u32).contains(&d) {
                        sel = d as usize - 1;
                        choose = true;
                    }
                }
            }
            _ => {}
        }
        if choose {
            match sel {
                0 => return Mode::Live,
                1 => return Mode::Install,
                2 => return Mode::Safe,
                3 => uefi::runtime::reset(uefi::runtime::ResetType::COLD, uefi::Status::SUCCESS, None),
                _ => uefi::runtime::reset(uefi::runtime::ResetType::SHUTDOWN, uefi::Status::SUCCESS, None),
            }
        }
        if sel != prev {
            draw_menu(fb, sel, None);
        }
        last_sec = u64::MAX - 1;
    }
}
