//! fstest: run GH.OS.T's filesystem drivers (the kernel's own code) on raw volume images.
//!
//!   fstest <image> info | ls [path] | cat <path> [host-out] | manifest | times
//!   fstest <image> put <host-file> <path> | mkdir <path> | rm <path> | mv <from> <to>
//!   fstest <image> torture <seed> <operations>
//!   fstest <image> format <exfat|ext4|hfsplus|hfsx|ntfs> [label]
//!   fstest <image> check | repair
//!   fstest <image> shrink-info | shrink <bytes> | grow <bytes>
//!   fstest <image> tree-sizes <path>... | remove-trees <path>... [--keep <path>...] | label <name>
//!   fstest <stream> unlzfse|unlzvn <out> [size]
//!   fstest <decmpfs header> decmpfs <resource fork|-> <out> [offset length]
//!
//! `manifest` prints every file as "path<TAB>size<TAB>crc32" (folders as "path/<TAB>-<TAB>-"),
//! sorted, so tools/testdisks/fs-crosstest.sh can compare it with what Linux sees. `torture`
//! makes random changes (create, overwrite, mkdir, rename, move, delete), checks every one
//! against a model, reopens the volume now and then to catch state that never reached the disk,
//! and ends with the manifest.

extern crate alloc;

#[path = "../../../kernel/src/fs/exfat.rs"]
mod exfat;
#[path = "../../../kernel/src/fs/ext4.rs"]
mod ext4;
#[path = "../../../kernel/src/fs/fat.rs"]
#[allow(dead_code)]
mod fat;
#[path = "../../../kernel/src/fs/ntfs.rs"]
mod ntfs;
#[path = "../../../kernel/src/fs/hfsplus.rs"]
mod hfsplus;
#[path = "../../../kernel/src/fs/hfsuni.rs"]
mod hfsuni;
#[path = "../../../kernel/src/fs/iso9660.rs"]
mod iso9660;
#[path = "../../../kernel/src/fs/udf.rs"]
mod udf;
#[path = "../../../kernel/src/fs/luks.rs"]
mod luks;
#[path = "../../../kernel/src/fs/lvm.rs"]
mod lvm;
#[path = "../../../kernel/src/fs/bitlocker.rs"]
mod bitlocker;
#[path = "../../../kernel/src/fs/apfs.rs"]
mod apfs;
#[path = "../../../kernel/src/fs/decmpfs.rs"]
mod decmpfs;
#[path = "../../../kernel/src/fs/lzfse.rs"]
mod lzfse;
#[path = "../../../kernel/src/fs/xfs.rs"]
mod xfs;
#[path = "../../../kernel/src/fs/btrfs.rs"]
mod btrfs;
#[path = "../../../kernel/src/fs/refs.rs"]
mod refs;

use fat::ByteIo;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::process::exit;

/// A volume image: the file itself, or layers over it: with GHOST_UNLOCK=<passphrase, password
/// or recovery key> ("-" for a suspended drive) the plain volume inside a BitLocker or LUKS one,
/// and with GHOST_LV=<name> a logical volume inside an LVM physical volume.
enum Img {
    Raw(RawImg),
    Layered(Box<dyn ByteIo>),
}

struct RawImg {
    f: File,
    len: u64,
    /// Where the volume starts in the file (GHOST_OFFSET, bytes: a partition of a disk image).
    base: u64,
}

impl ByteIo for Img {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        match self {
            Img::Raw(r) => r.read_at(off, buf),
            Img::Layered(b) => b.read_at(off, buf),
        }
    }
    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        match self {
            Img::Raw(r) => r.write_at(off, data),
            Img::Layered(b) => b.write_at(off, data),
        }
    }
    fn size(&self) -> u64 {
        match self {
            Img::Raw(r) => r.size(),
            Img::Layered(b) => b.size(),
        }
    }
    fn flush(&mut self) -> Result<(), String> {
        match self {
            Img::Raw(r) => r.flush(),
            Img::Layered(b) => b.flush(),
        }
    }
}

impl ByteIo for RawImg {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        if off + buf.len() as u64 > self.len {
            return Err(format!("read past the end ({off} + {})", buf.len()));
        }
        self.f.seek(SeekFrom::Start(self.base + off)).map_err(|e| e.to_string())?;
        self.f.read_exact(buf).map_err(|e| e.to_string())
    }
    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        if off + data.len() as u64 > self.len {
            return Err(format!("write past the end ({off} + {})", data.len()));
        }
        self.f.seek(SeekFrom::Start(self.base + off)).map_err(|e| e.to_string())?;
        self.f.write_all(data).map_err(|e| e.to_string())
    }
    fn size(&self) -> u64 {
        self.len
    }
    fn flush(&mut self) -> Result<(), String> {
        self.f.flush().map_err(|e| e.to_string())
    }
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn clock() -> (u64, i32) {
    (now(), 0)
}

fn fat_clock() -> (u32, u32, u32, u32, u32, u32) {
    let s = now();
    let days = (s / 86400) as i64 + 719468;
    let era = days.div_euclid(146097);
    let doe = days - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + (m <= 2) as i64) as u32;
    let r = (s % 86400) as u32;
    (y, m, d, r / 3600, r / 60 % 60, r % 60)
}

struct Node {
    name: String,
    is_dir: bool,
    size: u64,
    /// Last modified (Unix seconds), where the driver's tests compare it.
    mtime: Option<u64>,
}

/// What every driver offers here.
trait Fs {
    fn kind(&self) -> String;
    fn label(&self) -> String;
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String>;
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String>;
    /// Ask for write access: Err(reason) if the driver refuses this volume.
    fn want_write(&mut self) -> Result<(), String> {
        Err("this driver can't write".into())
    }
    fn write(&mut self, _p: &str, _d: &[u8]) -> Result<(), String> {
        Err("read-only".into())
    }
    fn mkdir(&mut self, _p: &str) -> Result<(), String> {
        Err("read-only".into())
    }
    fn remove(&mut self, _p: &str) -> Result<(), String> {
        Err("read-only".into())
    }
    fn rename(&mut self, _a: &str, _b: &str) -> Result<(), String> {
        Err("read-only".into())
    }
    fn case_sensitive(&self) -> bool {
        false
    }
    /// The driver's own consistency check, where it has one (None = no checker). With `fix`,
    /// it repairs what it can.
    fn check(&mut self, _fix: bool) -> Option<Result<fat::Checked, String>> {
        None
    }
    /// Files can be written in pieces and read in ranges.
    fn streams(&self) -> bool {
        false
    }
    fn read_at(&mut self, p: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let d = self.read(p)?;
        let s = (off as usize).min(d.len());
        let n = (d.len() - s).min(buf.len());
        buf[..n].copy_from_slice(&d[s..s + n]);
        Ok(n)
    }
    fn create(&mut self, _p: &str, _size: u64) -> Result<u64, String> {
        Err("no streaming".into())
    }
    fn write_at(&mut self, _h: u64, _off: u64, _d: &[u8]) -> Result<(), String> {
        Err("no streaming".into())
    }
    fn close(&mut self, _h: u64) -> Result<(), String> {
        Err("no streaming".into())
    }
    fn abort(&mut self, _h: u64) {}
    /// (size now, bytes used, smallest size) for drivers that can shrink their volume.
    fn shrink_info(&mut self) -> Option<Result<(u64, u64, u64), String>> {
        None
    }
    /// Shrink to `size` bytes; the new size.
    fn shrink(&mut self, _size: u64) -> Option<Result<u64, String>> {
        None
    }
}

