//! Installer media: a hybrid ISO (El Torito UEFI boot for DVD/VMs + MBR ESP for USB sticks).
//! Built by tools/ghostimg on the host (which compiles this file too) and by Settings >
//! Create bootable media inside GH.OS.T, which adds the user's chosen presets under
//! \GHOST\preset. No external ISO software needed.

use super::fat::{self, ByteIo, FatFs};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// In-memory volume used to build the FAT boot image.
pub struct MemIo(pub Vec<u8>);

impl ByteIo for MemIo {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        let o = off as usize;
        buf.copy_from_slice(self.0.get(o..o + buf.len()).ok_or("read past end")?);
        Ok(())
    }
    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        let o = off as usize;
        self.0.get_mut(o..o + data.len()).ok_or("write past end")?.copy_from_slice(data);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
}

pub const MEDIA_CFG: &str = "mode=installer\n# GH.OS.T installation media. The boot menu offers Live, Install and Safe mode.\n";

const README: &str = "GH.OS.T installation media\r\n\
==========================\r\n\r\n\
Boot this disc or USB stick on a UEFI PC (Secure Boot off) or in a virtual machine.\r\n\
The boot menu offers: Live (try without installing), Install GH.OS.T, Safe mode.\r\n\
Installation works completely offline.\r\n\r\n\
USB stick: write ghost.iso or ghost-usb.img with Rufus (DD mode), balenaEtcher or dd.\r\n";

/// Folder in the boot image holding presets (settings.conf, wifi.conf, account.conf,
/// drivers.conf) that a live session or installation from this media starts with.
pub const PRESET_DIR: &str = "/GHOST/preset";

/// Build the FAT16 EFI boot image (\EFI\BOOT\BOOTX64.EFI + \GHOST\media.cfg + presets).
pub fn efiboot_image(efi: &[u8], presets: &[(&str, &[u8])], clock: fat::Clock) -> Result<Vec<u8>, String> {
    let extra: usize = presets.iter().map(|p| p.1.len()).sum();
    let mib = ((efi.len() + extra) / (1024 * 1024) + 6).max(8);
    let mut io = MemIo(vec![0u8; mib * 1024 * 1024]);
    fat::format_fat16(&mut io, "GHOSTBOOT", 0x6057_1501)?;
    let mut fs = FatFs::open(io, false, clock)?;
    for d in ["/EFI", "/EFI/BOOT", "/GHOST"] {
        fs.mkdir(d)?;
    }
    fs.write("/EFI/BOOT/BOOTX64.EFI", efi)?;
    fs.write("/GHOST/media.cfg", MEDIA_CFG.as_bytes())?;
    if !presets.is_empty() {
        fs.mkdir(PRESET_DIR)?;
        for (name, data) in presets {
            fs.write(&format!("{PRESET_DIR}/{name}"), data)?;
        }
    }
    Ok(fs.into_inner().0)
}

fn both16(v: u16) -> [u8; 4] {
    let mut b = [0u8; 4];
    b[..2].copy_from_slice(&v.to_le_bytes());
    b[2..].copy_from_slice(&v.to_be_bytes());
    b
}

fn both32(v: u32) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[..4].copy_from_slice(&v.to_le_bytes());
    b[4..].copy_from_slice(&v.to_be_bytes());
    b
}

fn dir_record(name: &[u8], lba: u32, size: u32, is_dir: bool, date: [u8; 7]) -> Vec<u8> {
    let mut r = vec![0u8; 33];
    r[2..10].copy_from_slice(&both32(lba));
    r[10..18].copy_from_slice(&both32(size));
    r[18..25].copy_from_slice(&date);
    r[25] = if is_dir { 2 } else { 0 };
    r[28..32].copy_from_slice(&both16(1));
    r[32] = name.len() as u8;
    r.extend_from_slice(name);
    if r.len() % 2 == 1 {
        r.push(0);
    }
    r[0] = r.len() as u8;
    r
}

fn pad_str(buf: &mut [u8], s: &str) {
    buf.fill(b' ');
    let n = s.len().min(buf.len());
    buf[..n].copy_from_slice(&s.as_bytes()[..n]);
}

