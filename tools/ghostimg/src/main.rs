//! ghostimg: build and inspect GH.OS.T disk images on the host.
//!
//!   ghostimg create <image> <size-MiB> <BOOTX64.EFI>   new GPT disk with a FAT32 EFI partition
//!   ghostimg update <image> <BOOTX64.EFI>             replace the kernel, keep everything else
//!   ghostimg ls <image> [path]                        list a directory in the first FAT partition
//!   ghostimg cat <image> <path>                       print a file
//!   ghostimg put <image> <host-file> <path>           copy a file in
//!   ghostimg selftest                                 exercise the FAT driver on a scratch image
//!
//! The FAT code is the kernel's own `kernel/src/fs/fat.rs`, compiled for the host.

extern crate alloc;

#[path = "../../../kernel/src/fs/fat.rs"]
#[allow(dead_code)]
mod fat;
#[path = "../../../kernel/src/fs/exfat.rs"]
#[allow(dead_code)]
mod exfat;
#[path = "../../../kernel/src/fs/ext4.rs"]
#[allow(dead_code)]
mod ext4;
#[path = "../../../kernel/src/fs/media.rs"]
mod media;

use fat::{ByteIo, FatFs};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::process::exit;

const SECTOR: u64 = 512;
const ESP_GUID: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";

struct Part {
    file: File,
    start: u64,
    len: u64,
}

impl ByteIo for Part {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        if off + buf.len() as u64 > self.len {
            return Err("read past end of partition".into());
        }
        self.file.seek(SeekFrom::Start(self.start + off)).map_err(|e| e.to_string())?;
        self.file.read_exact(buf).map_err(|e| e.to_string())
    }
    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        if off + data.len() as u64 > self.len {
            return Err("write past end of partition".into());
        }
        self.file.seek(SeekFrom::Start(self.start + off)).map_err(|e| e.to_string())?;
        self.file.write_all(data).map_err(|e| e.to_string())
    }
    fn size(&self) -> u64 {
        self.len
    }
}

fn clock() -> (u32, u32, u32, u32, u32, u32) {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400) as u32;
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + if m <= 2 { 1 } else { 0 }) as u32;
    (y, m, d, rem / 3600, rem / 60 % 60, rem % 60)
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

fn guid_bytes(s: &str) -> [u8; 16] {
    let hex: Vec<u8> = s.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    let mut g = [0u8; 16];
    for i in 0..16 {
        g[i] = u8::from_str_radix(std::str::from_utf8(&hex[i * 2..i * 2 + 2]).unwrap(), 16).unwrap();
    }
    g[0..4].reverse();
    g[4..6].reverse();
    g[6..8].reverse();
    g
}

fn random_guid() -> [u8; 16] {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let mut x = (t as u64) ^ 0x9E37_79B9_7F4A_7C15 ^ std::process::id() as u64;
    let mut g = [0u8; 16];
    for b in g.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    g[7] = (g[7] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    g
}

/// Write a GPT with one partition spanning the disk (1 MiB aligned). Returns (start, len) in bytes.
fn write_gpt(f: &mut File, total_sectors: u64, type_guid: &str, name: &str) -> std::io::Result<(u64, u64)> {
    let first = 2048u64;
    let last = total_sectors - 34;
    let mut mbr = [0u8; 512];
    mbr[446 + 4] = 0xEE;
    mbr[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&((total_sectors - 1).min(0xFFFF_FFFF) as u32).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    let mut entries = vec![0u8; 128 * 128];
    entries[0..16].copy_from_slice(&guid_bytes(type_guid));
    entries[16..32].copy_from_slice(&random_guid());
    entries[32..40].copy_from_slice(&first.to_le_bytes());
    entries[40..48].copy_from_slice(&last.to_le_bytes());
    for (k, u) in name.encode_utf16().take(36).enumerate() {
        entries[56 + k * 2..58 + k * 2].copy_from_slice(&u.to_le_bytes());
    }
    let ecrc = crc32(&entries);
    let disk_guid = random_guid();
    let header = |current: u64, backup: u64, entries_lba: u64| {
        let mut h = [0u8; 512];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&current.to_le_bytes());
        h[32..40].copy_from_slice(&backup.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&last.to_le_bytes());
        h[56..72].copy_from_slice(&disk_guid);
        h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&ecrc.to_le_bytes());
        let c = crc32(&h[..92]);
        h[16..20].copy_from_slice(&c.to_le_bytes());
        h
    };
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&mbr)?;
    f.write_all(&header(1, total_sectors - 1, 2))?;
    f.write_all(&entries)?;
    f.seek(SeekFrom::Start((total_sectors - 33) * SECTOR))?;
    f.write_all(&entries)?;
    f.write_all(&header(total_sectors - 1, 1, total_sectors - 33))?;
    Ok((first * SECTOR, (last - first + 1) * SECTOR))
}