/// The streaming calls of a driver that has them.
macro_rules! streams {
    ($t:ty) => {
        fn streams(&self) -> bool {
            true
        }
        fn read_at(&mut self, p: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
            <$t>::read_at(self, p, off, buf)
        }
        fn create(&mut self, p: &str, size: u64) -> Result<u64, String> {
            <$t>::create(self, p, size)
        }
        fn write_at(&mut self, h: u64, off: u64, d: &[u8]) -> Result<(), String> {
            <$t>::write_at(self, h, off, d)
        }
        fn close(&mut self, h: u64) -> Result<(), String> {
            <$t>::close(self, h)
        }
        fn abort(&mut self, h: u64) {
            <$t>::abort(self, h)
        }
    };
}

impl Fs for fat::FatFs<Img> {
    fn kind(&self) -> String {
        format!("{:?}", self.kind)
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(fat::FatFs::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size as u64, mtime: None }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        fat::FatFs::read(self, p)
    }
    fn want_write(&mut self) -> Result<(), String> {
        self.read_only = false;
        Ok(())
    }
    fn write(&mut self, p: &str, d: &[u8]) -> Result<(), String> {
        fat::FatFs::write(self, p, d)
    }
    fn mkdir(&mut self, p: &str) -> Result<(), String> {
        fat::FatFs::mkdir(self, p)
    }
    fn remove(&mut self, p: &str) -> Result<(), String> {
        fat::FatFs::remove(self, p)
    }
    fn rename(&mut self, a: &str, b: &str) -> Result<(), String> {
        fat::FatFs::rename(self, a, b)
    }
    streams!(fat::FatFs<Img>);
    fn shrink_info(&mut self) -> Option<Result<(u64, u64, u64), String>> {
        Some(fat::FatFs::shrink_info(self))
    }
    fn shrink(&mut self, size: u64) -> Option<Result<u64, String>> {
        Some(fat::FatFs::shrink(self, size, &mut |_, _| {}))
    }
}

impl Fs for exfat::ExFat<Img> {
    fn kind(&self) -> String {
        "exFAT".into()
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(exfat::ExFat::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: None }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        exfat::ExFat::read(self, p)
    }
    fn want_write(&mut self) -> Result<(), String> {
        if self.set_read_only(false) { Ok(()) } else { Err(self.write_refusal().unwrap_or("refused").to_string()) }
    }
    fn write(&mut self, p: &str, d: &[u8]) -> Result<(), String> {
        exfat::ExFat::write(self, p, d)
    }
    fn mkdir(&mut self, p: &str) -> Result<(), String> {
        exfat::ExFat::mkdir(self, p)
    }
    fn remove(&mut self, p: &str) -> Result<(), String> {
        exfat::ExFat::remove(self, p)
    }
    fn rename(&mut self, a: &str, b: &str) -> Result<(), String> {
        exfat::ExFat::rename(self, a, b)
    }
    streams!(exfat::ExFat<Img>);
    fn check(&mut self, fix: bool) -> Option<Result<fat::Checked, String>> {
        Some(exfat::ExFat::check(self, fix))
    }
    fn shrink_info(&mut self) -> Option<Result<(u64, u64, u64), String>> {
        Some(exfat::ExFat::shrink_info(self))
    }
    fn shrink(&mut self, size: u64) -> Option<Result<u64, String>> {
        Some(exfat::ExFat::shrink(self, size, &mut |_, _| {}))
    }
}

impl Fs for ntfs::Ntfs<Img> {
    fn kind(&self) -> String {
        format!("NTFS {}.{}", self.version.0, self.version.1)
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(ntfs::Ntfs::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: None }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        ntfs::Ntfs::read(self, p)
    }
    fn want_write(&mut self) -> Result<(), String> {
        if self.set_read_only(false) { Ok(()) } else { Err(self.write_refusal().unwrap_or("refused").to_string()) }
    }
    fn write(&mut self, p: &str, d: &[u8]) -> Result<(), String> {
        ntfs::Ntfs::write(self, p, d)
    }
    fn mkdir(&mut self, p: &str) -> Result<(), String> {
        ntfs::Ntfs::mkdir(self, p)
    }
    fn remove(&mut self, p: &str) -> Result<(), String> {
        ntfs::Ntfs::remove(self, p)
    }
    fn rename(&mut self, a: &str, b: &str) -> Result<(), String> {
        ntfs::Ntfs::rename(self, a, b)
    }
    streams!(ntfs::Ntfs<Img>);
    fn check(&mut self, fix: bool) -> Option<Result<fat::Checked, String>> {
        if fix {
            return Some(Err("the NTFS checker doesn't repair".into()));
        }
        Some(Ok(fat::Checked { problems: ntfs::Ntfs::check(self), fixed: Vec::new() }))
    }
    fn shrink_info(&mut self) -> Option<Result<(u64, u64, u64), String>> {
        Some(ntfs::Ntfs::shrink_info(self).map(|i| (i.size, i.used, i.min)))
    }
    fn shrink(&mut self, size: u64) -> Option<Result<u64, String>> {
        Some(ntfs::Ntfs::shrink(self, size, &mut |d, t| {
            if t > 0 && (d == t || d % (64 << 20) == 0) {
                eprintln!("shrink: moved {} of {} MiB", d >> 20, t >> 20);
            }
        }))
    }
}

impl Fs for hfsplus::HfsPlus<Img> {
    fn kind(&self) -> String {
        if self.hfsx { "HFSX".into() } else { "HFS+".into() }
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(hfsplus::HfsPlus::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: None }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        hfsplus::HfsPlus::read(self, p)
    }
    fn want_write(&mut self) -> Result<(), String> {
        if self.set_read_only(false) { Ok(()) } else { Err(self.write_refusal().unwrap_or("refused").to_string()) }
    }
    fn write(&mut self, p: &str, d: &[u8]) -> Result<(), String> {
        hfsplus::HfsPlus::write(self, p, d)
    }
    fn mkdir(&mut self, p: &str) -> Result<(), String> {
        hfsplus::HfsPlus::mkdir(self, p)
    }
    fn remove(&mut self, p: &str) -> Result<(), String> {
        hfsplus::HfsPlus::remove(self, p)
    }
    fn rename(&mut self, a: &str, b: &str) -> Result<(), String> {
        hfsplus::HfsPlus::rename(self, a, b)
    }
    streams!(hfsplus::HfsPlus<Img>);
    fn case_sensitive(&self) -> bool {
        self.hfsx
    }
}

