//! Adapts on-disk filesystem drivers (FAT, exFAT, ext, ...) to the VFS `FileSystem` interface.
//! One opened volume can back several mounts (e.g. `/mnt/GHOST` and `/home/ghost` via a prefix).

use crate::task;
use super::apfs::Apfs;
use super::xfs::Xfs;
use super::btrfs::Btrfs;
use super::refs::Refs;
use super::exfat::ExFat;
use super::ext4::Ext4;
use super::fat::FatFs;
use super::hfsplus::HfsPlus;
use super::iso9660::Iso;
use super::udf::Udf;
use super::ntfs::Ntfs;
use super::{DirEntry, FileSystem, FsError, FsResult, normalize};
use crate::storage::PartIo;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

/// What GH.OS.T needs from a filesystem driver. Paths are inside the volume; times are UTC.
pub trait Fs: Send {
    fn label(&self) -> String;
    fn type_name(&self) -> &'static str;
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String>;
    fn stat(&mut self, path: &str) -> Result<DirEntry, String>;
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String>;
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String>;
    fn write(&mut self, _path: &str, _data: &[u8]) -> Result<(), String> {
        Err("read-only filesystem".into())
    }
    fn mkdir(&mut self, _path: &str) -> Result<(), String> {
        Err("read-only filesystem".into())
    }
    fn remove(&mut self, _path: &str) -> Result<(), String> {
        Err("read-only filesystem".into())
    }
    fn rename(&mut self, _from: &str, _to: &str) -> Result<(), String> {
        Err("read-only filesystem".into())
    }
    /// GH.OS.T can write this kind of filesystem.
    fn can_write(&self) -> bool {
        false
    }
    /// Why this particular volume is only read (not shut down cleanly, a feature GH.OS.T
    /// doesn't write...). None = it may be written.
    fn write_refusal(&self) -> Option<String> {
        None
    }
    /// Switch between read-only and read-write (refused volumes stay read-only).
    fn set_read_only(&mut self, _ro: bool) {}
    fn writable(&self) -> bool {
        false
    }
    /// Read part of a file: up to `buf.len()` bytes from `off` (0 at the end).
    fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let d = self.read(path)?;
        let s = (off as usize).min(d.len());
        let n = (d.len() - s).min(buf.len());
        buf[..n].copy_from_slice(&d[s..s + n]);
        Ok(n)
    }
    /// Files can be written in pieces.
    fn streams(&self) -> bool {
        false
    }
    fn create(&mut self, _path: &str, _size: u64) -> Result<u64, String> {
        Err("read-only filesystem".into())
    }
    fn write_at(&mut self, _h: u64, _off: u64, _data: &[u8]) -> Result<(), String> {
        Err("read-only filesystem".into())
    }
    fn close(&mut self, _h: u64) -> Result<(), String> {
        Err("read-only filesystem".into())
    }
    fn abort(&mut self, _h: u64) {}
    /// Change bytes inside an existing file without moving it (attached disk images).
    fn write_in_place(&mut self, _path: &str, _off: u64, _data: &[u8]) -> Result<(), String> {
        Err("read-only filesystem".into())
    }
    /// Look for problems (None = GH.OS.T has no checker for this filesystem); with `fix`,
    /// repair what can be.
    fn check(&mut self, _fix: bool) -> Option<Result<super::fat::Checked, String>> {
        None
    }
    /// Encrypted parts inside still locked (their names), like a Mac's FileVault volume.
    fn locked(&self) -> Vec<String> {
        Vec::new()
    }
    /// Unlock those with a password (None = nothing here takes one). Returns how many opened.
    fn unlock(&mut self, _secret: &str) -> Option<Result<usize, String>> {
        None
    }
    /// How far the volume can shrink: (size now, bytes used, smallest size). None = GH.OS.T
    /// can't shrink this filesystem.
    fn shrink_info(&mut self) -> Option<Result<(u64, u64, u64), String>> {
        None
    }
    /// Shrink the volume to `size` bytes (its partition is made smaller afterwards); returns the
    /// new size. `progress` hears (bytes moved, bytes to move).
    fn shrink(&mut self, _size: u64, _progress: &mut dyn FnMut(u64, u64)) -> Option<Result<u64, String>> {
        None
    }
    /// Grow the volume to `size` bytes (its partition was made bigger first).
    fn grow(&mut self, _size: u64) -> Option<Result<u64, String>> {
        None
    }
    /// Name the volume.
    fn set_label(&mut self, _label: &str) -> Option<Result<(), String>> {
        None
    }
    /// (bytes, files, online-only files) under each path, from one pass over the volume.
    fn tree_sizes(&mut self, _paths: &[String], _progress: &mut dyn FnMut(u64, u64)) -> Option<Result<Vec<(u64, u64, u64)>, String>> {
        None
    }
    /// Remove whole folders with everything in them at once (nothing in `keep` may be inside);
    /// returns (files removed, bytes freed).
    fn remove_trees(&mut self, _paths: &[String], _keep: &[String], _progress: &mut dyn FnMut(u64, u64)) -> Option<Result<(u64, u64), String>> {
        None
    }
    /// What's unlocked, as bytes a driver opened later on the same volume takes back.
    fn keys(&self) -> Vec<u8> {
        Vec::new()
    }
    fn set_keys(&mut self, _keys: &[u8]) {}
}

