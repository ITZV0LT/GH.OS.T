//! Virtual filesystem: a mount table that routes paths to filesystem drivers.
//!
//! `/` is a RAM filesystem. Disk filesystems (FAT, exFAT, ext4, NTFS, ...) implement
//! [`FileSystem`] and get mounted under `/mnt/<volume>`.

pub mod apfs;
pub mod bitlocker;
pub mod btrfs;
pub mod decmpfs;
pub mod diskfs;
pub mod exfat;
pub mod ext4;
pub mod fat;
pub mod hfsplus;
pub mod hfsuni;
pub mod iso9660;
pub mod luks;
pub mod lzfse;
pub mod lvm;
pub mod magic;
pub mod ntfs;
pub mod media;
pub mod ramfs;
pub mod refs;
pub mod udf;
pub mod xfs;

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // ReadOnly/Blocked are returned by disk filesystems (Phase 3)
pub enum FsError {
    NotFound,
    NotADirectory,
    IsADirectory,
    Exists,
    ReadOnly,
    NotEmpty,
    Invalid,
    Blocked(String),
    Io(String),
}

impl FsError {
    pub fn msg(&self) -> String {
        match self {
            FsError::NotFound => "not found".into(),
            FsError::NotADirectory => "not a directory".into(),
            FsError::IsADirectory => "is a directory".into(),
            FsError::Exists => "already exists".into(),
            FsError::ReadOnly => "read-only filesystem".into(),
            FsError::NotEmpty => "directory not empty".into(),
            FsError::Invalid => "invalid path".into(),
            FsError::Blocked(why) => alloc::format!("blocked by Watchdog: {why}"),
            FsError::Io(e) => e.clone(),
        }
    }
}

pub type FsResult<T> = Result<T, FsError>;

#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Seconds since 1970 in the hardware clock's time zone (0 = unknown).
    pub modified: u64,
}

pub trait FileSystem: Send {
    fn fs_type(&self) -> &str;
    fn read_only(&self) -> bool;
    fn list(&self, path: &str) -> FsResult<Vec<DirEntry>>;
    fn stat(&self, path: &str) -> FsResult<DirEntry>;
    fn read(&self, path: &str) -> FsResult<Vec<u8>>;
    /// The first `max` bytes of a file (enough to identify its type without reading it all).
    fn read_head(&self, path: &str, max: usize) -> FsResult<Vec<u8>> {
        let mut d = self.read(path)?;
        d.truncate(max);
        Ok(d)
    }
    fn write(&mut self, path: &str, data: &[u8]) -> FsResult<()>;
    fn mkdir(&mut self, path: &str) -> FsResult<()>;
    fn remove(&mut self, path: &str) -> FsResult<()>;
    fn rename(&mut self, from: &str, to: &str) -> FsResult<()>;
    /// Identity of the shared volume behind this mount (for unmounting all its mounts).
    fn backing(&self) -> usize {
        0
    }
    /// Read part of a file: up to `buf.len()` bytes from `off` (0 at the end).
    fn read_at(&self, path: &str, off: u64, buf: &mut [u8]) -> FsResult<usize> {
        let d = self.read(path)?;
        let s = (off as usize).min(d.len());
        let n = (d.len() - s).min(buf.len());
        buf[..n].copy_from_slice(&d[s..s + n]);
        Ok(n)
    }
    /// Files can be written in pieces (`create` / `write_at` / `close`); otherwise the VFS
    /// gathers the pieces and writes the file whole.
    fn streams(&self) -> bool {
        false
    }
    fn create(&mut self, _path: &str, _size: u64) -> FsResult<u64> {
        Err(FsError::Invalid)
    }
    fn write_at(&mut self, _h: u64, _off: u64, _data: &[u8]) -> FsResult<()> {
        Err(FsError::Invalid)
    }
    fn close(&mut self, _h: u64) -> FsResult<()> {
        Err(FsError::Invalid)
    }
    fn abort(&mut self, _h: u64) {}
    /// The disk volume behind this mount and the folder of it the mount shows (None for the
    /// RAM filesystem).
    fn shared(&self) -> Option<(diskfs::Shared, String)> {
        None
    }
}

/// A file being written in pieces.
enum Writer {
    /// The filesystem takes the pieces itself: (mount point, its handle).
    Native(String, u64),
    /// Gathered here and written whole at the end: (path, contents).
    Buffered(String, Vec<u8>),
}

/// Files up to this size are copied in one piece; bigger ones stream.
pub const STREAM_ABOVE: u64 = 8 << 20;
/// How much a streaming copy moves per step.
pub const CHUNK: usize = 1 << 20;

pub struct Mount {
    pub point: String,
    pub label: String,
    pub fs: Box<dyn FileSystem>,
}

impl Mount {
    pub fn fs_ptr_eq(&self, s: &diskfs::Shared) -> bool {
        self.fs.backing() == alloc::sync::Arc::as_ptr(s) as usize
    }
}

