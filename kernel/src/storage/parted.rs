//! Changing disks: new partition tables, partitions made in free space or deleted, and
//! formatting a partition (or a whole disk without a table) with a filesystem GH.OS.T writes.
//! GPT disks get any number of partitions; MBR disks their four primary ones.

use super::volumes;
use super::{Bus, Disk, PartIo};
use crate::fs::{apfs, exfat, ext4, fat, hfsplus, ntfs, Vfs};
use crate::install;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

const LINUX_TYPE: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
const HFS_TYPE: &str = "48465300-0000-11AA-AA11-00306543ECAC";
const APFS_TYPE: &str = "7C3457EF-0000-11AA-AA11-00306543ECAC";
/// Free space smaller than this isn't offered for new partitions.
pub const MIN_FREE: u64 = 8 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FsKind {
    ExFat,
    Ntfs,
    Fat32,
    Ext4,
    HfsPlus,
    Apfs,
}

impl FsKind {
    pub const ALL: [FsKind; 6] = [FsKind::ExFat, FsKind::Ntfs, FsKind::Fat32, FsKind::Ext4, FsKind::HfsPlus, FsKind::Apfs];

    pub fn name(self) -> &'static str {
        match self {
            FsKind::ExFat => "exFAT",
            FsKind::Ntfs => "NTFS",
            FsKind::Fat32 => "FAT32",
            FsKind::Ext4 => "ext4",
            FsKind::HfsPlus => "Mac OS Extended (HFS+)",
            FsKind::Apfs => "APFS",
        }
    }

    /// Who can use it, for the menus.
    pub fn about(self) -> &'static str {
        match self {
            FsKind::ExFat => "Windows, Mac and Linux, big files",
            FsKind::Ntfs => "Windows drives (Macs and Linux read it)",
            FsKind::Fat32 => "Almost any device, files up to 4 GB",
            FsKind::Ext4 => "Linux",
            FsKind::HfsPlus => "Macs, and Linux",
            FsKind::Apfs => "Macs (macOS 10.13 and later)",
        }
    }

    /// The longest name the filesystem keeps, in characters.
    pub fn label_max(self) -> usize {
        match self {
            FsKind::ExFat | FsKind::Fat32 => 11,
            FsKind::Ntfs => 32,
            FsKind::Ext4 => 16,
            FsKind::HfsPlus | FsKind::Apfs => 255,
        }
    }

    pub(crate) fn gpt_type(self) -> &'static str {
        match self {
            FsKind::ExFat | FsKind::Ntfs | FsKind::Fat32 => install::DATA_TYPE,
            FsKind::Ext4 => LINUX_TYPE,
            FsKind::HfsPlus => HFS_TYPE,
            FsKind::Apfs => APFS_TYPE,
        }
    }

    fn mbr_type(self) -> u8 {
        match self {
            FsKind::ExFat | FsKind::Ntfs => 0x07,
            FsKind::Fat32 => 0x0C,
            FsKind::Ext4 => 0x83,
            FsKind::HfsPlus | FsKind::Apfs => 0xAF,
        }
    }
}

/// What to do (the filesystem and name come separately).
#[derive(Clone, Debug)]
pub enum Op {
    /// Format a volume where it is.
    Format { id: String },
    /// A new partition over free space (first..=last LBA).
    NewPartition { disk: u32, first: u64, last: u64 },
    /// A new partition table with one partition filling the disk.
    Erase { disk: u32 },
}

// ---------------------------------------------------------------- reading the table

enum Table {
    Gpt { entries: Vec<u8>, first: u64, last: u64, guid: [u8; 16] },
    Mbr(Vec<u8>),
    None,
}

fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

fn le64(d: &[u8], o: usize) -> u64 {
    le32(d, o) as u64 | (le32(d, o + 4) as u64) << 32
}