/// The streaming calls of a driver that has them.
macro_rules! streams {
    ($t:ty) => {
        fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
            <$t>::read_at(self, path, off, buf)
        }
        fn streams(&self) -> bool {
            true
        }
        fn create(&mut self, path: &str, size: u64) -> Result<u64, String> {
            <$t>::create(self, path, size)
        }
        fn write_at(&mut self, h: u64, off: u64, data: &[u8]) -> Result<(), String> {
            <$t>::write_at(self, h, off, data)
        }
        fn close(&mut self, h: u64) -> Result<(), String> {
            <$t>::close(self, h)
        }
        fn abort(&mut self, h: u64) {
            <$t>::abort(self, h)
        }
        fn write_in_place(&mut self, path: &str, off: u64, data: &[u8]) -> Result<(), String> {
            <$t>::write_in_place(self, path, off, data)
        }
    };
}

pub struct Driver(pub Box<dyn Fs>);

pub type Shared = Arc<Mutex<Driver>>;

/// FAT stores local time; GH.OS.T works in UTC.
fn local_to_utc(t: u64) -> u64 {
    if t == 0 { 0 } else { (t as i64 - crate::tz::display_offset() * 60).max(0) as u64 }
}

fn fat_clock() -> (u32, u32, u32, u32, u32, u32) {
    let t = crate::drivers::rtc::now(crate::tz::display_offset());
    (t.year as u32, t.month, t.day, t.hour, t.minute, t.second)
}

fn exfat_clock() -> (u64, i32) {
    (crate::drivers::rtc::epoch_now().max(0) as u64, crate::tz::display_offset() as i32)
}

fn unix_now() -> u64 {
    crate::drivers::rtc::epoch_now().max(0) as u64
}

fn name_of(path: &str) -> String {
    super::file_name(path).to_string()
}

impl Fs for FatFs<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        match self.kind {
            super::fat::Kind::Fat12 => "FAT12",
            super::fat::Kind::Fat16 => "FAT16",
            super::fat::Kind::Fat32 => "FAT32",
        }
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(FatFs::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size as u64, modified: local_to_utc(e.mtime) }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = FatFs::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size as u64, modified: local_to_utc(e.mtime) })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        FatFs::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        FatFs::read_head(self, path, max)
    }
    fn write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        FatFs::write(self, path, data)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        FatFs::mkdir(self, path)
    }
    fn remove(&mut self, path: &str) -> Result<(), String> {
        FatFs::remove(self, path)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        FatFs::rename(self, from, to)
    }
    streams!(FatFs<PartIo>);
    fn can_write(&self) -> bool {
        true
    }
    fn set_read_only(&mut self, ro: bool) {
        self.read_only = ro;
    }
    fn writable(&self) -> bool {
        !self.read_only
    }
    fn shrink_info(&mut self) -> Option<Result<(u64, u64, u64), String>> {
        Some(FatFs::shrink_info(self))
    }
    fn shrink(&mut self, size: u64, progress: &mut dyn FnMut(u64, u64)) -> Option<Result<u64, String>> {
        Some(FatFs::shrink(self, size, progress))
    }
}

