//! NVMe driver: PCIe SSDs (admin queue + one polled I/O queue pair per controller).

use super::pci::Device;
use super::{Driver, Kind, Manifest};
use crate::storage::{self, BlockDevice, Bus, DiskInfo, wait_until};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};
use spin::Mutex;

static MANIFEST: Manifest = Manifest {
    id: "nvme",
    name: "NVMe storage",
    version: "0.1.0",
    kind: Kind::Storage,
    description: "PCIe NVMe SSDs (Samsung, WD, SK hynix, Kingston, ...).",
    essential: false,
};

const QSIZE: u16 = 64;
const BOUNCE: usize = 128 * 1024;

#[derive(Clone, Copy)]
struct Bufs {
    asq: usize,
    acq: usize,
    iosq: usize,
    iocq: usize,
    ident: usize,
    data: usize,
    prp_list: usize,
}

static BUFS: Mutex<BTreeMap<(u8, u8, u8), Bufs>> = Mutex::new(BTreeMap::new());

fn bufs_for(d: &Device) -> Option<Bufs> {
    let key = (d.bus, d.dev, d.func);
    let mut m = BUFS.lock();
    if let Some(b) = m.get(&key) {
        return Some(*b);
    }
    let a = |n| crate::dma::alloc(n, 4096).map(|p| p as usize);
    let b = Bufs { asq: a(4096)?, acq: a(4096)?, iosq: a(4096)?, iocq: a(4096)?, ident: a(4096)?, data: a(BOUNCE)?, prp_list: a(4096)? };
    // PRP list for transfers beyond the first page: entries point at pages 1.. of the bounce buffer.
    for k in 1..BOUNCE / 4096 {
        unsafe { (b.prp_list as *mut u64).add(k - 1).write((b.data + k * 4096) as u64) };
    }
    m.insert(key, b);
    Some(b)
}

struct Queue {
    sq: usize,
    cq: usize,
    tail: u16,
    head: u16,
    phase: u16,
    sq_db: usize,
    cq_db: usize,
}

struct Ctrl {
    regs: usize,
    bufs: Bufs,
    admin: Queue,
    io: Queue,
    cid: u16,
}

unsafe impl Send for Ctrl {}

fn r32(base: usize, off: usize) -> u32 {
    unsafe { ((base + off) as *const u32).read_volatile() }
}
fn w32(base: usize, off: usize, v: u32) {
    unsafe { ((base + off) as *mut u32).write_volatile(v) }
}
fn r64(base: usize, off: usize) -> u64 {
    r32(base, off) as u64 | (r32(base, off + 4) as u64) << 32
}
fn w64(base: usize, off: usize, v: u64) {
    w32(base, off, v as u32);
    w32(base, off + 4, (v >> 32) as u32);
}

impl Ctrl {
    /// Submit a command (16 dwords) and wait for its completion. Returns completion dword 0.
    fn submit(&mut self, io: bool, mut cmd: [u32; 16]) -> Result<u32, String> {
        self.cid = self.cid.wrapping_add(1);
        cmd[0] |= (self.cid as u32) << 16;
        let q = if io { &mut self.io } else { &mut self.admin };
        unsafe {
            let slot = (q.sq as *mut u32).add(q.tail as usize * 16);
            for (i, v) in cmd.iter().enumerate() {
                slot.add(i).write_volatile(*v);
            }
        }
        q.tail = (q.tail + 1) % QSIZE;
        fence(Ordering::SeqCst);
        unsafe { (q.sq_db as *mut u32).write_volatile(q.tail as u32) };
        let entry = q.cq + q.head as usize * 16;
        let phase = q.phase;
        let done = wait_until(30_000, || unsafe { ((entry + 12) as *const u32).read_volatile() >> 16 & 1 } as u16 == phase);
        if !done {
            return Err("NVMe command timed out".into());
        }
        fence(Ordering::SeqCst);
        let dw0 = unsafe { (entry as *const u32).read_volatile() };
        let status = unsafe { ((entry + 12) as *const u32).read_volatile() } >> 17;
        q.head = (q.head + 1) % QSIZE;
        if q.head == 0 {
            q.phase ^= 1;
        }
        unsafe { (q.cq_db as *mut u32).write_volatile(q.head as u32) };
        if status & 0x7FF != 0 {
            return Err(format!("NVMe status {:#x}", status & 0x7FF));
        }
        Ok(dw0)
    }

    fn prps(&self, bytes: usize) -> (u64, u64) {
        let p1 = self.bufs.data as u64;
        let p2 = if bytes <= 4096 {
            0
        } else if bytes <= 8192 {
            p1 + 4096
        } else {
            self.bufs.prp_list as u64
        };
        (p1, p2)
    }
}