impl Fs for iso9660::Iso<Img> {
    fn kind(&self) -> String {
        self.flavor.into()
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(iso9660::Iso::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: None }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        iso9660::Iso::read(self, p)
    }
}

impl Fs for udf::Udf<Img> {
    fn kind(&self) -> String {
        self.version.clone()
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(udf::Udf::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: None }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        udf::Udf::read(self, p)
    }
}

impl Fs for apfs::Apfs<Img> {
    fn kind(&self) -> String {
        "APFS".into()
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(apfs::Apfs::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: None }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        apfs::Apfs::read(self, p)
    }
    fn want_write(&mut self) -> Result<(), String> {
        Err(self.write_refusal().unwrap_or("read-only").to_string())
    }
}

impl Fs for xfs::Xfs<Img> {
    fn kind(&self) -> String {
        "XFS".into()
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(xfs::Xfs::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: Some(e.mtime) }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        // in pieces, the way the kernel streams big files
        let size = xfs::Xfs::stat(self, p)?.size as usize;
        let mut out = vec![0u8; size];
        let mut off = 0;
        while off < size {
            let n = xfs::Xfs::read_at(self, p, off as u64, &mut out[off..(off + 1_000_003).min(size)])?;
            if n == 0 {
                return Err("short read".into());
            }
            off += n;
        }
        Ok(out)
    }
    fn want_write(&mut self) -> Result<(), String> {
        Err("GH.OS.T reads XFS but doesn't write it yet".into())
    }
}

impl Fs for btrfs::Btrfs<Img> {
    fn kind(&self) -> String {
        "btrfs".into()
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(btrfs::Btrfs::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: Some(e.mtime) }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        // in pieces, the way the kernel streams big files
        let size = btrfs::Btrfs::stat(self, p)?.size as usize;
        let mut out = vec![0u8; size];
        let mut off = 0;
        while off < size {
            let n = btrfs::Btrfs::read_at(self, p, off as u64, &mut out[off..(off + 1_000_003).min(size)])?;
            if n == 0 {
                return Err("short read".into());
            }
            off += n;
        }
        Ok(out)
    }
    fn want_write(&mut self) -> Result<(), String> {
        Err("GH.OS.T reads btrfs but doesn't write it yet".into())
    }
}

impl Fs for refs::Refs<Img> {
    fn kind(&self) -> String {
        format!("ReFS {}.{}", self.version.0, self.version.1)
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(refs::Refs::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: Some(e.mtime) }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        // in pieces, the way the kernel streams big files
        let size = refs::Refs::stat(self, p)?.size as usize;
        let mut out = vec![0u8; size];
        let mut off = 0;
        while off < size {
            let n = refs::Refs::read_at(self, p, off as u64, &mut out[off..(off + 1_000_003).min(size)])?;
            if n == 0 {
                return Err("short read".into());
            }
            off += n;
        }
        Ok(out)
    }
    fn want_write(&mut self) -> Result<(), String> {
        Err("GH.OS.T reads ReFS but doesn't write it".into())
    }
}