impl Fs for ExFat<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        "exFAT"
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(ExFat::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = ExFat::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        ExFat::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        ExFat::read_head(self, path, max)
    }
    fn write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        ExFat::write(self, path, data)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        ExFat::mkdir(self, path)
    }
    fn remove(&mut self, path: &str) -> Result<(), String> {
        ExFat::remove(self, path)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        ExFat::rename(self, from, to)
    }
    streams!(ExFat<PartIo>);
    fn can_write(&self) -> bool {
        true
    }
    fn write_refusal(&self) -> Option<String> {
        ExFat::write_refusal(self).map(|s| s.to_string())
    }
    fn set_read_only(&mut self, ro: bool) {
        ExFat::set_read_only(self, ro);
    }
    fn writable(&self) -> bool {
        !self.read_only
    }
    fn check(&mut self, fix: bool) -> Option<Result<super::fat::Checked, String>> {
        Some(ExFat::check(self, fix))
    }
    fn shrink_info(&mut self) -> Option<Result<(u64, u64, u64), String>> {
        Some(ExFat::shrink_info(self))
    }
    fn shrink(&mut self, size: u64, progress: &mut dyn FnMut(u64, u64)) -> Option<Result<u64, String>> {
        Some(ExFat::shrink(self, size, progress))
    }
}

impl Fs for Ext4<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        self.version
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(Ext4::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = Ext4::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        Ext4::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        Ext4::read_head(self, path, max)
    }
    fn write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        Ext4::write(self, path, data)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        Ext4::mkdir(self, path)
    }
    fn remove(&mut self, path: &str) -> Result<(), String> {
        Ext4::remove(self, path)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        Ext4::rename(self, from, to)
    }
    streams!(Ext4<PartIo>);
    fn can_write(&self) -> bool {
        true
    }
    fn write_refusal(&self) -> Option<String> {
        Ext4::write_refusal(self).map(|s| s.to_string())
    }
    fn set_read_only(&mut self, ro: bool) {
        Ext4::set_read_only(self, ro);
    }
    fn writable(&self) -> bool {
        !self.read_only
    }
    fn check(&mut self, fix: bool) -> Option<Result<super::fat::Checked, String>> {
        Some(Ext4::check(self, fix))
    }
}

impl Fs for Ntfs<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        "NTFS"
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(Ntfs::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = Ntfs::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        Ntfs::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        Ntfs::read_head(self, path, max)
    }
    fn write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        Ntfs::write(self, path, data)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        Ntfs::mkdir(self, path)
    }
    fn remove(&mut self, path: &str) -> Result<(), String> {
        Ntfs::remove(self, path)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        Ntfs::rename(self, from, to)
    }
    streams!(Ntfs<PartIo>);
    fn can_write(&self) -> bool {
        true
    }
    fn write_refusal(&self) -> Option<String> {
        Ntfs::write_refusal(self).map(|s| s.to_string())
    }
    fn set_read_only(&mut self, ro: bool) {
        Ntfs::set_read_only(self, ro);
    }
    fn writable(&self) -> bool {
        !self.read_only
    }
    fn check(&mut self, fix: bool) -> Option<Result<super::fat::Checked, String>> {
        if fix {
            return Some(Err("GH.OS.T checks NTFS drives but doesn't repair them yet; Windows can (chkdsk).".into()));
        }
        Some(Ok(super::fat::Checked { problems: Ntfs::check(self), fixed: alloc::vec::Vec::new() }))
    }
    fn shrink_info(&mut self) -> Option<Result<(u64, u64, u64), String>> {
        Some(Ntfs::shrink_info(self).map(|i| (i.size, i.used, i.min)))
    }
    fn shrink(&mut self, size: u64, progress: &mut dyn FnMut(u64, u64)) -> Option<Result<u64, String>> {
        Some(Ntfs::shrink(self, size, progress))
    }
    fn grow(&mut self, size: u64) -> Option<Result<u64, String>> {
        Some(Ntfs::grow(self, size))
    }
    fn set_label(&mut self, label: &str) -> Option<Result<(), String>> {
        Some(Ntfs::set_label(self, label))
    }
    fn tree_sizes(&mut self, paths: &[String], progress: &mut dyn FnMut(u64, u64)) -> Option<Result<Vec<(u64, u64, u64)>, String>> {
        Some(Ntfs::tree_sizes(self, paths, progress))
    }
    fn remove_trees(&mut self, paths: &[String], keep: &[String], progress: &mut dyn FnMut(u64, u64)) -> Option<Result<(u64, u64), String>> {
        Some(Ntfs::remove_trees(self, paths, keep, progress))
    }
}