/// Locate the first partition (GPT or MBR), or treat the whole image as a volume.
fn find_partition(f: &mut File) -> std::io::Result<(u64, u64)> {
    let mut b = vec![0u8; 1024];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut b)?;
    let size = f.metadata()?.len();
    if &b[512..520] == b"EFI PART" {
        let lba = u64::from_le_bytes(b[512 + 72..512 + 80].try_into().unwrap());
        let mut e = [0u8; 128];
        f.seek(SeekFrom::Start(lba * SECTOR))?;
        f.read_exact(&mut e)?;
        let first = u64::from_le_bytes(e[32..40].try_into().unwrap());
        let last = u64::from_le_bytes(e[40..48].try_into().unwrap());
        return Ok((first * SECTOR, (last - first + 1) * SECTOR));
    }
    if &b[3..11] == b"EXFAT   " || &b[3..11] == b"NTFS    " {
        return Ok((0, size));
    }
    if b[510] == 0x55 && b[511] == 0xAA && b[446 + 4] != 0 && &b[82..87] != b"FAT32" && &b[54..57] != b"FAT" {
        let start = u32::from_le_bytes(b[446 + 8..446 + 12].try_into().unwrap()) as u64;
        let len = u32::from_le_bytes(b[446 + 12..446 + 16].try_into().unwrap()) as u64;
        return Ok((start * SECTOR, len * SECTOR));
    }
    Ok((0, size))
}

fn open_fs(path: &str, read_only: bool) -> FatFs<Part> {
    let mut file = OpenOptions::new().read(true).write(!read_only).open(path).unwrap_or_else(|e| die(&format!("{path}: {e}")));
    let (start, len) = find_partition(&mut file).unwrap_or_else(|e| die(&e.to_string()));
    FatFs::open(Part { file, start, len }, read_only, clock).unwrap_or_else(|e| die(&e))
}

fn die(msg: &str) -> ! {
    eprintln!("ghostimg: {msg}");
    exit(1)
}

fn put(fs: &mut FatFs<Part>, path: &str, data: &[u8]) {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut cur = String::new();
    for p in &parts[..parts.len() - 1] {
        cur.push('/');
        cur.push_str(p);
        if fs.stat(&cur).is_err() {
            fs.mkdir(&cur).unwrap_or_else(|e| die(&format!("mkdir {cur}: {e}")));
        }
    }
    fs.write(path, data).unwrap_or_else(|e| die(&format!("write {path}: {e}")));
}