fn read_table(read: &mut dyn FnMut(u64, usize) -> Vec<u8>, ss: u64) -> Table {
    let h = read(ss, ss as usize);
    if h.len() >= 92 && &h[..8] == b"EFI PART" && le32(&h, 80) == 128 && le32(&h, 84) == 128 {
        let entries = read(le64(&h, 72) * ss, 128 * 128);
        let mut guid = [0u8; 16];
        guid.copy_from_slice(&h[56..72]);
        return Table::Gpt { entries, first: le64(&h, 40), last: le64(&h, 48), guid };
    }
    // an MBR, even one with no partitions yet (just made by Erase)
    let s0 = read(0, 512);
    if s0.len() == 512 && s0[510] == 0x55 && s0[511] == 0xAA && !looks_like_boot_sector(&s0) {
        return Table::Mbr(s0);
    }
    Table::None
}

/// FAT, exFAT and NTFS boot sectors end in 55 AA too: a jump instruction gives them away.
fn looks_like_boot_sector(s: &[u8]) -> bool {
    (s[0] == 0xEB || s[0] == 0xE9) && (&s[3..11] == b"NTFS    " || &s[3..11] == b"EXFAT   " || &s[82..87] == b"FAT32" || &s[54..59] == b"FAT16" || &s[54..59] == b"FAT12")
}

/// Unallocated stretches of at least [`MIN_FREE`], aligned to 1 MiB, as (first, last) LBA.
/// A disk with no table at all (and no filesystem) counts as empty: a GPT is made first.
pub fn free_ranges(read: &mut dyn FnMut(u64, usize) -> Vec<u8>, sectors: u64, ss: u64, blank: bool) -> Vec<(u64, u64)> {
    let align = (1 << 20) / ss;
    let es = 128 * 128 / ss;
    let (lo, hi, mut used) = match read_table(read, ss) {
        Table::Gpt { entries, first, last, .. } => {
            let used = (0..128).map(|i| &entries[i * 128..i * 128 + 128]).filter(|e| e[..16].iter().any(|&b| b != 0)).map(|e| (le64(e, 32), le64(e, 40))).collect();
            (first, last, used)
        }
        Table::Mbr(s0) => {
            let used = (0..4)
                .map(|i| &s0[446 + i * 16..462 + i * 16])
                .filter(|e| e[4] != 0 && le32(e, 12) != 0)
                .map(|e| (le32(e, 8) as u64, le32(e, 8) as u64 + le32(e, 12) as u64 - 1))
                .collect();
            (1, sectors.min(1 << 32) - 1, used)
        }
        Table::None if blank => (2 + es, sectors.saturating_sub(2 + es), Vec::new()),
        Table::None => return Vec::new(),
    };
    used.sort();
    let mut out = Vec::new();
    let mut cursor = lo;
    for (a, b) in used.into_iter().chain(core::iter::once((hi + 1, hi + 1))) {
        let start = cursor.next_multiple_of(align).max(align);
        let end = (a.min(hi + 1) / align * align).saturating_sub(1);
        if end > start && (end - start + 1) * ss >= MIN_FREE {
            out.push((start, end));
        }
        cursor = cursor.max(b + 1);
    }
    out
}

/// A size typed by the user, in bytes: "500 MB", "1.5G", "2 TiB", "75%" (of `max`), or empty /
/// "all" for everything. Units are powers of 1024, as sizes are shown.
pub fn parse_size(text: &str, max: u64) -> Option<u64> {
    let t = text.trim().to_ascii_lowercase();
    if t.is_empty() || t == "all" || t == "max" {
        return Some(max);
    }
    let digits_end = t.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(t.len());
    let (num, unit) = t.split_at(digits_end);
    let (whole, frac) = num.split_once('.').unwrap_or((num, ""));
    let whole: u64 = if whole.is_empty() { 0 } else { whole.parse().ok()? };
    let frac = &frac[..frac.len().min(6)];
    let frac_val: u64 = if frac.is_empty() { 0 } else { frac.parse().ok()? };
    let frac_div = 10u64.pow(frac.len() as u32);
    let unit = unit.trim();
    if unit == "%" {
        let pct = whole.min(100);
        return Some(max / 100 * pct);
    }
    let mul: u64 = match unit.trim_end_matches('b').trim_end_matches('i') {
        "" if unit.is_empty() => 1 << 20, // a bare number means MiB
        "" => 1,                           // "b": bytes
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        "t" => 1 << 40,
        _ => return None,
    };
    Some(whole.checked_mul(mul)?.checked_add(frac_val.checked_mul(mul)? / frac_div)?.min(max))
}