impl Fs for HfsPlus<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        if self.hfsx { "HFSX" } else { "HFS+" }
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(HfsPlus::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = HfsPlus::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        HfsPlus::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        HfsPlus::read_head(self, path, max)
    }
    fn write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        HfsPlus::write(self, path, data)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        HfsPlus::mkdir(self, path)
    }
    fn remove(&mut self, path: &str) -> Result<(), String> {
        HfsPlus::remove(self, path)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        HfsPlus::rename(self, from, to)
    }
    streams!(HfsPlus<PartIo>);
    fn can_write(&self) -> bool {
        true
    }
    fn write_refusal(&self) -> Option<String> {
        HfsPlus::write_refusal(self).map(|s| s.to_string())
    }
    fn set_read_only(&mut self, ro: bool) {
        HfsPlus::set_read_only(self, ro);
    }
    fn writable(&self) -> bool {
        !self.read_only
    }
}

impl Fs for Apfs<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        "APFS"
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(Apfs::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = Apfs::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        Apfs::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        Apfs::read_head(self, path, max)
    }
    fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        Apfs::read_at(self, path, off, buf)
    }
    fn locked(&self) -> Vec<String> {
        Apfs::locked(self)
    }
    fn unlock(&mut self, secret: &str) -> Option<Result<usize, String>> {
        Some(Apfs::unlock(self, secret))
    }
    fn keys(&self) -> Vec<u8> {
        Apfs::keys(self)
    }
    fn set_keys(&mut self, keys: &[u8]) {
        Apfs::set_keys(self, keys)
    }
}

impl Fs for Xfs<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        "XFS"
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(Xfs::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = Xfs::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        Xfs::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        Xfs::read_head(self, path, max)
    }
    fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        Xfs::read_at(self, path, off, buf)
    }
}

impl Fs for Btrfs<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        "btrfs"
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(Btrfs::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = Btrfs::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        Btrfs::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        Btrfs::read_head(self, path, max)
    }
    fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        Btrfs::read_at(self, path, off, buf)
    }
}

impl Fs for Refs<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        match self.version {
            (3, 4) => "ReFS 3.4",
            (3, 7) => "ReFS 3.7",
            (3, 9) => "ReFS 3.9",
            (3, 10) => "ReFS 3.10",
            (3, 14) => "ReFS 3.14",
            _ => "ReFS",
        }
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(Refs::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = Refs::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        Refs::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        Refs::read_head(self, path, max)
    }
    fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        Refs::read_at(self, path, off, buf)
    }
}

impl Fs for Iso<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        self.flavor
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(Iso::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = Iso::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        Iso::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        Iso::read_head(self, path, max)
    }
    fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        Iso::read_at(self, path, off, buf)
    }
}

impl Fs for Udf<PartIo> {
    fn label(&self) -> String {
        self.label.clone()
    }
    fn type_name(&self) -> &'static str {
        match self.version.as_str() {
            "UDF 1.02" => "UDF 1.02",
            "UDF 1.50" => "UDF 1.50",
            "UDF 2.00" => "UDF 2.00",
            "UDF 2.01" => "UDF 2.01",
            "UDF 2.50" => "UDF 2.50",
            "UDF 2.60" => "UDF 2.60",
            _ => "UDF",
        }
    }
    fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        Ok(Udf::list(self, path)?.into_iter().map(|e| DirEntry { name: e.name, is_dir: e.is_dir, size: e.size, modified: e.mtime }).collect())
    }
    fn stat(&mut self, path: &str) -> Result<DirEntry, String> {
        let e = Udf::stat(self, path)?;
        Ok(DirEntry { name: name_of(path), is_dir: e.is_dir, size: e.size, modified: e.mtime })
    }
    fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        Udf::read(self, path)
    }
    fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        Udf::read_head(self, path, max)
    }
    fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        Udf::read_at(self, path, off, buf)
    }
}

