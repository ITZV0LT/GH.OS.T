//! Offline installer engine: partitioning (fresh GPT or free space next to other systems),
//! formatting, copying GH.OS.T, writing your settings/account, and the firmware boot entry.
//!
//! Layout of an installed disk:
//!   ESP  "GHOST-EFI"  512 MiB FAT32   \EFI\GHOST\ghost.efi, \EFI\BOOT\BOOTX64.EFI*, \GHOST\boot.id, \GHOST\install.cfg
//!   DATA "GHOSTDATA"  rest   FAT32   \GHOST\home (your files), \GHOST\config (settings, account, drivers)
//! (* only on whole-disk installs, so another system's ESP is never touched.)
//!
//! A folder installation keeps a drive as it is: GH.OS.T's boot file and \GHOST\install.cfg go
//! onto the PC's existing EFI system partition (next to Windows Boot Manager), and \GHOST\home
//! and \GHOST\config into a folder on a partition the user picks (any filesystem GH.OS.T can
//! write: FAT, exFAT, NTFS, ext4, HFS+). Nothing is repartitioned or formatted.

use crate::fs::diskfs::{Driver, Fs};
use crate::fs::fat::{self, FatFs};
use crate::storage::{self, Disk, PartIo};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

pub const ESP_TYPE: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const DATA_TYPE: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
pub(crate) const ESP_MIB: u64 = 512;
pub const MIN_BYTES: u64 = 2 * 1024 * 1024 * 1024;

// ------------------------------------------------------------------ helpers

pub(crate) fn rng() -> u64 {
    static STATE: spin::Mutex<u64> = spin::Mutex::new(0);
    let mut s = STATE.lock();
    if *s == 0 {
        *s = crate::arch::rdtsc() | 1;
    }
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s ^ crate::arch::rdtsc().rotate_left(17)
}

pub(crate) fn random_guid() -> [u8; 16] {
    let mut g = [0u8; 16];
    g[..8].copy_from_slice(&rng().to_le_bytes());
    g[8..].copy_from_slice(&rng().to_le_bytes());
    g[7] = (g[7] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    g
}

pub fn guid_bytes(s: &str) -> [u8; 16] {
    let hex: Vec<u8> = s.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    let v = |c: u8| if c.is_ascii_digit() { c - b'0' } else { (c | 0x20) - b'a' + 10 };
    let mut g = [0u8; 16];
    for i in 0..16 {
        g[i] = v(hex[i * 2]) << 4 | v(hex[i * 2 + 1]);
    }
    g[0..4].reverse();
    g[4..6].reverse();
    g[6..8].reverse();
    g
}

pub fn guid_string(d: &[u8]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        u32::from_le_bytes([d[0], d[1], d[2], d[3]]),
        u16::from_le_bytes([d[4], d[5]]),
        u16::from_le_bytes([d[6], d[7]]),
        d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]
    )
}

fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn le64(d: &[u8], o: usize) -> u64 {
    le32(d, o) as u64 | (le32(d, o + 4) as u64) << 32
}

fn read(disk: &Disk, off: u64, len: usize) -> Result<Vec<u8>, String> {
    let mut v = vec![0u8; len];
    disk.lock().read_at(off, &mut v)?;
    Ok(v)
}

fn write(disk: &Disk, off: u64, data: &[u8]) -> Result<(), String> {
    disk.lock().write_at(off, data)
}

// ------------------------------------------------------------------ GPT

pub(crate) struct Geometry {
    pub(crate) ss: u64,
    pub(crate) sectors: u64,
    pub(crate) align: u64,
}

pub(crate) fn geometry(disk: &Disk) -> Geometry {
    let info = disk.lock().info.clone();
    let ss = info.sector_size as u64;
    Geometry { ss, sectors: info.sectors, align: (1024 * 1024 / ss).max(1) }
}

fn entries_sectors(ss: u64) -> u64 {
    (128 * 128) / ss
}

fn header(g: &Geometry, my: u64, alt: u64, entries_lba: u64, first: u64, last: u64, disk_guid: &[u8; 16], ecrc: u32) -> Vec<u8> {
    let mut h = vec![0u8; g.ss as usize];
    h[0..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&my.to_le_bytes());
    h[32..40].copy_from_slice(&alt.to_le_bytes());
    h[40..48].copy_from_slice(&first.to_le_bytes());
    h[48..56].copy_from_slice(&last.to_le_bytes());
    h[56..72].copy_from_slice(disk_guid);
    h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    h[80..84].copy_from_slice(&128u32.to_le_bytes());
    h[84..88].copy_from_slice(&128u32.to_le_bytes());
    h[88..92].copy_from_slice(&ecrc.to_le_bytes());
    let c = crate::formats::crc32(&h[..92]);
    h[16..20].copy_from_slice(&c.to_le_bytes());
    h
}