fn selftest() {
    let path = std::env::temp_dir().join("ghostimg-selftest.img");
    let p = path.to_str().unwrap();
    let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(p).unwrap();
    f.set_len(64 * 1024 * 1024).unwrap();
    let total = 64 * 1024 * 1024 / SECTOR;
    let (start, len) = write_gpt(&mut f, total, ESP_GUID, "test").unwrap();
    let mut part = Part { file: f, start, len };
    fat::format_fat32(&mut part, "SELFTEST", 0x1234_5678).unwrap();
    let mut fs = FatFs::open(part, false, clock).unwrap();
    assert_eq!(fs.kind, fat::Kind::Fat32);
    assert_eq!(fs.label, "SELFTEST");
    put(&mut fs, "/EFI/BOOT/BOOTX64.EFI", &vec![7u8; 300_000]);
    put(&mut fs, "/GHOST/home/Documents/A rather long file name.txt", b"hello world");
    put(&mut fs, "/GHOST/home/Documents/readme.txt", b"lower case short name");
    for i in 0..40 {
        put(&mut fs, &format!("/many/file number {i}.dat"), format!("{i}").as_bytes());
    }
    assert_eq!(fs.read("/EFI/BOOT/BOOTX64.EFI").unwrap().len(), 300_000);
    assert_eq!(fs.read("/ghost/HOME/documents/A RATHER LONG FILE NAME.TXT").unwrap(), b"hello world");
    assert_eq!(fs.list("/many").unwrap().len(), 40);
    fs.write("/GHOST/home/Documents/readme.txt", b"overwritten").unwrap();
    assert_eq!(fs.read("/GHOST/home/Documents/readme.txt").unwrap(), b"overwritten");
    fs.rename("/GHOST/home/Documents/readme.txt", "/GHOST/home/moved.txt").unwrap();
    assert!(fs.read("/GHOST/home/Documents/readme.txt").is_err());
    assert_eq!(fs.read("/GHOST/home/moved.txt").unwrap(), b"overwritten");
    fs.rename("/GHOST/home/Documents", "/Documents2").unwrap();
    assert_eq!(fs.read("/Documents2/A rather long file name.txt").unwrap(), b"hello world");
    assert!(fs.remove("/Documents2").is_err(), "non-empty dir must not be removed");
    fs.remove("/Documents2/A rather long file name.txt").unwrap();
    fs.remove("/Documents2").unwrap();
    let (total_b, free_b) = fs.usage().unwrap();
    println!("selftest image: {p}");
    println!("ok: FAT32, {} MiB total, {} MiB free", total_b >> 20, free_b >> 20);
}

