//! Block storage: the device interface drivers implement, the disk registry, and byte-level
//! partition access with a sector cache.

pub mod image;
pub mod lvm;
pub mod unlock;
pub mod parted;
pub mod volumes;

use crate::fs::fat::ByteIo;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use spin::Mutex;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bus {
    Sata,
    Nvme,
    Usb,
    Virtio,
    /// SD card or eMMC.
    Sd,
    /// A disk image file attached as a drive.
    Image,
    /// The plain volume inside an unlocked BitLocker or LUKS volume.
    Unlocked,
    /// An LVM logical volume.
    Lvm,
}

impl Bus {
    pub fn name(self) -> &'static str {
        match self {
            Bus::Sata => "SATA",
            Bus::Nvme => "NVMe",
            Bus::Usb => "USB",
            Bus::Virtio => "Virtio",
            Bus::Sd => "SD",
            Bus::Image => "Disk image",
            Bus::Unlocked => "Unlocked volume",
            Bus::Lvm => "LVM logical volume",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DiskInfo {
    pub model: String,
    pub serial: String,
    pub sectors: u64,
    pub sector_size: u32,
    pub bus: Bus,
    pub removable: bool,
    /// The medium refuses writes (an SD card with its lock switch on, a locked stick).
    pub write_protected: bool,
    /// Id of the driver that owns the disk.
    pub driver: &'static str,
}

impl DiskInfo {
    pub fn bytes(&self) -> u64 {
        self.sectors * self.sector_size as u64
    }
}

/// Implemented by disk drivers. `buf` length is `count * sector_size`.
pub trait BlockDevice: Send {
    fn info(&self) -> DiskInfo;
    fn read(&mut self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), String>;
    fn write(&mut self, lba: u64, count: u32, buf: &[u8]) -> Result<(), String>;
    fn flush(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// Largest number of sectors per request.
    fn max_sectors(&self) -> u32 {
        128
    }
}

const PAGE: u64 = 4096;
const CACHE_PAGES: usize = 4096; // 16 MiB per disk

/// A disk plus its page cache (write-through, so unplugging never loses acknowledged writes).
pub struct DiskHandle {
    dev: Box<dyn BlockDevice>,
    pub info: DiskInfo,
    cache: BTreeMap<u64, Vec<u8>>,
    order: VecDeque<u64>,
    dirty: alloc::collections::BTreeSet<u64>,
    pub reads: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub writes: u64,
}

pub type Disk = Arc<Mutex<DiskHandle>>;

impl DiskHandle {
    fn raw_read(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        let ss = self.info.sector_size as u64;
        let first = off / ss;
        let last = (off + buf.len() as u64).div_ceil(ss);
        let max = self.dev.max_sectors() as u64;
        let mut lba = first;
        let mut tmp = Vec::new();
        while lba < last {
            let n = (last - lba).min(max);
            tmp.resize((n * ss) as usize, 0);
            self.dev.read(lba, n as u32, &mut tmp)?;
            self.reads += 1;
            crate::perf::on_disk((n * ss) as usize);
            self.bytes_read += n * ss;
            // copy the overlap of [lba, lba+n) with the requested range
            let chunk_start = lba * ss;
            let a = off.max(chunk_start);
            let b = (off + buf.len() as u64).min(chunk_start + n * ss);
            buf[(a - off) as usize..(b - off) as usize].copy_from_slice(&tmp[(a - chunk_start) as usize..(b - chunk_start) as usize]);
            lba += n;
        }
        Ok(())
    }

    fn raw_write(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        let ss = self.info.sector_size as u64;
        let first = off / ss;
        let last = (off + data.len() as u64).div_ceil(ss);
        let mut buf = vec![0u8; ((last - first) * ss) as usize];
        // Read-modify-write partial sectors at the edges.
        if off % ss != 0 || (off + data.len() as u64) % ss != 0 {
            let head = first * ss;
            let edge_first = &mut buf[..ss as usize];
            self.raw_read(head, edge_first)?;
            let tail = (last - 1) * ss;
            let n = buf.len();
            let mut t = vec![0u8; ss as usize];
            self.raw_read(tail, &mut t)?;
            buf[n - ss as usize..].copy_from_slice(&t);
        }
        let rel = (off - first * ss) as usize;
        buf[rel..rel + data.len()].copy_from_slice(data);
        let max = self.dev.max_sectors() as u64;
        let mut lba = first;
        while lba < last {
            let n = (last - lba).min(max);
            let s = ((lba - first) * ss) as usize;
            self.dev.write(lba, n as u32, &buf[s..s + (n * ss) as usize])?;
            self.writes += 1;
            crate::perf::on_disk((n * ss) as usize);
            self.bytes_written += n * ss;
            lba += n;
        }
        Ok(())
    }

    fn cache_insert(&mut self, page: u64, data: Vec<u8>) {
        if self.cache.insert(page, data).is_none() {
            self.order.push_back(page);
            while self.order.len() > CACHE_PAGES {
                let Some(old) = self.order.pop_front() else { break };
                if self.dirty.contains(&old) {
                    // Never drop unwritten data: write it out first.
                    let _ = self.flush_page_run(old, 1);
                }
                self.cache.remove(&old);
            }
        }
    }

    fn page_len(&self, page: u64) -> usize {
        self.info.bytes().saturating_sub(page * PAGE).min(PAGE) as usize
    }

    fn flush_page_run(&mut self, first: u64, n: u64) -> Result<(), String> {
        let mut buf = Vec::with_capacity((n * PAGE) as usize);
        for p in first..first + n {
            let len = self.page_len(p);
            buf.extend_from_slice(&self.cache[&p][..len]);
            self.dirty.remove(&p);
        }
        self.raw_write(first * PAGE, &buf)
    }

    /// Write all dirty pages, merging neighbours into larger requests.
    pub fn sync(&mut self) -> Result<(), String> {
        let pages: Vec<u64> = self.dirty.iter().copied().collect();
        let mut i = 0;
        while i < pages.len() {
            let mut n = 1;
            while i + n < pages.len() && pages[i + n] == pages[i] + n as u64 && n < 32 {
                n += 1;
            }
            self.flush_page_run(pages[i], n as u64)?;
            i += n;
        }
        Ok(())
    }

    /// Byte-granular read through the page cache. Large reads bypass the cache.
    pub fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        if buf.len() >= 64 * 1024 {
            // Bulk file data: read directly, but serve any cached (possibly newer) pages.
            self.raw_read(off, buf)?;
            let first = off / PAGE;
            let last = (off + buf.len() as u64).div_ceil(PAGE);
            for p in first..last {
                if let Some(page) = self.cache.get(&p) {
                    let ps = p * PAGE;
                    let a = off.max(ps);
                    let b = (off + buf.len() as u64).min(ps + PAGE);
                    buf[(a - off) as usize..(b - off) as usize].copy_from_slice(&page[(a - ps) as usize..(b - ps) as usize]);
                }
            }
            return Ok(());
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = off + done as u64;
            let page = pos / PAGE;
            let in_page = (pos % PAGE) as usize;
            if !self.cache.contains_key(&page) {
                let mut p = vec![0u8; PAGE as usize];
                let avail = self.info.bytes().saturating_sub(page * PAGE).min(PAGE) as usize;
                self.raw_read(page * PAGE, &mut p[..avail])?;
                self.cache_insert(page, p);
            }
            let p = &self.cache[&page];
            let n = (PAGE as usize - in_page).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&p[in_page..in_page + n]);
            done += n;
        }
        Ok(())
    }

    pub fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        if off + data.len() as u64 > self.info.bytes() {
            return Err("write past end of disk".into());
        }
        if data.len() < 64 * 1024 {
            // Metadata-sized writes go into the cache and are written on sync().
            let mut done = 0usize;
            while done < data.len() {
                let pos = off + done as u64;
                let page = pos / PAGE;
                let in_page = (pos % PAGE) as usize;
                if !self.cache.contains_key(&page) {
                    let mut p = vec![0u8; PAGE as usize];
                    let len = self.page_len(page);
                    if in_page != 0 || data.len() - done < len {
                        self.raw_read(page * PAGE, &mut p[..len])?;
                    }
                    self.cache_insert(page, p);
                }
                let n = (PAGE as usize - in_page).min(data.len() - done);
                self.cache.get_mut(&page).unwrap()[in_page..in_page + n].copy_from_slice(&data[done..done + n]);
                self.dirty.insert(page);
                done += n;
            }
            return Ok(());
        }
        // Bulk file data: write straight through, keeping any cached copies coherent.
        self.raw_write(off, data)?;
        // Keep cached pages coherent.
        let first = off / PAGE;
        let last = (off + data.len() as u64).div_ceil(PAGE);
        for p in first..last {
            if let Some(page) = self.cache.get_mut(&p) {
                let ps = p * PAGE;
                let a = off.max(ps);
                let b = (off + data.len() as u64).min(ps + PAGE);
                page[(a - ps) as usize..(b - ps) as usize].copy_from_slice(&data[(a - off) as usize..(b - off) as usize]);
            }
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), String> {
        self.sync()?;
        self.dev.flush()
    }
}

pub struct DiskEntry {
    pub id: u32,
    pub disk: Disk,
}

static DISKS: Mutex<Vec<DiskEntry>> = Mutex::new(Vec::new());
static NEXT_ID: Mutex<u32> = Mutex::new(0);

/// Called by drivers when they find a disk.
pub fn register(dev: Box<dyn BlockDevice>) -> u32 {
    let info = dev.info();
    let mut next = NEXT_ID.lock();
    let id = *next;
    *next += 1;
    crate::klog!(
        "storage: disk{id} {} {} ({}, {} x {} B)",
        info.bus.name(),
        info.model,
        crate::fs::human_size(info.bytes()),
        info.sectors,
        info.sector_size
    );
    let handle = DiskHandle { dev, info, cache: BTreeMap::new(), order: VecDeque::new(), dirty: alloc::collections::BTreeSet::new(), reads: 0, writes: 0, bytes_read: 0, bytes_written: 0 };
    DISKS.lock().push(DiskEntry { id, disk: Arc::new(Mutex::new(handle)) });
    volumes::mark_dirty();
    id
}

/// Called by a driver when it stops: its disks disappear.
pub fn unregister_driver(driver: &str) {
    let mut d = DISKS.lock();
    let before = d.len();
    d.retain(|e| e.disk.lock().info.driver != driver);
    if d.len() != before {
        volumes::mark_dirty();
    }
}

/// Called when one disk goes away (a USB drive was unplugged).
pub fn unregister(id: u32) {
    let mut d = DISKS.lock();
    let before = d.len();
    d.retain(|e| e.id != id);
    if d.len() != before {
        volumes::mark_dirty();
    }
}

pub fn disks() -> Vec<(u32, Disk)> {
    DISKS.lock().iter().map(|e| (e.id, e.disk.clone())).collect()
}

pub fn disk(id: u32) -> Option<Disk> {
    DISKS.lock().iter().find(|e| e.id == id).map(|e| e.disk.clone())
}

/// Byte access to a region (partition) of a disk.
#[derive(Clone)]
pub struct PartIo {
    pub disk: Disk,
    pub start: u64,
    pub len: u64,
}

impl ByteIo for PartIo {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        if off + buf.len() as u64 > self.len {
            return Err("read past end of partition".into());
        }
        self.disk.lock().read_at(self.start + off, buf)
    }
    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        if off + data.len() as u64 > self.len {
            return Err("write past end of partition".into());
        }
        let r = self.disk.lock().write_at(self.start + off, data);
        // in a background task (the installer): let the desktop run between writes
        crate::task::maybe_yield();
        r
    }
    fn size(&self) -> u64 {
        self.len
    }
    fn flush(&mut self) -> Result<(), String> {
        self.disk.lock().sync()
    }
}

/// Wait helper for drivers: spin until `f` is true or `ms` milliseconds pass.
pub fn wait_until(ms: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = crate::time::uptime_ms() + ms;
    while crate::time::uptime_ms() < end {
        if f() {
            return true;
        }
        core::hint::spin_loop();
    }
    f()
}