impl Fs for ext4::Ext4<Img> {
    fn kind(&self) -> String {
        self.version.into()
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn list(&mut self, p: &str) -> Result<Vec<Node>, String> {
        Ok(ext4::Ext4::list(self, p)?.into_iter().map(|e| Node { name: e.name, is_dir: e.is_dir, size: e.size, mtime: None }).collect())
    }
    fn read(&mut self, p: &str) -> Result<Vec<u8>, String> {
        ext4::Ext4::read(self, p)
    }
    fn want_write(&mut self) -> Result<(), String> {
        if self.set_read_only(false) { Ok(()) } else { Err(self.write_refusal().unwrap_or("refused").to_string()) }
    }
    fn write(&mut self, p: &str, d: &[u8]) -> Result<(), String> {
        ext4::Ext4::write(self, p, d)
    }
    fn mkdir(&mut self, p: &str) -> Result<(), String> {
        ext4::Ext4::mkdir(self, p)
    }
    fn remove(&mut self, p: &str) -> Result<(), String> {
        ext4::Ext4::remove(self, p)
    }
    fn rename(&mut self, a: &str, b: &str) -> Result<(), String> {
        ext4::Ext4::rename(self, a, b)
    }
    streams!(ext4::Ext4<Img>);
    fn check(&mut self, fix: bool) -> Option<Result<fat::Checked, String>> {
        Some(ext4::Ext4::check(self, fix))
    }
    fn case_sensitive(&self) -> bool {
        true
    }
}

fn raw_img(path: &str) -> RawImg {
    let f = OpenOptions::new().read(true).write(true).open(path).unwrap_or_else(|e| die(&format!("{path}: {e}")));
    let base: u64 = std::env::var("GHOST_OFFSET").ok().and_then(|o| o.parse().ok()).unwrap_or(0);
    let len = f.metadata().map(|m| m.len()).unwrap_or(0).saturating_sub(base);
    RawImg { f, len, base }
}

/// The key material of the volume unlocked once with GHOST_UNLOCK (unlocking is slow): BitLocker
/// (true) or LUKS.
static UNLOCKED: std::sync::OnceLock<(bool, Vec<u8>)> = std::sync::OnceLock::new();

fn unlocked(path: &str) -> Box<dyn ByteIo> {
    let Ok(secret) = std::env::var("GHOST_UNLOCK") else { return Box::new(raw_img(path)) };
    // "-": no secret (a suspended drive; an empty variable doesn't survive the trip from WSL)
    let secret = if secret == "-" { String::new() } else { secret };
    let bitlocker = match UNLOCKED.get() {
        Some((b, _)) => *b,
        None => bitlocker::probe(&mut raw_img(path)).is_some(),
    };
    // neither: the secret is for what's inside (an encrypted APFS volume)
    if !bitlocker && UNLOCKED.get().is_none() && luks::probe(&mut raw_img(path)).is_none() {
        return Box::new(raw_img(path));
    }
    if bitlocker {
        let b = match UNLOCKED.get() {
            Some((_, k)) => bitlocker::BitLocker::reopen(raw_img(path), k),
            None => bitlocker::BitLocker::unlock(raw_img(path), &secret).inspect(|b| {
                let _ = UNLOCKED.set((true, b.key_material().to_vec()));
            }),
        };
        return Box::new(b.unwrap_or_else(|e| die(&format!("BitLocker: {e}"))));
    }
    let l = match UNLOCKED.get() {
        Some((_, k)) => luks::Luks::reopen(raw_img(path), k),
        None => luks::Luks::unlock(raw_img(path), &secret, None).inspect(|l| {
            let _ = UNLOCKED.set((false, l.key_material().to_vec()));
        }),
    };
    Box::new(l.unwrap_or_else(|e| die(&format!("LUKS: {e}"))))
}

fn img(path: &str) -> Img {
    if std::env::var("GHOST_UNLOCK").is_err() && std::env::var("GHOST_LV").is_err() {
        return Img::Raw(raw_img(path));
    }
    let mut dev = unlocked(path);
    if let Ok(name) = std::env::var("GHOST_LV") {
        let g = match lvm::probe(&mut dev) {
            Some(Ok(g)) => g,
            Some(Err(e)) => die(&format!("LVM: {e}")),
            None => die("not an LVM physical volume"),
        };
        let lv = g.lvs.iter().find(|l| l.name == name).unwrap_or_else(|| die(&format!("no logical volume {name} in {}", g.name)));
        return Img::Layered(Box::new(lvm::LvIo::new(dev, lv).unwrap_or_else(|e| die(&e))));
    }
    Img::Layered(dev)
}

fn open(path: &str) -> Box<dyn Fs> {
    if let Ok(x) = exfat::ExFat::open(img(path), clock) {
        return Box::new(x);
    }
    match ntfs::Ntfs::open(img(path), now) {
        Ok(x) => return Box::new(x),
        Err(e) if !e.starts_with("not an NTFS") => die(&format!("NTFS: {e}")),
        _ => {}
    }
    match hfsplus::HfsPlus::open(img(path), now) {
        Ok(x) => return Box::new(x),
        Err(e) if !e.starts_with("not an HFS+") => die(&format!("HFS+: {e}")),
        _ => {}
    }
    match apfs::Apfs::open(img(path)) {
        Ok(mut x) => {
            if let Ok(pw) = std::env::var("GHOST_UNLOCK") {
                if !x.locked().is_empty() {
                    x.unlock(&pw).unwrap_or_else(|e| die(&format!("APFS: {e}")));
                    // the kernel hands the keys to drivers opened later: do the same
                    let keys = x.keys();
                    x = apfs::Apfs::open(img(path)).unwrap_or_else(|e| die(&format!("APFS: {e}")));
                    x.set_keys(&keys);
                }
            }
            return Box::new(x);
        }
        Err(e) if !e.starts_with("not an APFS") => die(&format!("APFS: {e}")),
        _ => {}
    }
    match refs::Refs::open(img(path)) {
        Ok(x) => return Box::new(x),
        Err(e) if !e.starts_with("not a ReFS") => die(&format!("ReFS: {e}")),
        _ => {}
    }
    match btrfs::Btrfs::open(img(path)) {
        Ok(x) => return Box::new(x),
        Err(e) if !e.starts_with("not a btrfs") => die(&format!("btrfs: {e}")),
        _ => {}
    }
    match xfs::Xfs::open(img(path)) {
        Ok(x) => return Box::new(x),
        Err(e) if !e.starts_with("not an XFS") => die(&format!("XFS: {e}")),
        _ => {}
    }
    if let Ok(x) = ext4::Ext4::open(img(path), now) {
        return Box::new(x);
    }
    // UDF first: discs with both (Windows' ISOs) keep only a note in their ISO 9660 part
    match udf::Udf::open(img(path)) {
        Ok(x) => return Box::new(x),
        Err(e) if !e.starts_with("not a UDF") => die(&format!("UDF: {e}")),
        _ => {}
    }
    if let Ok(x) = iso9660::Iso::open(img(path)) {
        return Box::new(x);
    }
    if let Ok(x) = fat::FatFs::open(img(path), true, fat_clock) {
        return Box::new(x);
    }
    die("no filesystem GH.OS.T knows")
}

fn open_rw(path: &str) -> Box<dyn Fs> {
    let mut fs = open(path);
    if let Err(e) = fs.want_write() {
        die(&format!("{} refuses writing: {e}", fs.kind()));
    }
    fs
}

fn die(msg: &str) -> ! {
    eprintln!("fstest: {msg}");
    exit(1)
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

fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

fn manifest(fs: &mut dyn Fs) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec!["/".to_string()];
    while let Some(d) = stack.pop() {
        for e in fs.list(&d).unwrap_or_else(|e| die(&format!("list {d}: {e}"))) {
            let p = join(&d, &e.name);
            if e.is_dir {
                out.push(format!("{p}/\t-\t-"));
                stack.push(p);
            } else {
                let data = match fs.read(&p) {
                    Ok(d) => d,
                    // encrypted files can't be read by anyone without the key: listed as such
                    Err(err) if err.contains("encrypted") => {
                        out.push(format!("{p}\t{}\tencrypted", e.size));
                        continue;
                    }
                    Err(err) => die(&format!("read {p}: {err}")),
                };
                if data.len() as u64 != e.size {
                    die(&format!("{p}: listed as {} bytes, read {}", e.size, data.len()));
                }
                out.push(format!("{p}\t{}\t{:08x}", data.len(), crc32(&data)));
            }
        }
    }
    out.sort();
    out
}

// ---------------------------------------------------------------- torture

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> Option<&'a T> {
        if v.is_empty() { None } else { v.get(self.below(v.len() as u64) as usize) }
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n + 8);
        // mostly compressible-looking text with random runs, like real files
        while v.len() < n {
            let x = self.next();
            if x % 4 == 0 {
                v.extend_from_slice(b"GH.OS.T filesystem test line\n");
            } else {
                v.extend_from_slice(&x.to_le_bytes());
            }
        }
        v.truncate(n);
        v
    }
}

const WORDS: &[&str] = &[
    "report", "Photo", "notes", "été", "日本", "data", "Résumé", "a", "long name with spaces", "x", "ünïcödé", "Backup", "2026", "Ω", "draft (2)",
    "FINAL", "tmp", "música", "Привет", "файл",
];

#[derive(Clone)]
enum M {
    Dir,
    File(Vec<u8>),
    /// A file nobody can read without a key (EFS): only its size is known.
    Sealed(u64),
}

struct Torture {
    rng: Rng,
    model: BTreeMap<String, M>,
    case_sensitive: bool,
    capacity: u64,
}