// ---------------------------------------------------------------- changing the table

fn disk_rw(disk_id: u32) -> Result<(Disk, super::DiskInfo), String> {
    let disk = super::disk(disk_id).ok_or("That disk is gone.")?;
    let info = disk.lock().info.clone();
    if info.write_protected {
        return Err("That disk is write-protected.".into());
    }
    Ok((disk, info))
}

fn rd(disk: &Disk, off: u64, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len];
    let _ = disk.lock().read_at(off, &mut v);
    v
}

/// The disk holds GH.OS.T itself (its boot volume).
fn holds_system(disk_id: u32) -> bool {
    volumes::volumes().iter().any(|v| v.disk_id == disk_id && v.is_boot)
}

/// Write a fresh, empty table over the whole disk (GPT, or MBR when `gpt` is false). The first
/// and last MiB are cleared, so old tables and filesystem signatures don't linger.
fn new_table(disk_id: u32, gpt: bool) -> Result<(), String> {
    let (disk, info) = disk_rw(disk_id)?;
    let ss = info.sector_size as u64;
    let mib = 1u64 << 20;
    let bytes = info.bytes();
    {
        let mut d = disk.lock();
        d.write_at(0, &vec![0u8; mib.min(bytes) as usize])?;
        if bytes > 2 * mib {
            d.write_at(bytes - mib, &vec![0u8; mib as usize])?;
        }
    }
    if gpt {
        let g = install::geometry(&disk);
        install::write_tables(&disk, &g, &vec![0u8; 128 * 128], &install::random_guid())
    } else {
        let mut s0 = vec![0u8; ss as usize];
        s0[440..444].copy_from_slice(&(install::rng() as u32).to_le_bytes());
        s0[510] = 0x55;
        s0[511] = 0xAA;
        let mut d = disk.lock();
        d.write_at(0, &s0)?;
        d.flush()
    }
}

