//! Adapts on-disk filesystem drivers (FAT, exFAT, ext) to the VFS `FileSystem` interface.
//! One opened volume can back several mounts (e.g. `/mnt/GHOST` and `/home/ghost` via a prefix).

use super::exfat::ExFat;
use super::ext4::Ext4;
use super::fat::FatFs;
use super::{DirEntry, FileSystem, FsError, FsResult, normalize};
use crate::storage::PartIo;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

pub enum Driver {
    Fat(FatFs<PartIo>),
    ExFat(ExFat<PartIo>),
    Ext(Ext4<PartIo>),
}

pub type Shared = Arc<Mutex<Driver>>;

/// FAT and exFAT store local time; GH.OS.T works in UTC.
fn local_to_utc(t: u64) -> u64 {
    if t == 0 { 0 } else { (t as i64 - crate::tz::display_offset() * 60).max(0) as u64 }
}

fn fat_clock() -> (u32, u32, u32, u32, u32, u32) {
    let t = crate::drivers::rtc::now(crate::tz::display_offset());
    (t.year as u32, t.month, t.day, t.hour, t.minute, t.second)
}

impl Driver {
    /// Try each filesystem driver on the partition.
    pub fn open(io: impl Fn() -> PartIo, read_only: bool) -> Result<Driver, String> {
        if let Ok(e) = Ext4::open(io()) {
            return Ok(Driver::Ext(e));
        }
        if let Ok(x) = ExFat::open(io()) {
            return Ok(Driver::ExFat(x));
        }
        FatFs::open(io(), read_only, fat_clock).map(Driver::Fat).map_err(|_| "no supported filesystem".to_string())
    }

    pub fn label(&self) -> String {
        match self {
            Driver::Fat(f) => f.label.clone(),
            Driver::ExFat(x) => x.label.clone(),
            Driver::Ext(e) => e.label.clone(),
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Driver::Fat(f) => match f.kind {
                super::fat::Kind::Fat12 => "FAT12",
                super::fat::Kind::Fat16 => "FAT16",
                super::fat::Kind::Fat32 => "FAT32",
            },
            Driver::ExFat(_) => "exFAT",
            Driver::Ext(e) => e.version,
        }
    }

    /// Filesystems whose write support is implemented and tested.
    pub fn can_write(&self) -> bool {
        matches!(self, Driver::Fat(_))
    }

    pub fn writable(&self) -> bool {
        matches!(self, Driver::Fat(f) if !f.read_only)
    }
}

fn err(e: String) -> FsError {
    match e.as_str() {
        "not found" => FsError::NotFound,
        "not a directory" => FsError::NotADirectory,
        "is a directory" => FsError::IsADirectory,
        "already exists" => FsError::Exists,
        "read-only filesystem" => FsError::ReadOnly,
        "directory not empty" => FsError::NotEmpty,
        _ => FsError::Io(e),
    }
}

/// A mount of (part of) a disk volume.
pub struct DiskMount {
    pub fs: Shared,
    /// Path inside the volume that appears as the mount root ("" = whole volume).
    pub prefix: String,
    pub type_name: &'static str,
}

impl DiskMount {
    fn p(&self, path: &str) -> String {
        normalize(&alloc::format!("{}/{}", self.prefix, path))
    }
}

impl FileSystem for DiskMount {
    fn fs_type(&self) -> &str {
        self.type_name
    }
    fn read_only(&self) -> bool {
        !self.fs.lock().writable()
    }
    fn backing(&self) -> usize {
        Arc::as_ptr(&self.fs) as usize
    }
    fn list(&self, path: &str) -> FsResult<Vec<DirEntry>> {
        let p = self.p(path);
        let mut d = self.fs.lock();
        let out: Vec<DirEntry> = match &mut *d {
            Driver::Fat(f) => f.list(&p).map_err(err)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size as u64, modified: local_to_utc(e.mtime) }).collect(),
            Driver::ExFat(x) => x.list(&p).map_err(err)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: local_to_utc(e.mtime) }).collect(),
            Driver::Ext(x) => x.list(&p).map_err(err)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect(),
        };
        Ok(out)
    }
    fn stat(&self, path: &str) -> FsResult<DirEntry> {
        let p = self.p(path);
        let name = super::file_name(&p).to_string();
        let mut d = self.fs.lock();
        let (is_dir, size, modified) = match &mut *d {
            Driver::Fat(f) => f.stat(&p).map(|e| (e.is_dir, e.size as u64, local_to_utc(e.mtime))),
            Driver::ExFat(x) => x.stat(&p).map(|e| (e.is_dir, e.size, local_to_utc(e.mtime))),
            Driver::Ext(x) => x.stat(&p).map(|e| (e.is_dir, e.size, e.mtime)),
        }
        .map_err(err)?;
        Ok(DirEntry { name, is_dir, size, modified })
    }
    fn read(&self, path: &str) -> FsResult<Vec<u8>> {
        let p = self.p(path);
        match &mut *self.fs.lock() {
            Driver::Fat(f) => f.read(&p),
            Driver::ExFat(x) => x.read(&p),
            Driver::Ext(x) => x.read(&p),
        }
        .map_err(err)
    }
    fn read_head(&self, path: &str, max: usize) -> FsResult<Vec<u8>> {
        let p = self.p(path);
        match &mut *self.fs.lock() {
            Driver::Fat(f) => f.read_head(&p, max),
            Driver::ExFat(x) => x.read_head(&p, max),
            Driver::Ext(x) => x.read_head(&p, max),
        }
        .map_err(err)
    }
    fn write(&mut self, path: &str, data: &[u8]) -> FsResult<()> {
        let p = self.p(path);
        match &mut *self.fs.lock() {
            Driver::Fat(f) => f.write(&p, data).map_err(err),
            _ => Err(FsError::ReadOnly),
        }
    }
    fn mkdir(&mut self, path: &str) -> FsResult<()> {
        let p = self.p(path);
        match &mut *self.fs.lock() {
            Driver::Fat(f) => f.mkdir(&p).map_err(err),
            _ => Err(FsError::ReadOnly),
        }
    }
    fn remove(&mut self, path: &str) -> FsResult<()> {
        let p = self.p(path);
        match &mut *self.fs.lock() {
            Driver::Fat(f) => f.remove(&p).map_err(err),
            _ => Err(FsError::ReadOnly),
        }
    }
    fn rename(&mut self, from: &str, to: &str) -> FsResult<()> {
        let (a, b) = (self.p(from), self.p(to));
        match &mut *self.fs.lock() {
            Driver::Fat(f) => f.rename(&a, &b).map_err(err),
            _ => Err(FsError::ReadOnly),
        }
    }
}