impl Torture {
    fn used(&self) -> u64 {
        self.model.values().map(|m| match m { M::File(d) => d.len() as u64, M::Sealed(n) => *n, M::Dir => 0 }).sum()
    }
    fn dirs(&self) -> Vec<String> {
        let mut v = vec!["/".to_string()];
        v.extend(self.model.iter().filter(|(_, m)| matches!(m, M::Dir)).map(|(k, _)| k.clone()));
        v
    }
    fn files(&self) -> Vec<String> {
        self.model.iter().filter(|(_, m)| !matches!(m, M::Dir)).map(|(k, _)| k.clone()).collect()
    }
    fn parent(p: &str) -> String {
        match p.rsplit_once('/') {
            Some(("", _)) | None => "/".into(),
            Some((d, _)) => d.into(),
        }
    }
    fn fold(&self, s: &str) -> String {
        if self.case_sensitive { s.into() } else { s.to_lowercase() }
    }
    fn taken(&self, dir: &str, name: &str) -> bool {
        let want = self.fold(name);
        self.model.keys().any(|k| Self::parent(k) == dir && self.fold(k.rsplit('/').next().unwrap()) == want)
    }
    fn name(&mut self, dir: &str) -> String {
        loop {
            let mut s = String::new();
            for i in 0..1 + self.rng.below(3) {
                if i > 0 {
                    s.push(*self.rng.pick(&[' ', '-', '_']).unwrap());
                }
                s.push_str(self.rng.pick(WORDS).unwrap());
            }
            if self.rng.below(12) == 0 {
                // long names: several name entries / long keys
                while s.len() < 150 {
                    s.push_str(" and more");
                }
            }
            s.push_str(&format!(" {}", self.rng.below(1000)));
            if self.rng.below(2) == 0 {
                s.push_str(self.rng.pick(&[".txt", ".jpg", ".bin", ".tar.gz", ".MP3"]).unwrap());
            }
            if !self.taken(dir, &s) {
                return s;
            }
        }
    }
    fn size(&mut self) -> usize {
        match self.rng.below(100) {
            0..=9 => 0,
            10..=39 => self.rng.below(300) as usize,
            40..=69 => 1000 + self.rng.below(40_000) as usize,
            70..=91 => 40_000 + self.rng.below(260_000) as usize,
            _ => 300_000 + self.rng.below(1_700_000) as usize,
        }
    }

    fn check_file(&self, fs: &mut dyn Fs, p: &str) -> Result<(), String> {
        let Some(M::File(want)) = self.model.get(p) else { return Ok(()) };
        let got = fs.read(p).map_err(|e| format!("read {p}: {e}"))?;
        if got != *want {
            let at = got.iter().zip(want.iter()).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
            return Err(format!("{p}: content differs ({} bytes, expected {}; first difference at {at})", got.len(), want.len()));
        }
        if fs.streams() && !want.is_empty() {
            // a few ranges, some running past the end
            let mut r = Rng((want.len() as u64).wrapping_mul(0x9E37_79B9) | 1);
            for _ in 0..3 {
                let off = r.below(want.len() as u64 + 10);
                let len = 1 + r.below(70_000) as usize;
                let mut buf = vec![0xAAu8; len];
                let n = fs.read_at(p, off, &mut buf).map_err(|e| format!("read_at {p} {off}+{len}: {e}"))?;
                let s = (off as usize).min(want.len());
                let expect = &want[s..(s + len).min(want.len())];
                if n != expect.len() || buf[..n] != *expect {
                    return Err(format!("{p}: read_at({off}, {len}) gave {n} bytes that differ (expected {})", expect.len()));
                }
            }
        }
        Ok(())
    }

    /// Write a file in pieces: shuffled chunks of random sizes.
    fn stream_write(&mut self, fs: &mut dyn Fs, p: &str, data: &[u8]) -> Result<(), String> {
        let h = fs.create(p, data.len() as u64)?;
        let mut pieces = Vec::new();
        let mut at = 0;
        while at < data.len() {
            let n = (1 + self.rng.below(90_000) as usize).min(data.len() - at);
            pieces.push((at, n));
            at += n;
        }
        for i in (1..pieces.len()).rev() {
            let j = self.rng.below(i as u64 + 1) as usize;
            pieces.swap(i, j);
        }
        for (at, n) in pieces {
            if let Err(e) = fs.write_at(h, at as u64, &data[at..at + n]) {
                fs.abort(h);
                return Err(e);
            }
        }
        fs.close(h)
    }

    /// A create, overwrite or burst write: whole, or in pieces when the driver streams.
    fn put(&mut self, fs: &mut dyn Fs, p: &str, data: &[u8]) -> Result<(), String> {
        if fs.streams() && self.rng.below(2) == 0 {
            self.stream_write(fs, p, data)
        } else {
            fs.write(p, data)
        }
    }

    fn check_all(&self, fs: &mut dyn Fs) -> Result<(), String> {
        for d in self.dirs() {
            let mut got: Vec<(String, bool, u64)> = fs.list(&d).map_err(|e| format!("list {d}: {e}"))?.into_iter().map(|n| (n.name, n.is_dir, if n.is_dir { 0 } else { n.size })).collect();
            got.sort();
            let mut want: Vec<(String, bool, u64)> = self
                .model
                .iter()
                .filter(|(k, _)| Self::parent(k) == d)
                .map(|(k, m)| (k.rsplit('/').next().unwrap().to_string(), matches!(m, M::Dir), match m { M::File(x) => x.len() as u64, M::Sealed(n) => *n, M::Dir => 0 }))
                .collect();
            want.sort();
            if got != want {
                let extra: Vec<_> = got.iter().filter(|g| !want.contains(g)).collect();
                let missing: Vec<_> = want.iter().filter(|w| !got.contains(w)).collect();
                return Err(format!("list {d}: {} entries, expected {}\n  unexpected {extra:?}\n  missing {missing:?}", got.len(), want.len()));
            }
        }
        for f in self.files() {
            self.check_file(fs, &f)?;
        }
        Ok(())
    }