/// Auto-detect FAT / exFAT / ext4 and list a directory (and optionally cat a file).
fn inspect(img: &str, path: &str, cat: Option<&str>) {
    let mut file = File::open(img).unwrap_or_else(|e| die(&e.to_string()));
    let (start, len) = find_partition(&mut file).unwrap_or_else(|e| die(&e.to_string()));
    let part = || Part { file: file.try_clone().unwrap(), start, len };
    if let Ok(mut fs) = ext4::Ext4::open(part(), || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)) {
        println!("{} volume '{}'", fs.version, fs.label);
        for e in fs.list(path).unwrap_or_else(|e| die(&e)) {
            println!("{}{:>12}  {}", if e.is_dir { "d" } else { "-" }, e.size, e.name);
        }
        if let Some(c) = cat {
            let d = fs.read(c).unwrap_or_else(|e| die(&e));
            println!("{c}: {} bytes, crc32 {:08x}, last line: {:?}", d.len(), crc32(&d), String::from_utf8_lossy(&d).lines().last().unwrap_or(""));
        }
    } else if let Ok(mut fs) = exfat::ExFat::open(part(), || (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0), 0)) {
        println!("exFAT volume '{}'", fs.label);
        for e in fs.list(path).unwrap_or_else(|e| die(&e)) {
            println!("{}{:>12}  {}", if e.is_dir { "d" } else { "-" }, e.size, e.name);
        }
        if let Some(c) = cat {
            let d = fs.read(c).unwrap_or_else(|e| die(&e));
            println!("{c}: {} bytes, crc32 {:08x}, last line: {:?}", d.len(), crc32(&d), String::from_utf8_lossy(&d).lines().last().unwrap_or(""));
        }
    } else {
        let mut fs = FatFs::open(part(), true, clock).unwrap_or_else(|e| die(&e));
        println!("{:?} volume '{}'", fs.kind, fs.label);
        for e in fs.list(path).unwrap_or_else(|e| die(&e)) {
            println!("{}{:>12}  {}", if e.is_dir { "d" } else { "-" }, e.size, e.name);
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(|s| s.as_str()) {
        Some("create") if a.len() == 5 => {
            let mib: u64 = a[3].parse().unwrap_or_else(|_| die("size must be MiB"));
            let efi = std::fs::read(&a[4]).unwrap_or_else(|e| die(&format!("{}: {e}", a[4])));
            let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&a[2]).unwrap_or_else(|e| die(&e.to_string()));
            f.set_len(mib * 1024 * 1024).unwrap();
            let (start, len) = write_gpt(&mut f, mib * 1024 * 1024 / SECTOR, ESP_GUID, "GHOST").unwrap();
            let mut part = Part { file: f, start, len };
            fat::format_fat32(&mut part, "GHOST", clock().5 * 7919 + 0x6057).unwrap_or_else(|e| die(&e));
            let mut fs = FatFs::open(part, false, clock).unwrap_or_else(|e| die(&e));
            put(&mut fs, "/EFI/BOOT/BOOTX64.EFI", &efi);
            println!("created {} ({mib} MiB, GPT + FAT32 'GHOST')", a[2]);
        }
        Some("update") if a.len() == 4 => {
            let efi = std::fs::read(&a[3]).unwrap_or_else(|e| die(&format!("{}: {e}", a[3])));
            let mut fs = open_fs(&a[2], false);
            put(&mut fs, "/EFI/BOOT/BOOTX64.EFI", &efi);
            println!("updated BOOTX64.EFI in {} ({} KiB)", a[2], efi.len() / 1024);
        }
        Some("ls") if a.len() >= 3 => {
            let mut fs = open_fs(&a[2], true);
            let path = a.get(3).map(|s| s.as_str()).unwrap_or("/");
            for e in fs.list(path).unwrap_or_else(|e| die(&e)) {
                println!("{}{:>12}  {}", if e.is_dir { "d" } else { "-" }, e.size, e.name);
            }
        }
        Some("cat") if a.len() == 4 => {
            let mut fs = open_fs(&a[2], true);
            std::io::stdout().write_all(&fs.read(&a[3]).unwrap_or_else(|e| die(&e))).unwrap();
        }
        Some("put") if a.len() == 5 => {
            let data = std::fs::read(&a[3]).unwrap_or_else(|e| die(&e.to_string()));
            let mut fs = open_fs(&a[2], false);
            put(&mut fs, &a[4], &data);
        }
        Some("selftest") => selftest(),
        Some("iso") if a.len() == 4 => {
            let efi = std::fs::read(&a[3]).unwrap_or_else(|e| die(&format!("{}: {e}", a[3])));
            let iso = media::build_iso(&efi, &[], clock, "GHOST_OS").unwrap_or_else(|e| die(&e));
            std::fs::write(&a[2], &iso).unwrap_or_else(|e| die(&e.to_string()));
            println!("created {} ({} MiB hybrid ISO: DVD/VM + USB)", a[2], iso.len() >> 20);
        }
        Some("usbimg") if a.len() == 4 => {
            let efi = std::fs::read(&a[3]).unwrap_or_else(|e| die(&format!("{}: {e}", a[3])));
            let mib = 64u64;
            let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&a[2]).unwrap_or_else(|e| die(&e.to_string()));
            f.set_len(mib * 1024 * 1024).unwrap();
            let (start, len) = write_gpt(&mut f, mib * 1024 * 1024 / SECTOR, ESP_GUID, "GHOST INSTALLER").unwrap();
            let mut part = Part { file: f, start, len };
            fat::format_fat32(&mut part, "GHOSTOS", 0x6057_0002).unwrap_or_else(|e| die(&e));
            let mut fs = FatFs::open(part, false, clock).unwrap_or_else(|e| die(&e));
            put(&mut fs, "/EFI/BOOT/BOOTX64.EFI", &efi);
            put(&mut fs, "/GHOST/media.cfg", media::MEDIA_CFG.as_bytes());
            println!("created {} ({mib} MiB USB image: GPT + FAT32)", a[2]);
        }
        Some("blank") if a.len() == 4 => {
            let mib: u64 = a[3].parse().unwrap_or_else(|_| die("size must be MiB"));
            let f = File::create(&a[2]).unwrap_or_else(|e| die(&e.to_string()));
            drop(f);
            // Mark sparse before sizing (Windows), so the blank disk takes no space.
            let _ = std::process::Command::new("fsutil").args(["sparse", "setflag", &a[2]]).output();
            let f = OpenOptions::new().write(true).open(&a[2]).unwrap();
            f.set_len(mib * 1024 * 1024).unwrap();
            println!("created blank disk {} ({mib} MiB)", a[2]);
        }
        Some("inspect") if a.len() >= 3 => inspect(&a[2], a.get(3).map(|s| s.as_str()).unwrap_or("/"), a.get(4).map(|s| s.as_str())),
        _ => die("usage: ghostimg create|update|ls|cat|put|selftest ... (see source header)"),
    }
}
