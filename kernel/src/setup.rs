//! First-boot filesystem layout and demo content.

use crate::drivers::Registry;
use crate::formats::{self, image::Image};
use crate::fs::Vfs;
use crate::gfx::{Canvas, wallpaper};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

const WELCOME: &str = "Welcome to GH.OS.T
==================

GH.OS.T is a lightweight, open-source operating system written from scratch in Rust.

Getting around
  - Ghost button / Super key ... Home menu (search apps, settings and files)
  - Ctrl+Shift+Esc ............. Task Manager
  - Ctrl+Alt+T ................. Terminal
  - Alt+Tab / Alt+F4 ........... switch / close windows
  - Drag a window to the top or a side edge to snap it

Things to try
  - Downloads: open invoice.pdf. It's really a Windows program in disguise, and
    Watchdog will quarantine it.
  - Downloads: mystery_file has no extension. Explorer still knows it's a PNG.
  - Open project-backup.zip or logs.tar.gz in the Archive Manager.
  - Disk Manager reads the GPT partition table inside demo-disk.img.
  - Pictures: open an image and press 'Set as wallpaper'.
  - Settings has 140 options. Type in the Home search to jump straight to one.

Saving: when GH.OS.T boots from a USB stick, your home folder and settings are
stored in the \\GHOST folder on that stick. When it can't (a read-only medium),
it runs from RAM and nothing is saved.
";

const ROADMAP: &str = "GH.OS.T roadmap
===============

[done] Phase 1  UEFI boot, desktop shell, window manager, settings, driver framework
[done]          PS/2 keyboard + mouse, PCI, RTC, framebuffer, serial
[done]          VFS + RAM filesystem, content-based file identification
[done]          Watchdog engine (signatures, disguise detection, heuristics, quarantine)
[done]          GPT / MBR / APM parsing, ZIP / TAR / gzip, PNG / BMP / QOI / PPM
[next] Phase 2  Interrupts + scheduler, AHCI, NVMe, xHCI + USB mass storage, USB HID
       Phase 3  FAT12/16/32 + exFAT (read/write), ext2/3/4, ISO 9660 / UDF, auto-mount prompt
       Phase 4  Loadable driver/format modules (sandboxed), install/remove from Settings
       Phase 5  7z, RAR (read), XZ, bzip2, Zstandard, CAB, JPEG, GIF, WebP
       Phase 6  NTFS, HFS+, APFS, btrfs, XFS, ReFS (read first, write when proven safe)
       Phase 7  LUKS, BitLocker, VeraCrypt, FileVault unlock (with your key)
       Phase 8  Networking: Realtek/Killer, Intel e1000, virtio; Intel AX200 Wi-Fi
       Phase 9  Installer: write GH.OS.T to USB / install to disk
";

/// Starter files for a fresh installation (paths relative to the home folder).
pub fn installed_home() -> Vec<(String, Vec<u8>)> {
    alloc::vec![
        ("Documents/Welcome.txt".into(), WELCOME.as_bytes().to_vec()),
        ("Documents/Roadmap.md".into(), ROADMAP.as_bytes().to_vec()),
        ("Desktop/Read me first.txt".into(), WELCOME.as_bytes().to_vec()),
        ("Pictures/spectral.png".into(), png_of_wallpaper(0, 0x3EE6FF, 640, 360)),
        ("Pictures/aurora.png".into(), png_of_wallpaper(1, 0x3DFFB0, 640, 360)),
        ("Pictures/nebula.png".into(), png_of_wallpaper(2, 0xA97CFF, 640, 360)),
    ]
}

fn png_of_wallpaper(index: usize, accent: u32, w: i32, h: i32) -> Vec<u8> {
    let mut c = Canvas::new(w, h);
    wallpaper::render(&mut c, index, accent);
    let img = Image { w: w as u32, h: h as u32, px: c.buf.iter().map(|p| p | 0xFF00_0000).collect() };
    formats::image::encode_png(&img)
}

fn bmp_gradient(w: u32, h: u32) -> Vec<u8> {
    let stride = (w * 3).div_ceil(4) * 4;
    let size = 54 + stride * h;
    let mut d = Vec::with_capacity(size as usize);
    d.extend_from_slice(b"BM");
    d.extend_from_slice(&size.to_le_bytes());
    d.extend_from_slice(&[0, 0, 0, 0]);
    d.extend_from_slice(&54u32.to_le_bytes());
    d.extend_from_slice(&40u32.to_le_bytes());
    d.extend_from_slice(&w.to_le_bytes());
    d.extend_from_slice(&h.to_le_bytes());
    d.extend_from_slice(&1u16.to_le_bytes());
    d.extend_from_slice(&24u16.to_le_bytes());
    d.extend_from_slice(&[0u8; 24]);
    for y in 0..h {
        for x in 0..w {
            let r = (x * 255 / w) as u8;
            let g = (y * 200 / h) as u8;
            d.extend_from_slice(&[255 - r / 2, g, r / 3]);
        }
        for _ in 0..(stride - w * 3) {
            d.push(0);
        }
    }
    d
}