    fn step(&mut self, fs: &mut dyn Fs) -> Result<String, String> {
        let full = self.used() > self.capacity * 45 / 100;
        // now and then a burst: many names into one folder (index splits, folder growth), or
        // most of a big folder's files deleted (index merges)
        if self.rng.below(150) == 0 && !full {
            let d = self.rng.pick(&self.dirs()).unwrap().clone();
            for k in 0..150 {
                let p = join(&d, &format!("{} burst {k}", self.name(&d)));
                let n = self.rng.below(200) as usize;
                let data = self.rng.bytes(n);
                self.put(fs, &p, &data).map_err(|e| format!("burst create {p}: {e}"))?;
                self.model.insert(p, M::File(data));
            }
            return Ok(format!("burst: 150 files into {d}"));
        }
        if self.rng.below(150) == 0 {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for f in self.files() {
                *counts.entry(Self::parent(&f)).or_default() += 1;
            }
            if let Some((d, _)) = counts.into_iter().max_by_key(|(_, n)| *n) {
                let victims: Vec<String> = self.files().into_iter().filter(|f| Self::parent(f) == d && self.rng.below(4) != 0).collect();
                for p in &victims {
                    fs.remove(p).map_err(|e| format!("bulk remove {p}: {e}"))?;
                    self.model.remove(p);
                }
                return Ok(format!("bulk delete: {} files from {d}", victims.len()));
            }
        }
        let r = self.rng.below(100);
        let r = if full && r < 45 { 70 + r % 17 } else { r };
        match r {
            0..=29 => {
                let d = self.rng.pick(&self.dirs()).unwrap().clone();
                let n = self.name(&d);
                let p = join(&d, &n);
                let sz = self.size();
                let data = self.rng.bytes(sz);
                self.put(fs, &p, &data).map_err(|e| format!("create {p} ({sz} bytes): {e}"))?;
                self.model.insert(p.clone(), M::File(data));
                Ok(format!("create {p} {sz}"))
            }
            30..=44 => {
                let Some(p) = self.rng.pick(&self.files()).cloned() else { return Ok("-".into()) };
                let sz = self.size();
                let data = self.rng.bytes(sz);
                if fs.streams() && self.rng.below(10) == 0 {
                    // started and given up: the old contents must survive
                    let h = fs.create(&p, sz as u64).map_err(|e| format!("create {p}: {e}"))?;
                    if sz > 0 {
                        let half = sz / 2;
                        fs.write_at(h, 0, &data[..half]).map_err(|e| format!("write_at {p}: {e}"))?;
                    }
                    fs.abort(h);
                    self.check_file(fs, &p)?;
                    return Ok(format!("overwrite {p} {sz} abandoned"));
                }
                if fs.streams() && self.rng.below(8) == 0 {
                    // two files written at once, closed in the other order
                    if let Some(q) = self.rng.pick(&self.files()).cloned().filter(|q| *q != p) {
                        let sz2 = self.size();
                        let data2 = self.rng.bytes(sz2);
                        let ha = fs.create(&p, data.len() as u64).map_err(|e| format!("create {p}: {e}"))?;
                        let hb = fs.create(&q, data2.len() as u64).map_err(|e| format!("create {q}: {e}"))?;
                        fs.write_at(ha, 0, &data).map_err(|e| format!("write_at {p}: {e}"))?;
                        fs.write_at(hb, 0, &data2).map_err(|e| format!("write_at {q}: {e}"))?;
                        fs.close(hb).map_err(|e| format!("close {q}: {e}"))?;
                        fs.close(ha).map_err(|e| format!("close {p}: {e}"))?;
                        self.model.insert(p.clone(), M::File(data));
                        self.model.insert(q.clone(), M::File(data2));
                        return Ok(format!("overwrite {p} and {q} at once"));
                    }
                }
                self.put(fs, &p, &data).map_err(|e| format!("overwrite {p} ({sz} bytes): {e}"))?;
                self.model.insert(p.clone(), M::File(data));
                Ok(format!("overwrite {p} {sz}"))
            }
            45..=54 => {
                let d = self.rng.pick(&self.dirs()).unwrap().clone();
                if d.matches('/').count() > 5 {
                    return Ok("-".into());
                }
                let p = join(&d, &self.name(&d));
                fs.mkdir(&p).map_err(|e| format!("mkdir {p}: {e}"))?;
                self.model.insert(p.clone(), M::Dir);
                Ok(format!("mkdir {p}"))
            }
            55..=69 => {
                let all: Vec<String> = self.model.keys().cloned().collect();
                let Some(from) = self.rng.pick(&all).cloned() else { return Ok("-".into()) };
                let is_dir = matches!(self.model[&from], M::Dir);
                let dirs: Vec<String> = self.dirs().into_iter().filter(|d| !is_dir || (*d != from && !d.starts_with(&format!("{from}/")))).collect();
                let to_dir = if self.rng.below(2) == 0 { Self::parent(&from) } else { self.rng.pick(&dirs).unwrap().clone() };
                let to = join(&to_dir, &self.name(&to_dir));
                fs.rename(&from, &to).map_err(|e| format!("rename {from} -> {to}: {e}"))?;
                let moved: Vec<(String, M)> = self.model.iter().filter(|(k, _)| **k == from || k.starts_with(&format!("{from}/"))).map(|(k, m)| (k.clone(), m.clone())).collect();
                for (k, m) in moved {
                    self.model.remove(&k);
                    self.model.insert(format!("{to}{}", &k[from.len()..]), m);
                }
                Ok(format!("rename {from} -> {to}"))
            }
            70..=81 => {
                let Some(p) = self.rng.pick(&self.files()).cloned() else { return Ok("-".into()) };
                fs.remove(&p).map_err(|e| format!("remove {p}: {e}"))?;
                self.model.remove(&p);
                Ok(format!("remove {p}"))
            }
            82..=86 => {
                let empty: Vec<String> = self.dirs().into_iter().filter(|d| d != "/" && !self.model.keys().any(|k| Self::parent(k) == *d)).collect();
                let Some(p) = self.rng.pick(&empty).cloned() else { return Ok("-".into()) };
                fs.remove(&p).map_err(|e| format!("rmdir {p}: {e}"))?;
                self.model.remove(&p);
                Ok(format!("rmdir {p}"))
            }
            87..=89 => {
                // a non-empty folder must refuse to go
                let full: Vec<String> = self.dirs().into_iter().filter(|d| d != "/" && self.model.keys().any(|k| Self::parent(k) == *d)).collect();
                let Some(p) = self.rng.pick(&full).cloned() else { return Ok("-".into()) };
                if fs.remove(&p).is_ok() {
                    return Err(format!("removing non-empty {p} succeeded"));
                }
                Ok(format!("rmdir {p} refused (not empty)"))
            }
            _ => {
                let Some(p) = self.rng.pick(&self.files()).cloned() else { return Ok("-".into()) };
                self.check_file(fs, &p)?;
                Ok(format!("check {p}"))
            }
        }
    }
}