pub struct Vfs {
    pub mounts: Vec<Mount>,
    /// Incremented on every modification so views know to refresh.
    pub version: u64,
    writers: alloc::collections::BTreeMap<u64, Writer>,
    next_writer: u64,
}

/// Normalize a path: absolute, no "." / ".." / duplicate slashes, no trailing slash.
pub fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    let mut s = String::from("/");
    s.push_str(&parts.join("/"));
    s
}

pub fn join(dir: &str, name: &str) -> String {
    if name.starts_with('/') {
        return normalize(name);
    }
    normalize(&alloc::format!("{dir}/{name}"))
}

pub fn parent(path: &str) -> String {
    let p = normalize(path);
    match p.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => p[..i].to_string(),
    }
}

pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn extension(name: &str) -> Option<String> {
    let n = file_name(name);
    let i = n.rfind('.')?;
    if i == 0 {
        return None;
    }
    Some(n[i + 1..].to_ascii_lowercase())
}

impl Vfs {
    pub fn new() -> Self {
        let mut v = Vfs { mounts: Vec::new(), version: 0, writers: alloc::collections::BTreeMap::new(), next_writer: 1 };
        v.mounts.push(Mount { point: "/".into(), label: "System".into(), fs: Box::new(ramfs::RamFs::new()) });
        v
    }

    /// Find the mount for `path`; returns (mount index, path relative to the mount).
    fn route(&self, path: &str) -> (usize, String) {
        let p = normalize(path);
        let mut best = 0;
        let mut best_len = 0;
        for (i, m) in self.mounts.iter().enumerate() {
            let mp = &m.point;
            let hit = mp == "/" || p == *mp || p.starts_with(&alloc::format!("{mp}/"));
            if hit && mp.len() >= best_len {
                best = i;
                best_len = mp.len();
            }
        }
        let mp = &self.mounts[best].point;
        let rel = if mp == "/" { p.clone() } else { normalize(&p[mp.len()..]) };
        (best, rel)
    }

    pub fn list(&self, path: &str) -> FsResult<Vec<DirEntry>> {
        let (i, rel) = self.route(path);
        let mut v = self.mounts[i].fs.list(&rel)?;
        // Show mount points that live directly inside this directory.
        let dir = normalize(path);
        for m in &self.mounts {
            if m.point != "/" && parent(&m.point) == dir && !v.iter().any(|e| e.name == file_name(&m.point)) {
                v.push(DirEntry { name: file_name(&m.point).into(), is_dir: true, size: 0, modified: 0 });
            }
        }
        v.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        Ok(v)
    }

    pub fn stat(&self, path: &str) -> FsResult<DirEntry> {
        let (i, rel) = self.route(path);
        self.mounts[i].fs.stat(&rel)
    }

    pub fn exists(&self, path: &str) -> bool {
        self.stat(path).is_ok()
    }

    pub fn is_dir(&self, path: &str) -> bool {
        self.stat(path).map(|e| e.is_dir).unwrap_or(false)
    }

    pub fn read(&self, path: &str) -> FsResult<Vec<u8>> {
        let (i, rel) = self.route(path);
        self.mounts[i].fs.read(&rel)
    }

    /// The first `max` bytes of a file (all of it if it is smaller).
    pub fn read_head(&self, path: &str, max: usize) -> FsResult<Vec<u8>> {
        let (i, rel) = self.route(path);
        self.mounts[i].fs.read_head(&rel, max)
    }

    /// Read part of a file: up to `buf.len()` bytes from `off` (0 at the end).
    pub fn read_at(&self, path: &str, off: u64, buf: &mut [u8]) -> FsResult<usize> {
        let (i, rel) = self.route(path);
        self.mounts[i].fs.read_at(&rel, off, buf)
    }

    /// Start writing a file of `size` bytes in pieces. Nothing changes until `close`.
    pub fn create(&mut self, path: &str, size: u64) -> FsResult<u64> {
        let (i, rel) = self.route(path);
        let w = if self.mounts[i].fs.streams() {
            let h = self.mounts[i].fs.create(&rel, size)?;
            Writer::Native(self.mounts[i].point.clone(), h)
        } else {
            if self.mounts[i].fs.read_only() {
                return Err(FsError::ReadOnly);
            }
            if size > 1 << 31 {
                return Err(FsError::Io("file too large for this filesystem".into()));
            }
            Writer::Buffered(normalize(path), alloc::vec![0u8; size as usize])
        };
        let h = self.next_writer;
        self.next_writer += 1;
        self.writers.insert(h, w);
        Ok(h)
    }

    fn mount_of(&mut self, point: &str) -> FsResult<&mut Mount> {
        self.mounts.iter_mut().find(|m| m.point == point).ok_or_else(|| FsError::Io("the drive was removed".into()))
    }