/// Add a partition of `kind` over first..=last. Returns its first LBA and length in sectors.
fn add(disk_id: u32, first: u64, last: u64, kind: FsKind, name: &str) -> Result<(u64, u64), String> {
    let (disk, info) = disk_rw(disk_id)?;
    let ss = info.sector_size as u64;
    let mut read = |off: u64, len: usize| rd(&disk, off, len);
    match read_table(&mut read, ss) {
        Table::Gpt { mut entries, guid, .. } => {
            let slot = (0..128).find(|&i| entries[i * 128..i * 128 + 16].iter().all(|&b| b == 0)).ok_or("This disk's partition table is full.")?;
            let name = if name.is_empty() { "Basic data partition" } else { name };
            install::set_entry(&mut entries, slot, kind.gpt_type(), &install::random_guid(), first, last, name);
            let g = install::geometry(&disk);
            install::write_tables(&disk, &g, &entries, &guid)?;
        }
        Table::Mbr(mut s0) => {
            if last >= 1 << 32 {
                return Err("MBR disks can't use space past 2 TiB.".into());
            }
            let slot = (0..4).find(|i| s0[446 + i * 16 + 4] == 0).ok_or("This disk already has four partitions, the most an MBR disk can have.")?;
            let e = &mut s0[446 + slot * 16..462 + slot * 16];
            e.fill(0);
            // no cylinder/head/sector addresses: "use the LBA fields"
            e[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
            e[4] = kind.mbr_type();
            e[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
            e[8..12].copy_from_slice(&(first as u32).to_le_bytes());
            e[12..16].copy_from_slice(&((last - first + 1) as u32).to_le_bytes());
            let mut d = disk.lock();
            d.write_at(0, &s0[..512])?;
            d.flush()?;
        }
        Table::None => {
            new_table(disk_id, true)?;
            return add(disk_id, first, last, kind, name);
        }
    }
    Ok((first, last - first + 1))
}

/// Mark the partition starting at `start` as holding `kind` (after formatting it).
fn set_type(disk_id: u32, start: u64, kind: FsKind) -> Result<(), String> {
    let (disk, info) = disk_rw(disk_id)?;
    let ss = info.sector_size as u64;
    let mut read = |off: u64, len: usize| rd(&disk, off, len);
    match read_table(&mut read, ss) {
        Table::Gpt { mut entries, guid, .. } => {
            let Some(i) = (0..128).find(|&i| entries[i * 128..i * 128 + 16].iter().any(|&b| b != 0) && le64(&entries, i * 128 + 32) == start) else { return Ok(()) };
            let ty = install::guid_bytes(kind.gpt_type());
            if entries[i * 128..i * 128 + 16] == ty {
                return Ok(());
            }
            entries[i * 128..i * 128 + 16].copy_from_slice(&ty);
            let g = install::geometry(&disk);
            install::write_tables(&disk, &g, &entries, &guid)
        }
        Table::Mbr(mut s0) => {
            let Some(i) = (0..4).find(|i| s0[446 + i * 16 + 4] != 0 && le32(&s0, 446 + i * 16 + 8) as u64 == start) else { return Ok(()) };
            if s0[446 + i * 16 + 4] == kind.mbr_type() {
                return Ok(());
            }
            s0[446 + i * 16 + 4] = kind.mbr_type();
            let mut d = disk.lock();
            d.write_at(0, &s0[..512])?;
            d.flush()
        }
        Table::None => Ok(()),
    }
}

// ---------------------------------------------------------------- formatting

fn unix_now() -> u64 {
    crate::drivers::rtc::epoch_now().max(0) as u64
}

/// Write an empty filesystem over first..first+sectors of a disk.
pub(crate) fn format_region(disk_id: u32, first: u64, sectors: u64, kind: FsKind, label: &str) -> Result<(), String> {
    let (disk, info) = disk_rw(disk_id)?;
    let ss = info.sector_size as u64;
    if matches!(kind, FsKind::ExFat | FsKind::Ntfs | FsKind::Fat32) && ss != 512 {
        return Err(format!("{} needs a disk with 512-byte sectors; this one has {ss}-byte sectors.", kind.name()));
    }
    let bytes = sectors * ss;
    if kind == FsKind::Fat32 && bytes > 2 << 40 {
        return Err("FAT32 volumes can't be bigger than 2 TiB. exFAT works on the same systems and has no such limit.".into());
    }
    let label: String = label.trim().chars().take(kind.label_max()).collect();
    let mut io = PartIo { disk: disk.clone(), start: first * ss, len: bytes };
    let r = match kind {
        FsKind::ExFat => exfat::format(&mut io, &label, install::rng() as u32),
        // the boot sector names the partition's first sector (Windows wants it there)
        FsKind::Ntfs => ntfs::format(&mut io, &label, install::rng(), unix_now, first.min(u32::MAX as u64) as u32),
        FsKind::Fat32 => fat::format_fat32(&mut io, &label, install::rng() as u32),
        FsKind::Ext4 => ext4::format(&mut io, &label, install::rng(), unix_now),
        FsKind::HfsPlus => hfsplus::format(&mut io, &label, unix_now, false),
        FsKind::Apfs => apfs::format(&mut io, &label, unix_now() * 1_000_000_000, install::rng(), false),
    };
    let flushed = disk.lock().flush();
    r.and(flushed)?;
    set_type(disk_id, first, kind)
}

/// Can this volume be formatted or deleted? (Not GH.OS.T's own drive, or the boot partition
/// on its disk.)
pub fn protected(v: &volumes::Volume) -> Option<&'static str> {
    if v.is_boot {
        return Some("GH.OS.T is running from this drive.");
    }
    if v.part.type_name == "EFI System" && holds_system(v.disk_id) {
        return Some("This is the boot partition of the disk GH.OS.T runs from.");
    }
    None
}

/// Can this disk be erased?
pub fn disk_protected(disk_id: u32) -> Option<&'static str> {
    if holds_system(disk_id) {
        return Some("GH.OS.T is running from this disk.");
    }
    None
}

