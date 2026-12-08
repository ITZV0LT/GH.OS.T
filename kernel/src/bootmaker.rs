//! Settings > Create bootable media: builds a GH.OS.T installation ISO from the running system
//! and saves it as a file or writes it to a USB drive. The user picks what it carries over from
//! this computer (settings, Wi-Fi networks, account, driver choices); those go into the boot
//! image under \GHOST\preset, and a live session or installation from the media starts with
//! them (see bootmedia::presets). Nothing is carried over unless switched on.

use crate::apps::Sys;
use crate::drivers::State;
use crate::settings;
use crate::storage::{self, Bus, volumes};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// The result of the last build, for the Settings page.
static LAST: spin::Mutex<Option<String>> = spin::Mutex::new(None);

pub fn last() -> Option<String> {
    LAST.lock().clone()
}

/// Labels of what the next ISO will carry over.
pub fn chosen() -> Vec<&'static str> {
    [("media_settings", "settings"), ("media_wifi", "Wi-Fi networks"), ("media_account", "user account"), ("media_drivers", "driver choices")]
        .iter()
        .filter(|(k, _)| settings::on(k))
        .map(|(_, l)| *l)
        .collect()
}

fn presets(sys: &Sys) -> Vec<(&'static str, Vec<u8>)> {
    let mut p = Vec::new();
    if settings::on("media_settings") {
        p.push(("settings.conf", settings::serialize().into_bytes()));
    }
    if settings::on("media_wifi") {
        if let Ok(t) = sys.vfs.read("/system/config/wifi.conf") {
            p.push(("wifi.conf", t));
        }
    }
    if settings::on("media_account") {
        if let Ok(t) = sys.vfs.read("/system/config/account.conf") {
            p.push(("account.conf", t));
        }
    }
    if settings::on("media_drivers") {
        let off: Vec<&str> = sys.drivers.entries.iter().filter(|e| e.state == State::Disabled).map(|e| e.driver.manifest().id).collect();
        p.push(("drivers.conf", off.join("\n").into_bytes()));
    }
    p
}

fn clock() -> (u32, u32, u32, u32, u32, u32) {
    let t = crate::ui::local_time();
    (t.year as u32, t.month, t.day, t.hour, t.minute, t.second)
}

/// The ISO image, presets included.
pub fn build(sys: &Sys) -> Result<Vec<u8>, String> {
    let efi = crate::bootmedia::payload().ok_or("The GH.OS.T system file isn't available: it couldn't be read from the boot drive at startup.")?;
    let p = presets(sys);
    let refs: Vec<(&str, &[u8])> = p.iter().map(|(n, d)| (*n, d.as_slice())).collect();
    let iso = crate::fs::media::build_iso(efi, &refs, clock, "GHOST_OS")?;
    crate::klog!("bootmaker: built a {} ISO carrying {:?}", crate::fs::human_size(iso.len() as u64), p.iter().map(|x| x.0).collect::<Vec<_>>());
    Ok(iso)
}

/// Where "Save ISO file" suggests saving.
pub fn default_path() -> String {
    let custom = if chosen().is_empty() { "" } else { "-custom" };
    format!("/home/ghost/Downloads/GH.OS.T-{}{custom}.iso", crate::VERSION)
}

/// Build the ISO and save it at `path` (a .iso is added if missing).
pub fn save(sys: &mut Sys, path: &str) -> Result<String, String> {
    let mut path = path.trim().to_string();
    if let Some(rest) = path.strip_prefix('~') {
        path = format!("/home/ghost{rest}");
    }
    if !path.starts_with('/') {
        return Err("Type a full path, like /home/ghost/Downloads/GH.OS.T.iso".into());
    }
    if !path.to_ascii_lowercase().ends_with(".iso") {
        path.push_str(".iso");
    }
    let iso = build(sys)?;
    sys.vfs.write(&path, &iso).map_err(|e| format!("Couldn't save {path}: {}", e.msg()))?;
    let msg = format!("Saved {path} ({})", crate::fs::human_size(iso.len() as u64));
    *LAST.lock() = Some(msg.clone());
    Ok(msg)
}

/// USB drives the ISO can be written to: (disk id, description).
pub fn usb_drives() -> Vec<(u32, String)> {
    storage::disks()
        .into_iter()
        .filter_map(|(id, d)| {
            let info = d.lock().info.clone();
            (matches!(info.bus, Bus::Usb | Bus::Sd) && info.removable && !info.write_protected && info.bytes() >= 64 * 1024 * 1024).then(|| (id, format!("{} ({})", info.model.trim(), crate::fs::human_size(info.bytes()))))
        })
        .collect()
}

/// Build the ISO and write it over the whole USB drive `disk_id`, like Rufus in DD mode.
pub fn write_usb(sys: &mut Sys, disk_id: u32) -> Result<String, String> {
    let disk = storage::disk(disk_id).ok_or("That USB drive is gone.")?;
    let info = disk.lock().info.clone();
    if !matches!(info.bus, Bus::Usb | Bus::Sd) || !info.removable {
        return Err("Only USB drives and SD cards can be written here.".into());
    }
    if info.write_protected {
        return Err("That drive is write-protected.".into());
    }
    if crate::storage::volumes::volumes().iter().any(|v| v.disk_id == disk_id && v.is_boot) {
        return Err("That's the drive GH.OS.T is running from.".into());
    }
    let iso = build(sys)?;
    if iso.len() as u64 > info.bytes() {
        return Err("The drive is too small for GH.OS.T.".into());
    }
    for v in volumes::volumes().into_iter().filter(|v| v.disk_id == disk_id && v.mount.is_some()) {
        let _ = volumes::unmount(&mut sys.vfs, &v.id);
    }
    {
        let mut d = disk.lock();
        // a stale GPT backup at the end of the drive would confuse firmware: clear the last MiB
        let tail = 1024 * 1024u64;
        if info.bytes() > iso.len() as u64 + tail {
            d.write_at(info.bytes() - tail, &alloc::vec![0u8; tail as usize])?;
        }
        d.write_at(0, &iso)?;
        d.flush()?;
    }
    volumes::mark_dirty();
    let msg = format!("Wrote GH.OS.T to {} ({})", info.model.trim(), crate::fs::human_size(iso.len() as u64));
    *LAST.lock() = Some(msg.clone());
    crate::klog!("bootmaker: {msg}");
    Ok(msg)
}