fn torture(image: &str, seed: u64, ops: usize) {
    let mut fs = open_rw(image);
    let capacity = img(image).size();
    // start from whatever is on the volume
    let mut model = BTreeMap::new();
    for line in manifest(fs.as_mut()) {
        let parts: Vec<&str> = line.split('\t').collect();
        if let Some(d) = parts[0].strip_suffix('/') {
            model.insert(d.to_string(), M::Dir);
        } else {
            if parts[2] == "encrypted" {
                model.insert(parts[0].to_string(), M::Sealed(parts[1].parse().unwrap_or(0)));
                continue;
            }
            let data = fs.read(parts[0]).unwrap();
            model.insert(parts[0].to_string(), M::File(data));
        }
    }
    let mut t = Torture { rng: Rng(seed.max(1) * 0x9E37_79B9_7F4A_7C15), model, case_sensitive: fs.case_sensitive(), capacity };
    let mut log: Vec<String> = Vec::new();
    for i in 0..ops {
        match t.step(fs.as_mut()) {
            Ok(s) => log.push(s),
            Err(e) => {
                for l in log.iter().rev().take(8).rev() {
                    eprintln!("  ... {l}");
                }
                die(&format!("operation {i}: {e}"));
            }
        }
        if i % 97 == 96 || std::env::var("FSTEST_CHECK_EVERY").is_ok() {
            if let Err(e) = t.check_all(fs.as_mut()) {
                for l in log.iter().rev().take(8).rev() {
                    eprintln!("  ... {l}");
                }
                die(&format!("after operation {i} ({}): {e}", log.last().unwrap()));
            }
        }
        if i % 251 == 250 {
            // reopen: everything must have reached the disk
            drop(fs);
            fs = open_rw(image);
            if let Err(e) = t.check_all(fs.as_mut()) {
                die(&format!("after reopening at operation {i}: {e}"));
            }
        }
    }
    drop(fs);
    let mut fs = open(image);
    if let Err(e) = t.check_all(fs.as_mut()) {
        die(&format!("final check after reopening: {e}"));
    }
    let files = t.files().len();
    let dirs = t.dirs().len() - 1;
    eprintln!("torture: {ops} operations, {files} files and {dirs} folders ({} KiB) all match", t.used() / 1024);
    for l in manifest(fs.as_mut()) {
        println!("{l}");
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 3 {
        die("usage: fstest <image> info|ls|cat|manifest|put|mkdir|rm|mv|torture ... (see source header)");
    }
    let image = &a[1];
    let arg = |i: usize| a.get(i).map(|s| s.as_str()).unwrap_or_else(|| die("missing argument"));
    match a[2].as_str() {
        "info" => {
            let mut fs = open(image);
            let w = match fs.want_write() {
                Ok(()) => "writable".to_string(),
                Err(e) => format!("read-only: {e}"),
            };
            println!("{} volume '{}' ({w})", fs.kind(), fs.label());
        }
        "ls" => {
            let mut fs = open(image);
            for e in fs.list(a.get(3).map(|s| s.as_str()).unwrap_or("/")).unwrap_or_else(|e| die(&e)) {
                println!("{}{:>12}  {}", if e.is_dir { "d" } else { "-" }, e.size, e.name);
            }
        }
        "cat" => {
            let mut fs = open(image);
            let d = fs.read(arg(3)).unwrap_or_else(|e| die(&e));
            match a.get(4) {
                Some(out) => std::fs::write(out, &d).unwrap(),
                None => std::io::stdout().write_all(&d).unwrap(),
            }
        }
        "format" => {
            // fstest <image> format <exfat|ext4|hfsplus|hfsx|ntfs|apfs|apfs-cs> [label]
            let mut dev = img(image);
            let label = a.get(4).map(|s| s.as_str()).unwrap_or("");
            let serial = now() as u32 ^ 0x5A5A_1234;
            let r = match arg(3) {
                "exfat" => exfat::format(&mut dev, label, serial),
                "hfsplus" => hfsplus::format(&mut dev, label, now, false),
                "hfsx" => hfsplus::format(&mut dev, label, now, true),
                "ext4" => ext4::format(&mut dev, label, now() ^ 0x6E78_7434_F00D, now),
                "ntfs" => ntfs::format(&mut dev, label, (now() << 20) ^ 0x4E54_4653_1234_5678, now, 0),
                "apfs" => apfs::format(&mut dev, label, now() * 1_000_000_000, now() ^ 0x4150_4653, false),
                "apfs-cs" => apfs::format(&mut dev, label, now() * 1_000_000_000, now() ^ 0x4150_4653, true),
                k => Err(format!("fstest can't format {k}")),
            };
            r.unwrap_or_else(|e| die(&e));
            println!("formatted {} as {}", image, arg(3));
        }
        "plain" => {
            // fstest <image> plain <out>: save the volume as GH.OS.T sees it (through GHOST_UNLOCK
            // and GHOST_LV)
            let out = arg(3);
            let mut v = img(image);
            let mut f = File::create(out).unwrap_or_else(|e| die(&e.to_string()));
            let size = v.size();
            let mut off = 0;
            let mut buf = vec![0u8; 1 << 20];
            while off < size {
                let n = (size - off).min(buf.len() as u64) as usize;
                v.read_at(off, &mut buf[..n]).unwrap_or_else(|e| die(&e));
                f.write_all(&buf[..n]).unwrap();
                off += n as u64;
            }
            println!("saved {size} bytes to {out}");
        }
        "lvm" => {
            // fstest <image> lvm: the volume group and its logical volumes (GHOST_UNLOCK applies)
            let mut dev = unlocked(image);
            match lvm::probe(&mut dev) {
                None => die("not an LVM physical volume"),
                Some(Err(e)) => die(&e),
                Some(Ok(g)) => {
                    println!("volume group {}", g.name);
                    for l in &g.lvs {
                        println!("  {}  {} bytes{}", l.name, l.size, l.refusal.as_ref().map(|r| format!("  ({r})")).unwrap_or_default());
                    }
                }
            }
        }
        "luks" => {
            // fstest <image> luks: what the header says
            match luks::probe(&mut raw_img(image)) {
                None => die("not LUKS"),
                Some(i) => println!("LUKS{} {} kdf {} ({} KiB) uuid {} label \"{}\"", i.version, i.cipher, i.kdf, i.memory_kib, i.uuid, i.label),
            }
        }
        "bitlocker" => {
            // fstest <image> bitlocker: what protects it; with GHOST_UNLOCK, also save the plain
            // volume: fstest <image> bitlocker <out>
            let mut raw = raw_img(image);
            match bitlocker::probe(&mut raw) {
                None => die("not BitLocker"),
                Some(i) => println!("BitLocker, {}; protectors {:?}; \"{}\"", i.method_name(), i.protectors, i.description),
            }
            if let Some(out) = a.get(3) {
                let mut v = img(image);
                let mut f = File::create(out).unwrap_or_else(|e| die(&e.to_string()));
                let mut off = 0;
                let size = v.size();
                let mut buf = vec![0u8; 1 << 20];
                while off < size {
                    let n = (size - off).min(buf.len() as u64) as usize;
                    v.read_at(off, &mut buf[..n]).unwrap_or_else(|e| die(&e));
                    f.write_all(&buf[..n]).unwrap();
                    off += n as u64;
                }
                println!("saved the plain volume ({size} bytes) to {out}");
            }
        }
        "check" | "repair" => {
            let mut fs = open(image);
            match fs.check(arg(2) == "repair") {
                None => println!("{}: no built-in checker", fs.kind()),
                Some(Err(e)) => die(&e),
                Some(Ok(c)) => {
                    for l in &c.fixed {
                        println!("fixed: {l}");
                    }
                    for l in c.problems.iter().take(40) {
                        println!("problem: {l}");
                    }
                    if c.problems.is_empty() {
                        println!("{}: clean", fs.kind());
                    } else {
                        die(&format!("{} problems", c.problems.len()));
                    }
                }
            }
        }
        "mft-runs" => {
            let mut fs = ntfs::Ntfs::open(img(image), now).unwrap_or_else(|e| die(&e));
            for l in fs.layout() {
                println!("{l}");
            }
        }
        "tree-sizes" => {
            // fstest <image> tree-sizes <path>...: bytes, files and online-only files under each
            let mut fs = ntfs::Ntfs::open(img(image), now).unwrap_or_else(|e| die(&e));
            let paths: Vec<String> = a[3..].to_vec();
            let t = fs.tree_sizes(&paths, &mut |_, _| {}).unwrap_or_else(|e| die(&e));
            for (p, (bytes, files, online)) in paths.iter().zip(t) {
                println!("{p}\t{bytes}\t{files}\t{online}");
            }
        }
        "remove-trees" => {
            // fstest <image> remove-trees <path>... [--keep <path>...] | label <name>
            let mut fs = ntfs::Ntfs::open(img(image), now).unwrap_or_else(|e| die(&e));
            if !fs.set_read_only(false) {
                die(fs.write_refusal().unwrap_or("read-only"));
            }
            let split = a.iter().position(|x| x == "--keep").unwrap_or(a.len());
            let paths: Vec<String> = a[3..split].to_vec();
            let keep: Vec<String> = a.get(split + 1..).map(|k| k.to_vec()).unwrap_or_default();
            let started = std::time::Instant::now();
            let (files, bytes) = fs
                .remove_trees(&paths, &keep, &mut |d, t| {
                    if t > 0 && d * 4 / t != (d.saturating_sub(1)) * 4 / t {
                        eprintln!("remove-trees: {d} of {t} records");
                    }
                })
                .unwrap_or_else(|e| die(&e));
            println!("removed {files} files, freed {bytes} bytes in {} ms", started.elapsed().as_millis());
        }
        "label" => {
            // fstest <image> label <name>
            let mut fs = ntfs::Ntfs::open(img(image), now).unwrap_or_else(|e| die(&e));
            if !fs.set_read_only(false) {
                die(fs.write_refusal().unwrap_or("read-only"));
            }
            fs.set_label(arg(3)).unwrap_or_else(|e| die(&e));
        }
        "grow" => {
            // fstest <image> grow <bytes>: the image file must already be that big
            let mut fs = ntfs::Ntfs::open(img(image), now).unwrap_or_else(|e| die(&e));
            if !fs.set_read_only(false) {
                die(fs.write_refusal().unwrap_or("read-only"));
            }
            let want: u64 = arg(3).parse().unwrap_or_else(|_| die("size in bytes"));
            let n = fs.grow(want).unwrap_or_else(|e| die(&e));
            println!("grown to {n}");
        }
        "shrink-info" => {
            let mut fs = open(image);
            match fs.shrink_info() {
                None => die(&format!("{} can't be shrunk", fs.kind())),
                Some(Err(e)) => die(&e),
                Some(Ok((size, used, min))) => println!("size {size} used {used} min {min}"),
            }
        }
        "shrink" => {
            // fstest <image> shrink <bytes>: shrink the volume; the image file is then cut to
            // the new size by the caller (as a partition would be)
            let mut fs = open_rw(image);
            let want: u64 = arg(3).parse().unwrap_or_else(|_| die("size in bytes"));
            match fs.shrink(want) {
                None => die(&format!("{} can't be shrunk", fs.kind())),
                Some(Err(e)) => die(&e),
                Some(Ok(n)) => println!("shrunk to {n}"),
            }
        }
        "manifest" => {
            let mut fs = open(image);
            for l in manifest(fs.as_mut()) {
                println!("{l}");
            }
        }
        // the decompressors on their own: <input> unlzfse|unlzvn <output> [size], and a macOS
        // compressed file from its decmpfs header and resource fork ("-": none), whole or a range
        "unlzfse" | "unlzvn" => {
            let src = std::fs::read(image).unwrap_or_else(|e| die(&e.to_string()));
            let mut out = Vec::new();
            let r = if a[2] == "unlzfse" { lzfse::lzfse(&src, &mut out, 1 << 31) } else { lzfse::lzvn(&src, &mut out, 0, arg(4).parse().unwrap_or(1 << 31)) };
            r.unwrap_or_else(|e| die(&e));
            std::fs::write(arg(3), &out).unwrap_or_else(|e| die(&e.to_string()));
        }
        "decmpfs" => {
            let h = std::fs::read(image).unwrap_or_else(|e| die(&e.to_string()));
            let rsrc = arg(3);
            let (off, len) = (a.get(5).and_then(|x| x.parse().ok()).unwrap_or(0u64), a.get(6).and_then(|x| x.parse().ok()).unwrap_or(usize::MAX));
            let out = decmpfs::read(&h, || Ok((rsrc != "-").then(|| std::fs::read(rsrc).unwrap_or_else(|e| die(&e.to_string())))), off, len).unwrap_or_else(|e| die(&e));
            std::fs::write(arg(4), &out).unwrap_or_else(|e| die(&e.to_string()));
        }
        "times" => {
            // every entry's last-modified time, where the driver reports it: path<TAB>seconds
            let mut fs = open(image);
            let mut out = Vec::new();
            let mut stack = vec!["/".to_string()];
            while let Some(d) = stack.pop() {
                for e in fs.list(&d).unwrap_or_else(|e| die(&e)) {
                    let p = join(&d, &e.name);
                    if let Some(t) = e.mtime {
                        out.push(format!("{p}	{t}"));
                    }
                    if e.is_dir {
                        stack.push(p);
                    }
                }
            }
            out.sort();
            for l in out {
                println!("{l}");
            }
        }
        "put" => {
            let data = std::fs::read(arg(3)).unwrap_or_else(|e| die(&e.to_string()));
            open_rw(image).write(arg(4), &data).unwrap_or_else(|e| die(&e));
        }
        "mkdir" => open_rw(image).mkdir(arg(3)).unwrap_or_else(|e| die(&e)),
        "rm" => open_rw(image).remove(arg(3)).unwrap_or_else(|e| die(&e)),
        "mv" => open_rw(image).rename(arg(3), arg(4)).unwrap_or_else(|e| die(&e)),
        "torture" => torture(image, arg(3).parse().unwrap_or(1), arg(4).parse().unwrap_or(500)),
        c => die(&format!("unknown command {c}")),
    }
}