/// Build a hybrid ISO. Returns the image bytes.
pub fn build_iso(efi: &[u8], presets: &[(&str, &[u8])], clock: fat::Clock, volume_id: &str) -> Result<Vec<u8>, String> {
    const B: usize = 2048;
    let boot = efiboot_image(efi, presets, clock)?;
    let (y, mo, d, h, mi, s) = clock();
    let date = [(y - 1900) as u8, mo as u8, d as u8, h as u8, mi as u8, s as u8, 0];
    let readme = README.as_bytes();
    // Layout (2048-byte blocks)
    let lba_catalog = 19u32;
    let lba_lpath = 20u32;
    let lba_mpath = 21u32;
    let lba_root = 22u32;
    let lba_readme = 23u32;
    let lba_boot = (lba_readme as usize + readme.len().div_ceil(B)).next_multiple_of(16) as u32;
    let total_blocks = (lba_boot as usize + boot.len().div_ceil(B)).next_multiple_of(512); // pad to 1 MiB
    let mut iso = vec![0u8; total_blocks * B];

    // Root directory
    let mut root = Vec::new();
    root.extend(dir_record(&[0], lba_root, B as u32, true, date));
    root.extend(dir_record(&[1], lba_root, B as u32, true, date));
    root.extend(dir_record(b"EFIBOOT.IMG;1", lba_boot, boot.len() as u32, false, date));
    root.extend(dir_record(b"README.TXT;1", lba_readme, readme.len() as u32, false, date));
    iso[lba_root as usize * B..lba_root as usize * B + root.len()].copy_from_slice(&root);
    iso[lba_readme as usize * B..lba_readme as usize * B + readme.len()].copy_from_slice(readme);
    iso[lba_boot as usize * B..lba_boot as usize * B + boot.len()].copy_from_slice(&boot);

    // Path tables (root only): len, ext, lba, parent, name, pad
    let mut lp = vec![1u8, 0];
    lp.extend(lba_root.to_le_bytes());
    lp.extend(1u16.to_le_bytes());
    lp.extend([0u8, 0]);
    let mut mp = vec![1u8, 0];
    mp.extend(lba_root.to_be_bytes());
    mp.extend(1u16.to_be_bytes());
    mp.extend([0u8, 0]);
    iso[lba_lpath as usize * B..lba_lpath as usize * B + lp.len()].copy_from_slice(&lp);
    iso[lba_mpath as usize * B..lba_mpath as usize * B + mp.len()].copy_from_slice(&mp);

    // Primary volume descriptor
    let pvd = &mut iso[16 * B..17 * B];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1;
    pad_str(&mut pvd[8..40], "");
    pad_str(&mut pvd[40..72], volume_id);
    pvd[80..88].copy_from_slice(&both32(total_blocks as u32));
    pvd[120..124].copy_from_slice(&both16(1));
    pvd[124..128].copy_from_slice(&both16(1));
    pvd[128..132].copy_from_slice(&both16(B as u16));
    pvd[132..140].copy_from_slice(&both32(lp.len() as u32));
    pvd[140..144].copy_from_slice(&lba_lpath.to_le_bytes());
    pvd[148..152].copy_from_slice(&lba_mpath.to_be_bytes());
    let rr = dir_record(&[0], lba_root, B as u32, true, date);
    pvd[156..156 + 34].copy_from_slice(&rr[..34]);
    pad_str(&mut pvd[190..318], "GHOST_OS");
    pad_str(&mut pvd[318..446], "GH.OS.T");
    pad_str(&mut pvd[446..574], "GHOSTIMG");
    pad_str(&mut pvd[574..702], "GH.OS.T INSTALLER");
    pad_str(&mut pvd[702..813], "");
    let stamp = format!("{y:04}{mo:02}{d:02}{h:02}{mi:02}{s:02}00");
    for off in [813usize, 830] {
        pvd[off..off + 16].copy_from_slice(stamp.as_bytes());
    }
    for off in [847usize, 864] {
        pvd[off..off + 16].copy_from_slice(b"0000000000000000");
    }
    pvd[881] = 1;

    // El Torito boot record
    let br = &mut iso[17 * B..18 * B];
    br[0] = 0;
    br[1..6].copy_from_slice(b"CD001");
    br[6] = 1;
    br[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
    br[71..75].copy_from_slice(&lba_catalog.to_le_bytes());

    // Terminator
    let term = &mut iso[18 * B..19 * B];
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;

    // Boot catalog: validation entry (platform EFI) + default entry (no emulation)
    let cat = &mut iso[lba_catalog as usize * B..lba_catalog as usize * B + 64];
    cat[0] = 1;
    cat[1] = 0xEF;
    cat[30] = 0x55;
    cat[31] = 0xAA;
    let sum: u32 = (0..16).map(|i| u16::from_le_bytes([cat[i * 2], cat[i * 2 + 1]]) as u32).sum();
    let ck = (0x10000 - (sum & 0xFFFF)) as u16;
    cat[28..30].copy_from_slice(&ck.to_le_bytes());
    cat[32] = 0x88;
    cat[33] = 0;
    let sectors512 = (boot.len() / 512).min(0xFFFF) as u16;
    cat[38..40].copy_from_slice(&sectors512.to_le_bytes());
    cat[40..44].copy_from_slice(&lba_boot.to_le_bytes());

    // Hybrid MBR: one EFI System partition covering the FAT boot image, for USB sticks.
    let start512 = lba_boot * 4;
    let len512 = (boot.len() / 512) as u32;
    let m = &mut iso[0..512];
    let e = 446;
    m[e] = 0x00;
    m[e + 1..e + 4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    m[e + 4] = 0xEF;
    m[e + 5..e + 8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    m[e + 8..e + 12].copy_from_slice(&start512.to_le_bytes());
    m[e + 12..e + 16].copy_from_slice(&len512.to_le_bytes());
    m[440..444].copy_from_slice(&0x6057_150Du32.to_le_bytes());
    m[510] = 0x55;
    m[511] = 0xAA;
    Ok(iso)
}