pub(crate) fn write_tables(disk: &Disk, g: &Geometry, entries: &[u8], disk_guid: &[u8; 16]) -> Result<(), String> {
    let es = entries_sectors(g.ss);
    let first = 2 + es;
    let last = g.sectors - 2 - es;
    let ecrc = crate::formats::crc32(entries);
    let last_lba = g.sectors - 1;
    // protective MBR
    let mut mbr = vec![0u8; g.ss as usize];
    mbr[446 + 1..446 + 4].copy_from_slice(&[0, 2, 0]);
    mbr[446 + 4] = 0xEE;
    mbr[446 + 5..446 + 8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    mbr[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&(last_lba.min(0xFFFF_FFFF) as u32).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    write(disk, 0, &mbr)?;
    write(disk, g.ss, &header(g, 1, last_lba, 2, first, last, disk_guid, ecrc))?;
    write(disk, 2 * g.ss, entries)?;
    write(disk, (last_lba - es) * g.ss, entries)?;
    write(disk, last_lba * g.ss, &header(g, last_lba, 1, last_lba - es, first, last, disk_guid, ecrc))?;
    disk.lock().flush()
}

pub(crate) fn set_entry(entries: &mut [u8], slot: usize, type_guid: &str, uuid: &[u8; 16], first: u64, last: u64, name: &str) {
    let e = &mut entries[slot * 128..slot * 128 + 128];
    e.fill(0);
    e[0..16].copy_from_slice(&guid_bytes(type_guid));
    e[16..32].copy_from_slice(uuid);
    e[32..40].copy_from_slice(&first.to_le_bytes());
    e[40..48].copy_from_slice(&last.to_le_bytes());
    for (k, u) in name.encode_utf16().take(36).enumerate() {
        e[56 + k * 2..58 + k * 2].copy_from_slice(&u.to_le_bytes());
    }
}

/// The existing GPT (entries + usable range), if the disk has one.
pub(crate) fn read_gpt(disk: &Disk, g: &Geometry) -> Option<(Vec<u8>, u64, u64, [u8; 16])> {
    let h = read(disk, g.ss, g.ss as usize).ok()?;
    if &h[..8] != b"EFI PART" || le32(&h, 80) != 128 || le32(&h, 84) != 128 {
        return None;
    }
    let entries = read(disk, le64(&h, 72) * g.ss, 128 * 128).ok()?;
    let mut guid = [0u8; 16];
    guid.copy_from_slice(&h[56..72]);
    Some((entries, le64(&h, 40), le64(&h, 48), guid))
}

/// Largest aligned unallocated region in the GPT, as (first, last) LBA and size in bytes.
pub fn free_space(disk_id: u32) -> Option<(u64, u64, u64)> {
    free_regions(disk_id).into_iter().max_by_key(|r| r.2)
}

/// Every aligned unallocated region in the GPT, as (first, last) LBA and size in bytes.
pub fn free_regions(disk_id: u32) -> Vec<(u64, u64, u64)> {
    let Some(disk) = storage::disk(disk_id) else { return Vec::new() };
    let g = geometry(&disk);
    let Some((entries, first_usable, last_usable, _)) = read_gpt(&disk, &g) else { return Vec::new() };
    let mut used: Vec<(u64, u64)> = (0..128)
        .map(|i| &entries[i * 128..i * 128 + 128])
        .filter(|e| e[..16].iter().any(|&b| b != 0))
        .map(|e| (le64(e, 32), le64(e, 40)))
        .collect();
    used.sort();
    let mut out = Vec::new();
    let mut cursor = first_usable;
    for (a, b) in used.iter().copied().chain(core::iter::once((last_usable + 1, last_usable + 1))) {
        let start = cursor.next_multiple_of(g.align);
        if a > start {
            // round the end down to alignment too
            let e = (a / g.align * g.align).saturating_sub(1);
            if e > start {
                out.push((start, e, (e - start + 1) * g.ss));
            }
        }
        cursor = cursor.max(b + 1);
    }
    out
}


// ------------------------------------------------------------------ boot entry

/// Add (or replace) the "GH.OS.T" entry in the firmware boot menu and order it as asked.
fn add_boot_entry(slot: u32, start: u64, size: u64, part_guid: &[u8; 16], policy: crate::bootmgr::Policy) -> Result<Vec<String>, String> {
    let esp = crate::bootmgr::Esp { slot, start, size, guid: *part_guid };
    // the firmware's own code: on some machines it crashes when called after boot (then the
    // installed system sets it up on its first start, while the firmware is still in charge)
    crate::firmware::call("adding the boot menu entry", || crate::bootmgr::ensure(&esp, policy))?
}

// ------------------------------------------------------------------ password hashing

/// SHA-256 (FIPS 180-4).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
        0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Iterated, salted SHA-256 (slow on purpose).
pub fn hash_password(salt: &str, password: &str) -> String {
    let mut h = sha256(format!("{salt}:{password}").as_bytes());
    for _ in 0..20_000 {
        let mut buf = Vec::with_capacity(32 + salt.len() + password.len());
        buf.extend_from_slice(&h);
        buf.extend_from_slice(salt.as_bytes());
        buf.extend_from_slice(password.as_bytes());
        h = sha256(&buf);
    }
    hex(&h)
}

pub fn account_conf(name: &str, password: &str) -> String {
    if password.is_empty() {
        return format!("name={name}\n");
    }
    let salt = format!("{:016x}", rng());
    format!("name={name}\nsalt={salt}\nhash={}\n", hash_password(&salt, password))
}

/// Check a password against /system/config/account.conf contents.
pub fn verify(conf: &str, password: &str) -> bool {
    let get = |k: &str| conf.lines().find_map(|l| l.strip_prefix(&format!("{k}=")).map(|v| v.trim().to_string()));
    match (get("salt"), get("hash")) {
        (Some(s), Some(h)) => hash_password(&s, password) == h,
        _ => true,
    }
}

// ------------------------------------------------------------------ the installation itself

#[derive(Clone)]
pub enum Target {
    WholeDisk,
    FreeSpace,
    /// Into \GHOST on an existing partition (Plan::volume), booting from Plan::esp_volume.
    Folder,
    /// Shrink a partition (Plan::volume) by Plan::give bytes and install alongside in the
    /// space that frees.
    Shrink,
    /// Into \GHOST on the Windows partition (Plan::volume), which becomes GH.OS.T's data
    /// drive: the files the user keeps (Plan::keep) move into the home, the rest of Windows
    /// goes, and so do its start files, boot menu entries and recovery partition.
    Replace,
    /// Partitions changed by hand first (Plan::layouts); GH.OS.T goes where the plan says.
    Custom,
}

#[derive(Clone)]
pub struct Plan {
    pub disk_id: u32,
    pub target: Target,
    pub make_default: bool,
    pub user: String,
    pub password: String,
    pub settings_conf: String,
    pub drivers_conf: String,
    /// account.conf to install as is (an account that came with custom media).
    pub account_conf: Option<String>,
    pub wifi_conf: Option<String>,
    /// Folder installation: the partition to install into, and the EFI system partition the
    /// boot file goes onto (volume ids).
    pub volume: Option<String>,
    pub esp_volume: Option<String>,
    /// Shrink: how many bytes GH.OS.T gets.
    pub give: u64,
    /// Take other systems' loaders out of the boot order (with make_default).
    pub only_ghost: bool,
    /// Replace: what's on the Windows drive, and which of it is kept.
    pub keep: Vec<crate::winremove::Item>,
    /// Replace: delete Windows' recovery partition (the Windows partition grows into it).
    pub drop_recovery: bool,
    /// Custom: the disks with planned changes (one of them has GH.OS.T's place).
    pub layouts: Vec<crate::partplan::Layout>,
}

impl Plan {
    fn boot_policy(&self) -> crate::bootmgr::Policy {
        use crate::bootmgr::Policy;
        match (self.make_default, self.only_ghost) {
            (true, true) => Policy::Only,
            (true, false) => Policy::Default,
            _ => Policy::Keep,
        }
    }
}

pub struct Job {
    plan: Plan,
    step: usize,
    /// Shrink: the first block of the space the shrunken partition left.
    freed_at: Option<u64>,
    esp: Option<(u64, u64, [u8; 16], u32)>,
    data: Option<(u64, u64, [u8; 16])>,
    /// Replace: kept paths that couldn't be moved into the home (they stay where they are).
    stuck: Vec<String>,
    pub log: Vec<String>,
}

pub const STEPS: &[&str] = &[
    "Preparing the disk",
    "Creating partitions",
    "Formatting the system partition",
    "Formatting the data partition",
    "Copying GH.OS.T",
    "Writing your settings and account",
    "Adding GH.OS.T to the boot menu",
    "Finishing",
];
/// The step that calls the firmware (STEPS above).
pub const BOOT_MENU_STEP: usize = 6;

/// The steps of a folder installation.
pub const STEPS_FOLDER: &[&str] = &[
    "Checking the drives",
    "Copying GH.OS.T to the EFI system partition",
    "Writing your settings and account",
    "Adding GH.OS.T to the boot menu",
    "Finishing",
];
const FOLDER_BOOT_MENU_STEP: usize = 3;

/// The steps of an installation that replaces Windows.
pub const STEPS_REPLACE: &[&str] = &[
    "Checking the drives",
    "Copying GH.OS.T to the EFI system partition",
    "Moving the files you keep",
    "Writing your settings and account",
    "Deleting Windows",
    "Removing Windows' start files",
    "Deleting the recovery partition",
    "Adding GH.OS.T to the boot menu",
    "Finishing",
];
const REPLACE_BOOT_MENU_STEP: usize = 7;

/// The steps of an installation next to a partition it shrinks first: three of its own, then
/// those of STEPS from "Creating partitions" on.
pub const STEPS_SHRINK: &[&str] = &[
    "Checking the partition to shrink",
    "Moving files to make room",
    "Shrinking the partition",
    "Creating partitions",
    "Formatting the system partition",
    "Formatting the data partition",
    "Copying GH.OS.T",
    "Writing your settings and account",
    "Adding GH.OS.T to the boot menu",
    "Finishing",
];
/// STEPS_SHRINK[k] is STEPS[k - SHRINK_EXTRA] from step 3 on.
const SHRINK_EXTRA: usize = 2;

/// The steps of an installation with partitions edited by hand: four of its own, then those of
/// STEPS from "Formatting the system partition" on.
pub const STEPS_CUSTOM: &[&str] = &[
    "Checking your partition plan",
    "Making partitions smaller",
    "Changing the partition table",
    "Formatting the new partitions",
    "Formatting the system partition",
    "Formatting the data partition",
    "Copying GH.OS.T",
    "Writing your settings and account",
    "Adding GH.OS.T to the boot menu",
    "Finishing",
];
/// STEPS_CUSTOM[k] is STEPS[k - CUSTOM_EXTRA] from step 4 on.
const CUSTOM_EXTRA: usize = 2;

/// The steps an installation of this kind goes through.
pub fn steps(t: &Target) -> &'static [&'static str] {
    match t {
        Target::Folder => STEPS_FOLDER,
        Target::Shrink => STEPS_SHRINK,
        Target::Replace => STEPS_REPLACE,
        Target::Custom => STEPS_CUSTOM,
        _ => STEPS,
    }
}

/// The step that asks the firmware for a boot menu entry.
pub fn boot_menu_step(t: &Target) -> usize {
    match t {
        Target::Folder => FOLDER_BOOT_MENU_STEP,
        Target::Replace => REPLACE_BOOT_MENU_STEP,
        Target::Shrink => BOOT_MENU_STEP + SHRINK_EXTRA,
        Target::Custom => BOOT_MENU_STEP + CUSTOM_EXTRA,
        _ => BOOT_MENU_STEP,
    }
}

fn clock() -> (u32, u32, u32, u32, u32, u32) {
    let t = crate::drivers::rtc::now(crate::tz::display_offset());
    (t.year as u32, t.month, t.day, t.hour, t.minute, t.second)
}

fn part_io(disk: &Disk, g: &Geometry, first: u64, last: u64) -> PartIo {
    PartIo { disk: disk.clone(), start: first * g.ss, len: (last - first + 1) * g.ss }
}

fn mkdirs(fs: &mut FatFs<PartIo>, path: &str) -> Result<(), String> {
    let mut cur = String::new();
    for p in path.split('/').filter(|s| !s.is_empty()) {
        cur.push('/');
        cur.push_str(p);
        if fs.stat(&cur).is_err() {
            fs.mkdir(&cur)?;
        }
    }
    Ok(())
}

impl Job {
    pub fn new(plan: Plan) -> Self {
        Job { plan, step: 0, freed_at: None, esp: None, data: None, stuck: Vec::new(), log: Vec::new() }
    }

    pub fn step(&self) -> usize {
        self.step
    }

    pub fn done(&self) -> bool {
        self.step >= steps(&self.plan.target).len()
    }

    /// Run the next step (`progress` hears about long ones: done, total). Errors abort the
    /// installation.
    pub fn run_step(&mut self, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
        if let Target::Folder = self.plan.target {
            return self.run_folder_step();
        }
        if let Target::Replace = self.plan.target {
            return self.run_replace_step(progress);
        }
        let shrink = matches!(self.plan.target, Target::Shrink);
        if shrink && self.step <= SHRINK_EXTRA {
            return self.run_shrink_step(progress);
        }
        let custom = matches!(self.plan.target, Target::Custom);
        if custom && self.step < 2 + CUSTOM_EXTRA {
            return self.run_custom_step(progress);
        }
        let started = crate::time::uptime_ms();
        let disk = storage::disk(self.plan.disk_id).ok_or("the target disk disappeared")?;
        let g = geometry(&disk);
        let inner = if shrink { self.step - SHRINK_EXTRA } else if custom { self.step - CUSTOM_EXTRA } else { self.step };
        let r = match inner {
            0 => {
                if g.sectors * g.ss < MIN_BYTES {
                    return Err("the disk is too small (at least 2 GiB is needed)".into());
                }
                if crate::bootmedia::payload().is_none() {
                    return Err("the GH.OS.T system image is not available in memory".into());
                }
                if let Target::WholeDisk = self.plan.target {
                    // Remove old partition tables (both ends of the disk).
                    let z = vec![0u8; 1024 * 1024];
                    write(&disk, 0, &z)?;
                    let tail = (g.sectors * g.ss).saturating_sub(z.len() as u64);
                    write(&disk, tail, &z)?;
                    disk.lock().flush()?;
                }
                Ok(())
            }
            1 => self.partition(&disk, &g),
            2 => {
                let (first, last, _, _) = self.esp.ok_or("no system partition")?;
                fat::format_fat32(&mut part_io(&disk, &g, first, last), "GHOST-EFI", rng() as u32)
            }
            3 => {
                let (first, last, _) = self.data.ok_or("no data partition")?;
                fat::format_fat32(&mut part_io(&disk, &g, first, last), "GHOSTDATA", rng() as u32)
            }
            4 => {
                let (first, last, _, _) = self.esp.ok_or("no system partition")?;
                let (_, _, data_uuid) = self.data.ok_or("no data partition")?;
                let mut fs = FatFs::open(part_io(&disk, &g, first, last), false, clock)?;
                let bin = crate::bootmedia::payload().ok_or("system image missing")?;
                mkdirs(&mut fs, "/EFI/GHOST")?;
                fs.write("/EFI/GHOST/ghost.efi", bin)?;
                // the fallback path firmware uses when its boot entries are gone (this is
                // GH.OS.T's own system partition, never another system's)
                mkdirs(&mut fs, "/EFI/BOOT")?;
                fs.write("/EFI/BOOT/BOOTX64.EFI", bin)?;
                mkdirs(&mut fs, "/GHOST")?;
                fs.write("/GHOST/boot.id", format!("{:016x}", rng()).as_bytes())?;
                let cfg = format!(
                    "# GH.OS.T installation\nversion={}\ndata={}\nuser={}\nboot={}\n",
                    env!("CARGO_PKG_VERSION"),
                    guid_string(&data_uuid),
                    self.plan.user,
                    self.plan.boot_policy().name()
                );
                fs.write("/GHOST/install.cfg", cfg.as_bytes())?;
                Ok(())
            }
            5 => {
                let (first, last, _) = self.data.ok_or("no data partition")?;
                let mut fs = FatFs::open(part_io(&disk, &g, first, last), false, clock)?;
                for d in ["/GHOST/config", "/GHOST/home/Desktop", "/GHOST/home/Documents", "/GHOST/home/Downloads", "/GHOST/home/Pictures", "/GHOST/home/Music"] {
                    mkdirs(&mut fs, d)?;
                }
                fs.write("/GHOST/config/settings.conf", self.plan.settings_conf.as_bytes())?;
                fs.write("/GHOST/config/drivers.conf", self.plan.drivers_conf.as_bytes())?;
                let account = self.plan.account_conf.clone().unwrap_or_else(|| account_conf(&self.plan.user, &self.plan.password));
                fs.write("/GHOST/config/account.conf", account.as_bytes())?;
                if let Some(w) = &self.plan.wifi_conf {
                    fs.write("/GHOST/config/wifi.conf", w.as_bytes())?;
                }
                for (path, data) in crate::setup::installed_home() {
                    fs.write(&format!("/GHOST/home/{path}"), &data)?;
                }
                fs.write("/GHOST/home/.ghost-seeded", b"installed\n")?;
                Ok(())
            }
            BOOT_MENU_STEP => {
                let (first, last, uuid, slot) = self.esp.ok_or("no system partition")?;
                match add_boot_entry(slot, first, last - first + 1, &uuid, self.plan.boot_policy()) {
                    Ok(changes) => {
                        for c in changes {
                            crate::klog!("install: boot menu: {c}");
                        }
                        Ok(())
                    }
                    Err(e) => {
                        // Not fatal: GH.OS.T sets it up when it first starts (pick it once in
                        // the firmware's boot menu), and whole-disk installs boot by the
                        // fallback path anyway.
                        self.log.push(format!("Boot menu entry not created: {e}"));
                        Ok(())
                    }
                }
            }
            _ => disk.lock().flush(),
        };
        let names = steps(&self.plan.target);
        crate::klog!("install: step {} ({}) -> {} in {} ms", self.step, names[self.step.min(names.len() - 1)], if r.is_ok() { "ok" } else { "FAILED" }, crate::time::uptime_ms() - started);
        r?;
        self.step += 1;
        Ok(())
    }

    /// The first steps of a shrinking installation: check the partition, move its files out
    /// of the way and shrink the filesystem, then the partition table entry.
    fn run_shrink_step(&mut self, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
        use crate::storage::volumes;
        let started = crate::time::uptime_ms();
        let id = self.plan.volume.clone().ok_or("no partition chosen to shrink")?;
        let v = volumes::volumes().into_iter().find(|v| v.id == id).ok_or("the partition to shrink disappeared")?;
        let disk = storage::disk(v.disk_id).ok_or("the target disk disappeared")?;
        let g = geometry(&disk);
        let io = PartIo { disk: disk.clone(), start: v.part.start_lba * g.ss, len: v.part.sectors * g.ss };
        let end = v.part.start_lba + v.part.sectors;
        // the new end: GH.OS.T's share off the old one, on a megabyte boundary
        let new_end = end.saturating_sub(self.plan.give / g.ss) / g.align * g.align;
        let new_sectors = new_end.saturating_sub(v.part.start_lba);
        let name = v.display_name();
        let open = || -> Result<Driver, String> {
            let mut d = Driver::open(|| io.clone(), false)?;
            d.set_read_only(false);
            if let Some(why) = d.write_refusal() {
                return Err(format!("GH.OS.T can't change {name}: {why}"));
            }
            Ok(d)
        };
        let r = match self.step {
            0 => (|| {
                if crate::bootmedia::payload().is_none() {
                    return Err("the GH.OS.T system image is not available in memory".to_string());
                }
                if self.plan.give < MIN_BYTES {
                    return Err("GH.OS.T needs at least 2 GiB".into());
                }
                let (entries, _, _, _) = read_gpt(&disk, &g).ok_or("the disk has no GPT partition table")?;
                let guid = guid_bytes(&v.part.uuid);
                if !(0..128).any(|i| entries[i * 128 + 16..i * 128 + 32] == guid && le64(&entries, i * 128 + 32) == v.part.start_lba) {
                    return Err(format!("{name} isn't in the partition table any more"));
                }
                let mut d = open()?;
                let (_, used, min) = d.fs().shrink_info().ok_or_else(|| format!("GH.OS.T can't shrink {} partitions yet", d.type_name()))??;
                if new_sectors * g.ss < min {
                    return Err(format!("{name} can only shrink to {} (its files take {}); give GH.OS.T less space", crate::fs::human_size(min), crate::fs::human_size(used)));
                }
                crate::klog!("install: shrinking {name} from {} to {} ({} used)", crate::fs::human_size(v.part.sectors * g.ss), crate::fs::human_size(new_sectors * g.ss), crate::fs::human_size(used));
                Ok(())
            })(),
            1 => (|| {
                let mut d = open()?;
                d.fs().shrink(new_sectors * g.ss, progress).ok_or("this filesystem can't be shrunk")??;
                disk.lock().flush()
            })(),
            _ => (|| {
                let (mut entries, _, _, disk_guid) = read_gpt(&disk, &g).ok_or("the disk has no GPT partition table")?;
                let guid = guid_bytes(&v.part.uuid);
                let slot = (0..128).find(|&i| entries[i * 128 + 16..i * 128 + 32] == guid).ok_or("the partition left the partition table")?;
                entries[slot * 128 + 40..slot * 128 + 48].copy_from_slice(&(new_end - 1).to_le_bytes());
                write_tables(&disk, &g, &entries, &disk_guid)?;
                self.freed_at = Some(new_end);
                storage::volumes::mark_dirty();
                Ok(())
            })(),
        };
        crate::klog!("install: step {} ({}) -> {} in {} ms", self.step, STEPS_SHRINK[self.step], if r.is_ok() { "ok" } else { "FAILED" }, crate::time::uptime_ms() - started);
        r?;
        self.step += 1;
        Ok(())
    }

    /// The partition plan made by hand: all disks checked before the first is changed, then
    /// filesystems made smaller, then the tables, then the new partitions' filesystems.
    fn run_custom_step(&mut self, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
        let started = crate::time::uptime_ms();
        let layouts = self.plan.layouts.clone();
        let r = (|| {
            match self.step {
                0 => {
                    if crate::bootmedia::payload().is_none() {
                        return Err("the GH.OS.T system image is not available in memory".to_string());
                    }
                    if layouts.iter().filter(|l| l.ghost().is_some()).count() != 1 {
                        return Err("the plan has no place for GH.OS.T".into());
                    }
                    for l in &layouts {
                        for c in l.changes() {
                            crate::klog!("install: plan for {}: {c}", l.name);
                        }
                        l.verify()?;
                    }
                }
                1 => {
                    for l in &layouts {
                        l.shrink(progress)?;
                    }
                }
                2 => {
                    for l in &layouts {
                        if let Some([esp, data]) = l.write_table()? {
                            self.esp = Some(esp);
                            self.data = Some((data.0, data.1, data.2));
                        }
                    }
                }
                _ => {
                    for l in &layouts {
                        l.format_new()?;
                    }
                }
            }
            Ok(())
        })();
        crate::klog!("install: step {} ({}) -> {} in {} ms", self.step, STEPS_CUSTOM[self.step], if r.is_ok() { "ok" } else { "FAILED" }, crate::time::uptime_ms() - started);
        r?;
        self.step += 1;
        Ok(())
    }

    /// One step of a folder installation (see the module notes).
    fn run_folder_step(&mut self) -> Result<(), String> {
        use crate::storage::volumes::{self, Volume};
        let started = crate::time::uptime_ms();
        let find = |id: &Option<String>, what: &str| -> Result<Volume, String> {
            let id = id.as_ref().ok_or_else(|| format!("no {what} chosen"))?;
            volumes::volumes().into_iter().find(|v| &v.id == id).ok_or_else(|| format!("the {what} disappeared"))
        };
        let io = |v: &Volume| -> Result<PartIo, String> {
            let disk = storage::disk(v.disk_id).ok_or("a disk disappeared")?;
            let ss = v.part.sector_size as u64;
            Ok(PartIo { disk, start: v.part.start_lba * ss, len: v.part.sectors * ss })
        };
        let target = find(&self.plan.volume, "partition to install into")?;
        let esp = find(&self.plan.esp_volume, "EFI system partition")?;
        let r = match self.step {
            0 => (|| {
                if crate::bootmedia::payload().is_none() {
                    return Err("the GH.OS.T system image is not available in memory".to_string());
                }
                let tio = io(&target)?;
                let mut d = Driver::open(|| tio.clone(), false)?;
                d.set_read_only(false);
                if let Some(why) = d.write_refusal() {
                    return Err(format!("GH.OS.T can't write to {}: {why}", target.display_name()));
                }
                if !d.writable() {
                    return Err(format!("GH.OS.T can't write to {} ({})", target.display_name(), d.type_name()));
                }
                FatFs::open(io(&esp)?, false, clock).map_err(|e| format!("the EFI system partition can't be opened: {e}"))?;
                if !esp.part.uuid.contains('-') {
                    return Err("the EFI system partition isn't on a GPT disk, so GH.OS.T can't add itself to the boot menu".into());
                }
                self.esp = Some((esp.part.start_lba, esp.part.start_lba + esp.part.sectors - 1, guid_bytes(&esp.part.uuid), esp.part.index as u32)); // index is the 1-based GPT slot
                Ok(())
            })(),
            1 => (|| {
                let mut fs = FatFs::open(io(&esp)?, false, clock)?;
                let bin = crate::bootmedia::payload().ok_or("system image missing")?;
                mkdirs(&mut fs, "/EFI/GHOST")?;
                fs.write("/EFI/GHOST/ghost.efi", bin).map_err(|e| format!("couldn't copy GH.OS.T onto the EFI system partition ({e}); it needs {} MB free", bin.len() / 1_000_000 + 1))?;
                mkdirs(&mut fs, "/GHOST")?;
                fs.write("/GHOST/boot.id", format!("{:016x}", rng()).as_bytes())?;
                let cfg = format!("# GH.OS.T installation (in a folder)\nversion={}\ndata={}\nuser={}\nboot={}\n", env!("CARGO_PKG_VERSION"), target.part.uuid, self.plan.user, self.plan.boot_policy().name());
                fs.write("/GHOST/install.cfg", cfg.as_bytes())?;
                Ok(())
            })(),
            2 => (|| {
                let tio = io(&target)?;
                let mut d = Driver::open(|| tio.clone(), false)?;
                d.set_read_only(false);
                self.write_home(d.fs())
            })(),
            FOLDER_BOOT_MENU_STEP => {
                let (first, last, uuid, slot) = self.esp.ok_or("no system partition")?;
                match add_boot_entry(slot, first, last - first + 1, &uuid, self.plan.boot_policy()) {
                    Ok(changes) => {
                        for c in changes {
                            crate::klog!("install: boot menu: {c}");
                        }
                    }
                    Err(e) => self.log.push(format!("Boot menu entry not created: {e}")),
                }
                Ok(())
            }
            _ => (|| {
                for v in [&target, &esp] {
                    storage::disk(v.disk_id).ok_or("a disk disappeared")?.lock().flush()?;
                }
                Ok(())
            })(),
        };
        crate::klog!("install: step {} ({}) -> {} in {} ms", self.step, STEPS_FOLDER[self.step.min(STEPS_FOLDER.len() - 1)], if r.is_ok() { "ok" } else { "FAILED" }, crate::time::uptime_ms() - started);
        r?;
        self.step += 1;
        Ok(())
    }

    /// One step of an installation that replaces Windows (see Target::Replace).
    fn run_replace_step(&mut self, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
        use crate::storage::volumes::{self, Volume};
        use crate::winremove;
        let started = crate::time::uptime_ms();
        let find = |id: &Option<String>, what: &str| -> Result<Volume, String> {
            let id = id.as_ref().ok_or_else(|| format!("no {what} chosen"))?;
            volumes::volumes().into_iter().find(|v| &v.id == id).ok_or_else(|| format!("the {what} disappeared"))
        };
        let io = |v: &Volume| -> Result<PartIo, String> {
            let disk = storage::disk(v.disk_id).ok_or("a disk disappeared")?;
            let ss = v.part.sector_size as u64;
            Ok(PartIo { disk, start: v.part.start_lba * ss, len: v.part.sectors * ss })
        };
        let target = find(&self.plan.volume, "Windows partition")?;
        let esp = find(&self.plan.esp_volume, "EFI system partition")?;
        let open_target = |tio: PartIo| -> Result<Driver, String> {
            let mut d = Driver::open(|| tio.clone(), false)?;
            d.set_read_only(false);
            if let Some(why) = d.write_refusal() {
                return Err(format!("GH.OS.T can't write to {}: {why}", target.display_name()));
            }
            Ok(d)
        };
        // records looked at -> a percentage, and the desktop keeps going while it reads
        let mut pct = |d: u64, t: u64| {
            progress(d * 100 / t.max(1), 100);
            crate::task::maybe_yield();
        };
        let r = match self.step {
            0 => (|| {
                if crate::bootmedia::payload().is_none() {
                    return Err("the GH.OS.T system image is not available in memory".to_string());
                }
                let mut d = open_target(io(&target)?)?;
                if !winremove::has_windows(d.fs()) {
                    return Err(format!("Windows isn't on {} any more", target.display_name()));
                }
                FatFs::open(io(&esp)?, false, clock).map_err(|e| format!("the EFI system partition can't be opened: {e}"))?;
                if !esp.part.uuid.contains('-') {
                    return Err("the EFI system partition isn't on a GPT disk, so GH.OS.T can't add itself to the boot menu".into());
                }
                self.esp = Some((esp.part.start_lba, esp.part.start_lba + esp.part.sectors - 1, guid_bytes(&esp.part.uuid), esp.part.index as u32));
                let kept: u64 = self.plan.keep.iter().filter(|i| i.keep).map(|i| i.bytes).sum();
                crate::klog!("install: replacing Windows on {}; keeping {} in {} items", target.display_name(), crate::fs::human_size(kept), self.plan.keep.iter().filter(|i| i.keep).count());
                Ok(())
            })(),
            1 => (|| {
                let mut fs = FatFs::open(io(&esp)?, false, clock)?;
                let bin = crate::bootmedia::payload().ok_or("system image missing")?;
                mkdirs(&mut fs, "/EFI/GHOST")?;
                fs.write("/EFI/GHOST/ghost.efi", bin).map_err(|e| format!("couldn't copy GH.OS.T onto the EFI system partition ({e}); it needs {} MB free", bin.len() / 1_000_000 + 1))?;
                mkdirs(&mut fs, "/GHOST")?;
                fs.write("/GHOST/boot.id", format!("{:016x}", rng()).as_bytes())?;
                let cfg = format!("# GH.OS.T installation (replaced Windows)\nversion={}\ndata={}\nuser={}\nboot={}\n", env!("CARGO_PKG_VERSION"), target.part.uuid, self.plan.user, self.plan.boot_policy().name());
                fs.write("/GHOST/install.cfg", cfg.as_bytes())?;
                Ok(())
            })(),
            2 => (|| {
                let mut d = open_target(io(&target)?)?;
                self.stuck = winremove::move_kept(d.fs(), &self.plan.keep);
                for s in &self.stuck {
                    crate::klog!("install: couldn't move {s}; it stays where it is");
                }
                if !self.stuck.is_empty() {
                    self.log.push(format!("{} kept item(s) couldn't be moved into your home and stay where they were on the drive.", self.stuck.len()));
                }
                storage::disk(target.disk_id).ok_or("the disk disappeared")?.lock().flush()
            })(),
            3 => (|| {
                let mut d = open_target(io(&target)?)?;
                self.write_home(d.fs())
            })(),
            4 => (|| {
                let mut d = open_target(io(&target)?)?;
                let keep = winremove::keep_paths(&self.plan.keep, &self.stuck);
                let tops = winremove::what_goes(d.fs(), &keep)?;
                crate::klog!("install: deleting {} items at the top: {}", tops.len(), tops.join(", "));
                let (files, bytes) = d.fs().remove_trees(&tops, &keep, &mut pct).ok_or("this drive's filesystem can't do that")??;
                crate::klog!("install: deleted {files} files of Windows, {} freed", crate::fs::human_size(bytes));
                // the drive is GH.OS.T's now, and named like its data drives
                if let Some(Err(e)) = d.fs().set_label("GHOSTDATA") {
                    crate::klog!("install: the drive keeps its old name: {e}");
                }
                storage::disk(target.disk_id).ok_or("the disk disappeared")?.lock().flush()
            })(),
            5 => (|| {
                if let Some(o) = winremove::other_windows(&target.id) {
                    self.log.push(format!("{o} has (or may have) Windows too, so Windows' start files and recovery partition were left alone."));
                    return Ok(());
                }
                for l in winremove::remove_start_files(esp.disk_id, &mut self.log) {
                    crate::klog!("install: {l}");
                }
                Ok(())
            })(),
            6 => (|| {
                if !self.plan.drop_recovery || winremove::other_windows(&target.id).is_some() {
                    return Ok(());
                }
                let (log, grown) = winremove::drop_recovery(target.disk_id, &target.part.uuid, true)?;
                for l in &log {
                    crate::klog!("install: {l}");
                }
                grown.map_or(Ok(()), |size| winremove::grow_volume(&target, size))
            })(),
            REPLACE_BOOT_MENU_STEP => {
                let (first, last, uuid, slot) = self.esp.ok_or("no system partition")?;
                match add_boot_entry(slot, first, last - first + 1, &uuid, self.plan.boot_policy()) {
                    Ok(changes) => changes.iter().for_each(|c| crate::klog!("install: boot menu: {c}")),
                    Err(e) => self.log.push(format!("Boot menu entry not created: {e}")),
                }
                Ok(())
            }
            _ => (|| {
                for v in [&target, &esp] {
                    storage::disk(v.disk_id).ok_or("a disk disappeared")?.lock().flush()?;
                }
                storage::volumes::mark_dirty();
                Ok(())
            })(),
        };
        crate::klog!("install: step {} ({}) -> {} in {} ms", self.step, STEPS_REPLACE[self.step.min(STEPS_REPLACE.len() - 1)], if r.is_ok() { "ok" } else { "FAILED" }, crate::time::uptime_ms() - started);
        r?;
        self.step += 1;
        Ok(())
    }

    /// \GHOST\config (settings, drivers, account, Wi-Fi) and \GHOST\home on a filesystem.
    fn write_home(&self, fs: &mut dyn Fs) -> Result<(), String> {
        for d in ["/GHOST/config", "/GHOST/home/Desktop", "/GHOST/home/Documents", "/GHOST/home/Downloads", "/GHOST/home/Pictures", "/GHOST/home/Music"] {
            let mut cur = String::new();
            for p in d.split('/').filter(|s| !s.is_empty()) {
                cur.push('/');
                cur.push_str(p);
                if fs.stat(&cur).is_err() {
                    fs.mkdir(&cur)?;
                }
            }
        }
        fs.write("/GHOST/config/settings.conf", self.plan.settings_conf.as_bytes())?;
        fs.write("/GHOST/config/drivers.conf", self.plan.drivers_conf.as_bytes())?;
        let account = self.plan.account_conf.clone().unwrap_or_else(|| account_conf(&self.plan.user, &self.plan.password));
        fs.write("/GHOST/config/account.conf", account.as_bytes())?;
        if let Some(w) = &self.plan.wifi_conf {
            fs.write("/GHOST/config/wifi.conf", w.as_bytes())?;
        }
        for (path, data) in crate::setup::installed_home() {
            let full = format!("/GHOST/home/{path}");
            // a folder installation over an earlier one keeps the user's own files
            if fs.stat(&full).is_err() {
                fs.write(&full, &data)?;
            }
        }
        if fs.stat("/GHOST/home/.ghost-seeded").is_err() {
            fs.write("/GHOST/home/.ghost-seeded", b"installed\n")?;
        }
        Ok(())
    }

    fn partition(&mut self, disk: &Disk, g: &Geometry) -> Result<(), String> {
        let esp_sectors = ESP_MIB * 1024 * 1024 / g.ss;
        let esp_uuid = random_guid();
        let data_uuid = random_guid();
        match self.plan.target {
            Target::WholeDisk => {
                let es = entries_sectors(g.ss);
                let first = (2 + es).next_multiple_of(g.align);
                let last_usable = g.sectors - 2 - es;
                let esp = (first, first + esp_sectors - 1);
                let data_first = (esp.1 + 1).next_multiple_of(g.align);
                let data_last = ((last_usable + 1) / g.align * g.align) - 1;
                let mut entries = vec![0u8; 128 * 128];
                set_entry(&mut entries, 0, ESP_TYPE, &esp_uuid, esp.0, esp.1, "GH.OS.T system");
                set_entry(&mut entries, 1, DATA_TYPE, &data_uuid, data_first, data_last, "GH.OS.T data");
                write_tables(disk, g, &entries, &random_guid())?;
                self.esp = Some((esp.0, esp.1, esp_uuid, 1));
                self.data = Some((data_first, data_last, data_uuid));
            }
            Target::Folder | Target::Replace | Target::Custom => return Err("this installation doesn't make partitions".into()),
            Target::FreeSpace | Target::Shrink => {
                let region = match self.freed_at {
                    Some(at) => free_regions(self.plan.disk_id).into_iter().find(|&(s, e, _)| s <= at.next_multiple_of(g.align) && at <= e),
                    None => free_space(self.plan.disk_id),
                };
                let (first, last, bytes) = region.ok_or("no free space on this disk")?;
                if bytes < MIN_BYTES {
                    return Err("not enough free space (at least 2 GiB is needed)".into());
                }
                let (mut entries, _, _, disk_guid) = read_gpt(disk, g).ok_or("the disk has no GPT partition table")?;
                let free_slots: Vec<usize> = (0..128).filter(|&i| entries[i * 128..i * 128 + 16].iter().all(|&b| b == 0)).take(2).collect();
                if free_slots.len() < 2 {
                    return Err("the partition table is full".into());
                }
                let esp = (first, first + esp_sectors - 1);
                let data_first = (esp.1 + 1).next_multiple_of(g.align);
                set_entry(&mut entries, free_slots[0], ESP_TYPE, &esp_uuid, esp.0, esp.1, "GH.OS.T system");
                set_entry(&mut entries, free_slots[1], DATA_TYPE, &data_uuid, data_first, last, "GH.OS.T data");
                write_tables(disk, g, &entries, &disk_guid)?;
                self.esp = Some((esp.0, esp.1, esp_uuid, free_slots[0] as u32 + 1));
                self.data = Some((data_first, last, data_uuid));
            }
        }
        // Make sure stale filesystem signatures inside the new partitions don't confuse anything.
        let z = vec![0u8; 64 * 1024];
        for (a, _) in [(self.esp.unwrap().0, 0), (self.data.unwrap().0, 0)] {
            write(disk, a * g.ss, &z)?;
        }
        storage::volumes::mark_dirty();
        Ok(())
    }
}