    pub fn write_at(&mut self, h: u64, off: u64, data: &[u8]) -> FsResult<()> {
        match self.writers.get_mut(&h) {
            Some(Writer::Buffered(_, buf)) => {
                let end = off as usize + data.len();
                if end > buf.len() {
                    return Err(FsError::Invalid);
                }
                buf[off as usize..end].copy_from_slice(data);
                Ok(())
            }
            Some(Writer::Native(point, fh)) => {
                let (point, fh) = (point.clone(), *fh);
                self.mount_of(&point)?.fs.write_at(fh, off, data)
            }
            None => Err(FsError::Invalid),
        }
    }

    pub fn close(&mut self, h: u64) -> FsResult<()> {
        self.version += 1;
        match self.writers.remove(&h) {
            Some(Writer::Buffered(path, buf)) => self.write(&path, &buf),
            Some(Writer::Native(point, fh)) => self.mount_of(&point)?.fs.close(fh),
            None => Err(FsError::Invalid),
        }
    }

    pub fn abort(&mut self, h: u64) {
        if let Some(Writer::Native(point, fh)) = self.writers.remove(&h) {
            if let Ok(m) = self.mount_of(&point) {
                m.fs.abort(fh);
            }
        }
    }

    /// Copy one file, streaming it in chunks when it is big.
    pub fn copy_file(&mut self, from: &str, to: &str) -> FsResult<()> {
        let size = self.stat(from)?.size;
        if size <= STREAM_ABOVE {
            let data = self.read(from)?;
            return self.write(to, &data);
        }
        let h = self.create(to, size)?;
        let mut buf = alloc::vec![0u8; CHUNK];
        let mut off = 0u64;
        while off < size {
            let r = self.read_at(from, off, &mut buf).and_then(|n| {
                if n == 0 {
                    return Err(FsError::Io("the file got shorter while copying".into()));
                }
                self.write_at(h, off, &buf[..n]).map(|_| n)
            });
            match r {
                Ok(n) => off += n as u64,
                Err(e) => {
                    self.abort(h);
                    return Err(e);
                }
            }
        }
        self.close(h)
    }

    pub fn read_string(&self, path: &str) -> FsResult<String> {
        self.read(path).map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    pub fn write(&mut self, path: &str, data: &[u8]) -> FsResult<()> {
        self.version += 1;
        let (i, rel) = self.route(path);
        self.mounts[i].fs.write(&rel, data)
    }

    pub fn mkdir(&mut self, path: &str) -> FsResult<()> {
        self.version += 1;
        let (i, rel) = self.route(path);
        self.mounts[i].fs.mkdir(&rel)
    }

    pub fn mkdir_all(&mut self, path: &str) {
        let p = normalize(path);
        let mut cur = String::new();
        for part in p.split('/').filter(|s| !s.is_empty()) {
            cur.push('/');
            cur.push_str(part);
            if !self.exists(&cur) {
                let _ = self.mkdir(&cur);
            }
        }
    }

    pub fn remove(&mut self, path: &str) -> FsResult<()> {
        self.version += 1;
        let (i, rel) = self.route(path);
        if rel == "/" {
            return Err(FsError::Invalid);
        }
        self.mounts[i].fs.remove(&rel)
    }

    pub fn rename(&mut self, from: &str, to: &str) -> FsResult<()> {
        self.version += 1;
        let (i, a) = self.route(from);
        let (j, b) = self.route(to);
        if i != j {
            // Cross-filesystem move: copy then delete.
            self.copy(from, to)?;
            return self.remove_all(from);
        }
        self.mounts[i].fs.rename(&a, &b)
    }

    pub fn copy(&mut self, from: &str, to: &str) -> FsResult<()> {
        if self.is_dir(from) {
            self.mkdir_all(to);
            for e in self.list(from)? {
                self.copy(&join(from, &e.name), &join(to, &e.name))?;
            }
            return Ok(());
        }
        self.copy_file(from, to)
    }

    pub fn remove_all(&mut self, path: &str) -> FsResult<()> {
        if self.is_dir(path) {
            for e in self.list(path)? {
                self.remove_all(&join(path, &e.name))?;
            }
        }
        self.remove(path)
    }

    /// Info about the filesystem that holds `path`: (type, read_only, mount point).
    pub fn fs_info(&self, path: &str) -> (String, bool, String) {
        let (i, _) = self.route(path);
        let m = &self.mounts[i];
        (m.fs.fs_type().to_string(), m.fs.read_only(), m.point.clone())
    }
}

/// Format a byte count using the unit style chosen in Settings.
pub fn human_size(n: u64) -> String {
    let (base, units): (f64, [&str; 6]) = if crate::settings::get("size_units") == 1 {
        (1000.0, ["B", "KB", "MB", "GB", "TB", "PB"])
    } else {
        (1024.0, ["B", "KiB", "MiB", "GiB", "TiB", "PiB"])
    };
    const U: usize = 6;
    let mut v = n as f64;
    let mut u = 0;
    while v >= base && u < U - 1 {
        v /= base;
        u += 1;
    }
    if u == 0 { alloc::format!("{n} B") } else { alloc::format!("{:.1} {}", v, units[u]) }
}