/// A harmless file with a PE header, used to demonstrate disguise detection.
fn fake_pe() -> Vec<u8> {
    let mut d = alloc::vec![0u8; 512];
    d[0] = b'M';
    d[1] = b'Z';
    d[0x3C] = 0x80;
    d[0x80..0x84].copy_from_slice(b"PE\0\0");
    d[0x84] = 0x64;
    d[0x85] = 0x86;
    let msg = b"GH.OS.T demo: this program does nothing. It exists to show Watchdog's disguise detection.";
    d[0x100..0x100 + msg.len()].copy_from_slice(msg);
    d
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = alloc::vec![0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 3];
    out.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(data, 6));
    out.extend_from_slice(&formats::crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

fn demo_disk() -> Vec<u8> {
    let mut d = crate::partition::build_demo_gpt(
        8192,
        &[
            ("C12A7328-F81F-11D2-BA4B-00A0C93EC93B", "EFI system partition", 2048, 3071),
            ("0FC63DAF-8483-4772-8E79-3D69D8477DE4", "linux-root", 3072, 5119),
            ("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", "Windows data", 5120, 8158),
        ],
    );
    // Filesystem signatures so Disk Manager can identify what's inside each partition.
    let fat = 2048 * 512;
    d[fat + 82..fat + 90].copy_from_slice(b"FAT32   ");
    d[fat + 510] = 0x55;
    d[fat + 511] = 0xAA;
    let ext = 3072 * 512;
    d[ext + 1080] = 0x53;
    d[ext + 1081] = 0xEF;
    let ntfs = 5120 * 512;
    d[ntfs + 3..ntfs + 11].copy_from_slice(b"NTFS    ");
    d
}

/// If we booted from a writable FAT volume tagged with our boot id, mount its \GHOST folders
/// over /home/ghost and /system/config. Returns true when persistence is active.
pub fn mount_persistence(vfs: &mut Vfs) -> bool {
    use crate::storage::volumes;
    let Some(boot) = volumes::volumes().into_iter().find(|v| v.is_boot) else {
        crate::klog!("persistence: boot volume not found; using RAM only");
        return false;
    };
    if let Err(e) = volumes::mount(vfs, &boot.id, true) {
        crate::klog!("persistence: can't mount boot volume: {e}");
        return false;
    }
    vfs.mkdir_all("/home");
    vfs.mkdir_all("/system");
    // Installed systems keep files on a separate data partition named in install.cfg.
    let data = volumes::install_value("data").and_then(|uuid| volumes::volumes().into_iter().find(|v| v.part.uuid.eq_ignore_ascii_case(&uuid)));
    let store = match &data {
        Some(d) => {
            if let Err(e) = volumes::mount(vfs, &d.id, true) {
                crate::klog!("persistence: can't mount the data partition: {e}");
                return false;
            }
            d.id.clone()
        }
        None => boot.id.clone(),
    };
    let ok = volumes::mount_subdir(vfs, &store, "/GHOST/home", "/home/ghost").is_ok()
        && volumes::mount_subdir(vfs, &store, "/GHOST/config", "/system/config").is_ok();
    match (ok, &data) {
        (false, _) => crate::klog!("persistence: failed"),
        (true, Some(d)) => crate::klog!("persistence: home and settings in \\GHOST on {} ({})", d.display_name(), d.fs_type.unwrap_or("?")),
        (true, None) => crate::klog!("persistence: home and settings on the boot volume"),
    }
    ok
}

pub fn seed(vfs: &mut Vfs, persistent: bool) {
    for dir in [
        "/home/ghost/Desktop",
        "/home/ghost/Documents",
        "/home/ghost/Downloads",
        "/home/ghost/Pictures",
        "/home/ghost/Music",
        "/system/config",
        "/system/drivers",
        "/system/modules",
        "/system/watchdog/quarantine",
        "/mnt",
    ] {
        vfs.mkdir_all(dir);
    }
    // Demo content goes in once; on a persistent stick it stays where you put it.
    if persistent && vfs.exists("/home/ghost/.ghost-seeded") {
        return;
    }
    let w = |vfs: &mut Vfs, p: &str, d: &[u8]| {
        let _ = vfs.write(p, d);
    };
    w(vfs, "/home/ghost/Documents/Welcome.txt", WELCOME.as_bytes());
    w(vfs, "/home/ghost/Documents/Roadmap.md", ROADMAP.as_bytes());
    w(vfs, "/home/ghost/Desktop/Read me first.txt", WELCOME.as_bytes());
    w(vfs, "/home/ghost/Documents/notes.dat", b"Shopping list\n- coffee\n- USB stick (32 GB)\n- thermal paste\n");
    w(vfs, "/home/ghost/Documents/.hidden-config", b"# hidden files are shown when Settings > Files > Show hidden files is on\n");
    w(vfs, "/home/ghost/Documents/data.json", b"{\n  \"name\": \"GH.OS.T\",\n  \"phase\": 1,\n  \"language\": \"Rust\"\n}\n");

    w(vfs, "/home/ghost/Pictures/spectral.png", &png_of_wallpaper(0, 0x3EE6FF, 640, 360));
    w(vfs, "/home/ghost/Pictures/aurora.png", &png_of_wallpaper(1, 0x3DFFB0, 640, 360));
    w(vfs, "/home/ghost/Pictures/nebula.png", &png_of_wallpaper(2, 0xA97CFF, 640, 360));
    w(vfs, "/home/ghost/Pictures/gradient.bmp", &bmp_gradient(320, 200));

    // Downloads: a mix of real, disguised and suspicious files.
    let png = png_of_wallpaper(3, 0x3EE6FF, 320, 180);
    w(vfs, "/home/ghost/Downloads/mystery_file", &png);
    w(vfs, "/home/ghost/Downloads/invoice.pdf", &fake_pe());
    w(vfs, "/home/ghost/Downloads/holiday-photo.jpg.exe", &fake_pe());
    let mut eicar = Vec::from(&b"GH.OS.T Watchdog test file. Contains the marker "[..]);
    eicar.extend_from_slice(b"EICAR-STANDARD-");
    eicar.extend_from_slice(b"ANTIVIRUS-TEST-FILE (marker only, not the full test string).\n");
    w(vfs, "/home/ghost/Downloads/watchdog-test.txt", &eicar);
    w(
        vfs,
        "/home/ghost/Downloads/cleanup-helper.sh",
        b"#!/bin/sh\n# Demo for Watchdog heuristics. Never runs; GH.OS.T has no shell interpreter for it.\nvssadmin delete shadows /all /quiet\nwevtutil cl System\n",
    );
    w(vfs, "/home/ghost/Downloads/autorun.inf", b"[autorun]\nopen=setup.exe\nicon=setup.exe,0\n");

    let files: Vec<(String, Vec<u8>)> = alloc::vec![
        ("Documents/".into(), Vec::new()),
        ("Documents/Welcome.txt".into(), WELCOME.as_bytes().to_vec()),
        ("Documents/Roadmap.md".into(), ROADMAP.as_bytes().to_vec()),
        ("Pictures/".into(), Vec::new()),
        ("Pictures/nebula.png".into(), png_of_wallpaper(2, 0xA97CFF, 320, 180)),
    ];
    w(vfs, "/home/ghost/Downloads/project-backup.zip", &formats::zip::write(&files));
    let logs: Vec<(String, Vec<u8>)> = alloc::vec![
        ("logs/".into(), Vec::new()),
        ("logs/boot.log".into(), b"[0.000] GH.OS.T demo log\n[0.120] drivers started\n".to_vec()),
        ("logs/watchdog.log".into(), b"no events\n".to_vec()),
        ("../../etc/evil".into(), b"blocked by path traversal protection\n".to_vec()),
    ];
    w(vfs, "/home/ghost/Downloads/logs.tar.gz", &gzip(&formats::tar::write(&logs)));
    w(vfs, "/home/ghost/Downloads/demo-disk.img", &demo_disk());
    w(vfs, "/home/ghost/.ghost-seeded", b"GH.OS.T first-boot content was created. Delete this file to recreate it.\n");
    crate::klog!("setup: home folder seeded");
}

pub fn write_driver_manifests(vfs: &mut Vfs, reg: &Registry) {
    for e in &reg.entries {
        let m = e.driver.manifest();
        let text = format!(
            "id = \"{}\"\nname = \"{}\"\nversion = \"{}\"\nkind = \"{}\"\nessential = {}\ndescription = \"{}\"\nstate = \"{}\"\n",
            m.id,
            m.name,
            m.version,
            m.kind.name(),
            m.essential,
            m.description,
            e.state.label()
        );
        let _ = vfs.write(&format!("/system/drivers/{}.manifest", m.id), text.as_bytes());
    }
}