struct Namespace {
    ctrl: alloc::sync::Arc<Mutex<Ctrl>>,
    nsid: u32,
    info: DiskInfo,
}

impl BlockDevice for Namespace {
    fn info(&self) -> DiskInfo {
        self.info.clone()
    }
    fn max_sectors(&self) -> u32 {
        (BOUNCE as u32 / self.info.sector_size).max(1)
    }
    fn read(&mut self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), String> {
        let bytes = count as usize * self.info.sector_size as usize;
        let mut c = self.ctrl.lock();
        let (p1, p2) = c.prps(bytes);
        let mut cmd = [0u32; 16];
        cmd[0] = 0x02;
        cmd[1] = self.nsid;
        cmd[6] = p1 as u32;
        cmd[7] = (p1 >> 32) as u32;
        cmd[8] = p2 as u32;
        cmd[9] = (p2 >> 32) as u32;
        cmd[10] = lba as u32;
        cmd[11] = (lba >> 32) as u32;
        cmd[12] = count - 1;
        c.submit(true, cmd)?;
        unsafe { core::ptr::copy_nonoverlapping(c.bufs.data as *const u8, buf.as_mut_ptr(), bytes) };
        Ok(())
    }
    fn write(&mut self, lba: u64, count: u32, buf: &[u8]) -> Result<(), String> {
        let bytes = count as usize * self.info.sector_size as usize;
        let mut c = self.ctrl.lock();
        unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), c.bufs.data as *mut u8, bytes) };
        let (p1, p2) = c.prps(bytes);
        let mut cmd = [0u32; 16];
        cmd[0] = 0x01;
        cmd[1] = self.nsid;
        cmd[6] = p1 as u32;
        cmd[7] = (p1 >> 32) as u32;
        cmd[8] = p2 as u32;
        cmd[9] = (p2 >> 32) as u32;
        cmd[10] = lba as u32;
        cmd[11] = (lba >> 32) as u32;
        cmd[12] = count - 1;
        c.submit(true, cmd).map(|_| ())
    }
    fn flush(&mut self) -> Result<(), String> {
        let mut cmd = [0u32; 16];
        cmd[1] = self.nsid;
        self.ctrl.lock().submit(true, cmd).map(|_| ())
    }
}