impl Driver {
    /// Try each filesystem driver on the partition.
    pub fn open(io: impl Fn() -> PartIo, read_only: bool) -> Result<Driver, String> {
        let mut d: Box<dyn Fs> = if let Ok(e) = Ext4::open(io(), unix_now) {
            Box::new(e)
        } else if let Ok(x) = ExFat::open(io(), exfat_clock) {
            Box::new(x)
        } else if let Ok(x) = Ntfs::open(io(), unix_now) {
            Box::new(x)
        } else if let Ok(x) = HfsPlus::open(io(), unix_now) {
            Box::new(x)
        } else if let Ok(x) = Apfs::open(io()) {
            Box::new(x)
        } else if let Ok(x) = Xfs::open(io()) {
            Box::new(x)
        } else if let Ok(x) = Btrfs::open(io()) {
            Box::new(x)
        } else if let Ok(x) = Refs::open(io()) {
            Box::new(x)
        } else if let Ok(x) = Udf::open(io()) {
            // before ISO 9660: discs with both (Windows' ISOs) keep only a note in that part
            Box::new(x)
        } else if let Ok(x) = Iso::open(io()) {
            Box::new(x)
        } else {
            Box::new(FatFs::open(io(), read_only, fat_clock).map_err(|_| "no supported filesystem".to_string())?)
        };
        d.set_read_only(read_only);
        Ok(Driver(d))
    }

    pub fn label(&self) -> String {
        self.0.label()
    }
    pub fn type_name(&self) -> &'static str {
        self.0.type_name()
    }
    /// The driver writes this kind of volume and this volume is safe to write.
    pub fn can_write(&self) -> bool {
        self.0.can_write() && self.0.write_refusal().is_none()
    }
    pub fn write_refusal(&self) -> Option<String> {
        if self.0.can_write() { self.0.write_refusal() } else { None }
    }
    pub fn writable(&self) -> bool {
        self.0.writable()
    }
    pub fn set_read_only(&mut self, ro: bool) {
        self.0.set_read_only(ro)
    }
    pub fn fs(&mut self) -> &mut dyn Fs {
        self.0.as_mut()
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

/// A mount of (part of) a disk volume. A background task may hold the driver while it lets the
/// desktop run (removing Windows from the drive GH.OS.T's home is on), hence task::lock.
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
        !task::lock(&self.fs).writable()
    }
    fn backing(&self) -> usize {
        Arc::as_ptr(&self.fs) as usize
    }
    fn list(&self, path: &str) -> FsResult<Vec<DirEntry>> {
        let p = self.p(path);
        task::lock(&self.fs).fs().list(&p).map_err(err)
    }
    fn stat(&self, path: &str) -> FsResult<DirEntry> {
        let p = self.p(path);
        task::lock(&self.fs).fs().stat(&p).map_err(err)
    }
    fn read(&self, path: &str) -> FsResult<Vec<u8>> {
        let p = self.p(path);
        task::lock(&self.fs).fs().read(&p).map_err(err)
    }
    fn read_head(&self, path: &str, max: usize) -> FsResult<Vec<u8>> {
        let p = self.p(path);
        task::lock(&self.fs).fs().read_head(&p, max).map_err(err)
    }
    fn write(&mut self, path: &str, data: &[u8]) -> FsResult<()> {
        let p = self.p(path);
        task::lock(&self.fs).fs().write(&p, data).map_err(err)
    }
    fn mkdir(&mut self, path: &str) -> FsResult<()> {
        let p = self.p(path);
        task::lock(&self.fs).fs().mkdir(&p).map_err(err)
    }
    fn remove(&mut self, path: &str) -> FsResult<()> {
        let p = self.p(path);
        task::lock(&self.fs).fs().remove(&p).map_err(err)
    }
    fn rename(&mut self, from: &str, to: &str) -> FsResult<()> {
        let (a, b) = (self.p(from), self.p(to));
        task::lock(&self.fs).fs().rename(&a, &b).map_err(err)
    }
    fn read_at(&self, path: &str, off: u64, buf: &mut [u8]) -> FsResult<usize> {
        let p = self.p(path);
        task::lock(&self.fs).fs().read_at(&p, off, buf).map_err(err)
    }
    fn streams(&self) -> bool {
        task::lock(&self.fs).fs().streams()
    }
    fn create(&mut self, path: &str, size: u64) -> FsResult<u64> {
        let p = self.p(path);
        task::lock(&self.fs).fs().create(&p, size).map_err(err)
    }
    fn write_at(&mut self, h: u64, off: u64, data: &[u8]) -> FsResult<()> {
        task::lock(&self.fs).fs().write_at(h, off, data).map_err(err)
    }
    fn close(&mut self, h: u64) -> FsResult<()> {
        task::lock(&self.fs).fs().close(h).map_err(err)
    }
    fn abort(&mut self, h: u64) {
        task::lock(&self.fs).fs().abort(h)
    }
    fn shared(&self) -> Option<(Shared, String)> {
        Some((self.fs.clone(), self.prefix.clone()))
    }
}