/// Run `op`, formatting with `kind`. Volumes it touches are unmounted first. Returns the disk
/// and first LBA of the new filesystem (the caller rescans and mounts it).
pub fn run(vfs: &mut Vfs, op: &Op, kind: FsKind, label: &str) -> Result<(u32, u64), String> {
    let r = match op {
        Op::Format { id } => {
            let v = volumes::find(id).ok_or("That drive is gone.")?;
            if let Some(why) = protected(&v) {
                return Err(why.into());
            }
            if v.mount.is_some() {
                volumes::unmount(vfs, id)?;
            }
            format_region(v.disk_id, v.part.start_lba, v.part.sectors, kind, label).map(|_| (v.disk_id, v.part.start_lba))
        }
        Op::NewPartition { disk, first, last } => {
            let (s, n) = add(*disk, *first, *last, kind, label)?;
            format_region(*disk, s, n, kind, label).map(|_| (*disk, s))
        }
        Op::Erase { disk } => {
            if let Some(why) = disk_protected(*disk) {
                return Err(why.into());
            }
            let (d, info) = disk_rw(*disk)?;
            for v in volumes::volumes().into_iter().filter(|v| v.disk_id == *disk && v.mount.is_some()) {
                volumes::unmount(vfs, &v.id)?;
            }
            // removable drives formatted FAT32 or exFAT get MBR, as Windows does, for cameras,
            // car stereos and the like; everything else GPT
            let mbr = matches!(info.bus, Bus::Usb | Bus::Sd) && info.removable && matches!(kind, FsKind::ExFat | FsKind::Fat32) && info.sectors <= 1 << 32;
            new_table(*disk, !mbr)?;
            let ss = info.sector_size as u64;
            let mut read = |off: u64, len: usize| rd(&d, off, len);
            let free = free_ranges(&mut read, info.sectors, ss, true);
            let (first, last) = free.into_iter().max_by_key(|(a, b)| b - a).ok_or("The disk is too small.")?;
            let (s, n) = add(*disk, first, last, kind, label)?;
            format_region(*disk, s, n, kind, label).map(|_| (*disk, s))
        }
    };
    volumes::mark_dirty();
    r
}

/// Delete a partition from its disk's table (its data stays on the disk until overwritten).
pub fn delete(vfs: &mut Vfs, id: &str) -> Result<(), String> {
    let v = volumes::find(id).ok_or("That drive is gone.")?;
    if let Some(why) = protected(&v) {
        return Err(why.into());
    }
    let (disk, info) = disk_rw(v.disk_id)?;
    let ss = info.sector_size as u64;
    let start = v.part.start_lba;
    let mut read = |off: u64, len: usize| rd(&disk, off, len);
    let table = read_table(&mut read, ss);
    if v.mount.is_some() {
        volumes::unmount(vfs, id)?;
    }
    let r = match table {
        Table::Gpt { mut entries, guid, .. } => {
            let i = (0..128).find(|&i| entries[i * 128..i * 128 + 16].iter().any(|&b| b != 0) && le64(&entries, i * 128 + 32) == start).ok_or("That partition isn't in the table any more.")?;
            entries[i * 128..i * 128 + 128].fill(0);
            let g = install::geometry(&disk);
            install::write_tables(&disk, &g, &entries, &guid)
        }
        Table::Mbr(mut s0) => {
            let i = (0..4)
                .find(|i| s0[446 + i * 16 + 4] != 0 && le32(&s0, 446 + i * 16 + 8) as u64 == start)
                .ok_or("Partitions inside an extended partition can't be deleted here yet.")?;
            s0[446 + i * 16..462 + i * 16].fill(0);
            let mut d = disk.lock();
            d.write_at(0, &s0[..512]).and_then(|_| d.flush())
        }
        Table::None => Err("This drive has no partition table; format it instead.".into()),
    };
    volumes::mark_dirty();
    r
}