fn init_controller(d: &Device) -> Result<Vec<Namespace>, String> {
    let regs = d.bar(0).ok_or("no BAR0")? as usize;
    d.enable_dma();
    let bufs = bufs_for(d).ok_or("out of DMA memory")?;
    let cap = r64(regs, 0);
    let stride = 4usize << ((cap >> 32) & 0xF);
    let timeout = ((cap >> 24) & 0xFF).max(1) * 500;
    if (cap >> 48) & 0xF != 0 {
        return Err("controller needs pages larger than 4 KiB".into());
    }
    let qsize = QSIZE.min(((cap & 0xFFFF) + 1) as u16);
    if qsize < QSIZE {
        return Err("queue too small".into());
    }
    // Disable, configure admin queues, enable.
    w32(regs, 0x14, r32(regs, 0x14) & !1);
    if !wait_until(timeout, || r32(regs, 0x1C) & 1 == 0) {
        return Err("controller did not reset".into());
    }
    for b in [bufs.asq, bufs.acq, bufs.iosq, bufs.iocq] {
        unsafe { core::ptr::write_bytes(b as *mut u8, 0, 4096) };
    }
    w32(regs, 0x0C, 0xFFFF_FFFF); // mask interrupts
    w32(regs, 0x24, ((QSIZE as u32 - 1) << 16) | (QSIZE as u32 - 1));
    w64(regs, 0x28, bufs.asq as u64);
    w64(regs, 0x30, bufs.acq as u64);
    w32(regs, 0x14, (6 << 16) | (4 << 20) | 1);
    if !wait_until(timeout, || r32(regs, 0x1C) & 3 != 0) || r32(regs, 0x1C) & 2 != 0 {
        return Err("controller failed to start".into());
    }
    let db = |q: usize, cq: bool| regs + 0x1000 + (2 * q + cq as usize) * stride;
    let mut c = Ctrl {
        regs,
        bufs,
        admin: Queue { sq: bufs.asq, cq: bufs.acq, tail: 0, head: 0, phase: 1, sq_db: db(0, false), cq_db: db(0, true) },
        io: Queue { sq: bufs.iosq, cq: bufs.iocq, tail: 0, head: 0, phase: 1, sq_db: db(1, false), cq_db: db(1, true) },
        cid: 0,
    };
    let ident = |c: &mut Ctrl, cns: u32, nsid: u32| -> Result<(), String> {
        let mut cmd = [0u32; 16];
        cmd[0] = 0x06;
        cmd[1] = nsid;
        cmd[6] = c.bufs.ident as u32;
        cmd[7] = (c.bufs.ident as u64 >> 32) as u32;
        cmd[10] = cns;
        c.submit(false, cmd).map(|_| ())
    };
    ident(&mut c, 1, 0)?;
    let id = unsafe { core::slice::from_raw_parts(c.bufs.ident as *const u8, 4096) };
    let model = String::from(core::str::from_utf8(&id[24..64]).unwrap_or("NVMe SSD").trim());
    let serial = String::from(core::str::from_utf8(&id[4..24]).unwrap_or("").trim());
    // I/O completion queue 1, then submission queue 1 (physically contiguous, polled).
    let mut cmd = [0u32; 16];
    cmd[0] = 0x05;
    cmd[6] = bufs.iocq as u32;
    cmd[7] = (bufs.iocq as u64 >> 32) as u32;
    cmd[10] = ((QSIZE as u32 - 1) << 16) | 1;
    cmd[11] = 1;
    c.submit(false, cmd)?;
    let mut cmd = [0u32; 16];
    cmd[0] = 0x01;
    cmd[6] = bufs.iosq as u32;
    cmd[7] = (bufs.iosq as u64 >> 32) as u32;
    cmd[10] = ((QSIZE as u32 - 1) << 16) | 1;
    cmd[11] = (1 << 16) | 1;
    c.submit(false, cmd)?;
    // Active namespaces
    ident(&mut c, 2, 0)?;
    let list: Vec<u32> = unsafe { core::slice::from_raw_parts(c.bufs.ident as *const u32, 1024) }
        .iter()
        .copied()
        .take_while(|&n| n != 0)
        .collect();
    let list = if list.is_empty() { alloc::vec![1] } else { list };
    let ctrl = alloc::sync::Arc::new(Mutex::new(c));
    let mut out = Vec::new();
    for nsid in list.into_iter().take(16) {
        let mut c = ctrl.lock();
        if ident(&mut c, 0, nsid).is_err() {
            continue;
        }
        let ns = unsafe { core::slice::from_raw_parts(c.bufs.ident as *const u8, 4096) };
        let sectors = u64::from_le_bytes(ns[0..8].try_into().unwrap());
        let fmt = (ns[26] & 0xF) as usize;
        let lbaf = u32::from_le_bytes(ns[128 + fmt * 4..132 + fmt * 4].try_into().unwrap());
        let ss = 1u32 << ((lbaf >> 16) & 0xFF);
        drop(c);
        if sectors == 0 || !(512..=4096).contains(&ss) {
            continue;
        }
        let name = if nsid == 1 { model.clone() } else { format!("{model} (namespace {nsid})") };
        out.push(Namespace {
            ctrl: ctrl.clone(),
            nsid,
            info: DiskInfo { model: name, serial: serial.clone(), sectors, sector_size: ss, bus: Bus::Nvme, removable: false, write_protected: false, driver: MANIFEST.id },
        });
    }
    let _ = ctrl.lock().regs;
    Ok(out)
}

#[derive(Default)]
pub struct Nvme {
    controllers: Vec<Device>,
    disks: usize,
}

impl Driver for Nvme {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.controllers = super::pci::find(|d| d.class == 0x01 && d.subclass == 0x08 && d.prog_if == 0x02);
        !self.controllers.is_empty()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.class == 0x01 && d.subclass == 0x08 && d.prog_if == 0x02
    }
    fn start(&mut self) -> Result<(), String> {
        self.disks = 0;
        let mut errors = Vec::new();
        for d in self.controllers.clone() {
            match init_controller(&d) {
                Ok(list) => {
                    for ns in list {
                        storage::register(Box::new(ns));
                        self.disks += 1;
                    }
                }
                Err(e) => {
                    crate::klog!("nvme {}: {e}", d.location());
                    errors.push(e);
                }
            }
        }
        if self.disks == 0 && !errors.is_empty() {
            return Err(errors.remove(0));
        }
        Ok(())
    }
    fn stop(&mut self) {
        storage::unregister_driver(MANIFEST.id);
        for c in &self.controllers {
            c.disable_dma();
        }
    }
    fn details(&self) -> String {
        format!("{} controller(s), {} namespace(s)", self.controllers.len(), self.disks)
    }
}
