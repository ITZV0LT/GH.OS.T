//! AHCI SATA driver: hard disks and SSDs on SATA ports (polled, one command slot).

use super::{Driver, Kind, Manifest};
use super::pci::Device;
use crate::storage::{self, BlockDevice, Bus, DiskInfo, wait_until};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};
use spin::Mutex;

static MANIFEST: Manifest = Manifest {
    id: "ahci",
    name: "AHCI SATA storage",
    version: "0.1.0",
    kind: Kind::Storage,
    description: "SATA hard disks and SSDs (Intel, AMD, ASMedia, Marvell controllers).",
    essential: false,
};

const BOUNCE: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct Bufs {
    clb: usize,
    fb: usize,
    table: usize,
    data: usize,
}

/// DMA buffers per (pci location, port), reused across driver restarts.
static BUFS: Mutex<BTreeMap<(u8, u8, u8, u32), Bufs>> = Mutex::new(BTreeMap::new());

fn bufs_for(d: &Device, port: u32) -> Option<Bufs> {
    let key = (d.bus, d.dev, d.func, port);
    let mut m = BUFS.lock();
    if let Some(b) = m.get(&key) {
        return Some(*b);
    }
    let b = Bufs {
        clb: crate::dma::alloc(1024, 1024)? as usize,
        fb: crate::dma::alloc(256, 256)? as usize,
        table: crate::dma::alloc(256, 128)? as usize,
        data: crate::dma::alloc(BOUNCE, 4096)? as usize,
    };
    m.insert(key, b);
    Some(b)
}

struct Port {
    base: usize,
    bufs: Bufs,
    info: DiskInfo,
}

unsafe impl Send for Port {}

fn rd(base: usize, off: usize) -> u32 {
    unsafe { ((base + off) as *const u32).read_volatile() }
}
fn wr(base: usize, off: usize, v: u32) {
    unsafe { ((base + off) as *mut u32).write_volatile(v) }
}

impl Port {
    fn stop(&self) {
        let cmd = rd(self.base, 0x18);
        wr(self.base, 0x18, cmd & !1);
        wait_until(500, || rd(self.base, 0x18) & (1 << 15) == 0);
        wr(self.base, 0x18, rd(self.base, 0x18) & !(1 << 4));
        wait_until(500, || rd(self.base, 0x18) & (1 << 14) == 0);
    }

    fn start(&self) {
        wait_until(1000, || rd(self.base, 0x20) & 0x88 == 0);
        wr(self.base, 0x18, rd(self.base, 0x18) | (1 << 4) | 0b110);
        wr(self.base, 0x18, rd(self.base, 0x18) | 1);
    }

    fn setup(&self) {
        self.stop();
        wr(self.base, 0x00, self.bufs.clb as u32);
        wr(self.base, 0x04, (self.bufs.clb as u64 >> 32) as u32);
        wr(self.base, 0x08, self.bufs.fb as u32);
        wr(self.base, 0x0C, (self.bufs.fb as u64 >> 32) as u32);
        wr(self.base, 0x30, 0xFFFF_FFFF); // SERR
        wr(self.base, 0x10, 0xFFFF_FFFF); // IS
        wr(self.base, 0x14, 0); // no interrupts: polled
        self.start();
    }

    /// Issue one ATA command through command slot 0.
    fn exec(&mut self, command: u8, lba: u64, count: u16, write: bool, bytes: usize) -> Result<(), String> {
        if !wait_until(2000, || rd(self.base, 0x20) & 0x88 == 0) {
            return Err("device busy".into());
        }
        wr(self.base, 0x10, 0xFFFF_FFFF);
        let hdr = self.bufs.clb as *mut u32;
        let tbl = self.bufs.table as *mut u8;
        unsafe {
            core::ptr::write_bytes(tbl, 0, 256);
            hdr.write_volatile(5 | (if write { 1 << 6 } else { 0 }) | if bytes > 0 { 1 << 16 } else { 0 });
            hdr.add(1).write_volatile(0);
            hdr.add(2).write_volatile(self.bufs.table as u32);
            hdr.add(3).write_volatile((self.bufs.table as u64 >> 32) as u32);
            let fis = [
                0x27u8,
                0x80,
                command,
                0,
                lba as u8,
                (lba >> 8) as u8,
                (lba >> 16) as u8,
                if command == 0xEC { 0 } else { 0x40 },
                (lba >> 24) as u8,
                (lba >> 32) as u8,
                (lba >> 40) as u8,
                0,
                count as u8,
                (count >> 8) as u8,
                0,
                0,
            ];
            core::ptr::copy_nonoverlapping(fis.as_ptr(), tbl, fis.len());
            let prdt = tbl.add(0x80) as *mut u32;
            prdt.write_volatile(self.bufs.data as u32);
            prdt.add(1).write_volatile((self.bufs.data as u64 >> 32) as u32);
            prdt.add(2).write_volatile(0);
            prdt.add(3).write_volatile((bytes.max(2) - 1) as u32);
        }
        fence(Ordering::SeqCst);
        wr(self.base, 0x38, 1); // CI
        let ok = wait_until(30_000, || rd(self.base, 0x38) & 1 == 0 || rd(self.base, 0x10) & (1 << 30) != 0);
        fence(Ordering::SeqCst);
        let tfd = rd(self.base, 0x20);
        if !ok {
            return Err("command timed out".into());
        }
        if rd(self.base, 0x10) & (1 << 30) != 0 || tfd & 1 != 0 {
            let err = (tfd >> 8) & 0xFF;
            self.setup(); // recover the port
            return Err(format!("ATA error {err:#x} (command {command:#x})"));
        }
        Ok(())
    }

    fn identify(&mut self) -> Result<(), String> {
        self.exec(0xEC, 0, 0, false, 512)?;
        let id = unsafe { core::slice::from_raw_parts(self.bufs.data as *const u16, 256) };
        let text = |a: usize, b: usize| -> String {
            let mut s = String::new();
            for w in &id[a..b] {
                s.push((w >> 8) as u8 as char);
                s.push((*w & 0xFF) as u8 as char);
            }
            String::from(s.trim())
        };
        let lba48 = id[100] as u64 | (id[101] as u64) << 16 | (id[102] as u64) << 32 | (id[103] as u64) << 48;
        let lba28 = id[60] as u64 | (id[61] as u64) << 16;
        let mut ss = 512u32;
        if id[106] & 0xC000 == 0x4000 && id[106] & (1 << 12) != 0 {
            ss = (id[117] as u32 | (id[118] as u32) << 16) * 2;
        }
        self.info.model = text(27, 47);
        self.info.serial = text(10, 20);
        self.info.sectors = if lba48 != 0 { lba48 } else { lba28 };
        self.info.sector_size = ss;
        Ok(())
    }
}

impl BlockDevice for Port {
    fn info(&self) -> DiskInfo {
        self.info.clone()
    }
    fn max_sectors(&self) -> u32 {
        (BOUNCE as u32 / self.info.sector_size).max(1)
    }
    fn read(&mut self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), String> {
        let bytes = count as usize * self.info.sector_size as usize;
        self.exec(0x25, lba, count as u16, false, bytes)?;
        unsafe { core::ptr::copy_nonoverlapping(self.bufs.data as *const u8, buf.as_mut_ptr(), bytes) };
        Ok(())
    }
    fn write(&mut self, lba: u64, count: u32, buf: &[u8]) -> Result<(), String> {
        let bytes = count as usize * self.info.sector_size as usize;
        unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), self.bufs.data as *mut u8, bytes) };
        self.exec(0x35, lba, count as u16, true, bytes)
    }
    fn flush(&mut self) -> Result<(), String> {
        self.exec(0xEA, 0, 0, false, 0)
    }
}

#[derive(Default)]
pub struct Ahci {
    controllers: Vec<Device>,
    disks: usize,
}

impl Driver for Ahci {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.controllers = super::pci::find(|d| d.class == 0x01 && d.subclass == 0x06 && d.prog_if == 0x01);
        !self.controllers.is_empty()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.class == 0x01 && d.subclass == 0x06 && d.prog_if == 0x01
    }
    fn start(&mut self) -> Result<(), String> {
        self.disks = 0;
        for d in self.controllers.clone() {
            let Some(abar) = d.bar(5) else { continue };
            let abar = abar as usize;
            d.enable_dma();
            // BIOS/OS handoff
            if rd(abar, 0x24) & 1 != 0 {
                wr(abar, 0x28, rd(abar, 0x28) | 2);
                wait_until(1000, || rd(abar, 0x28) & 1 == 0);
            }
            wr(abar, 0x04, rd(abar, 0x04) | (1 << 31)); // AHCI enable
            wr(abar, 0x04, rd(abar, 0x04) & !2); // no interrupts
            let pi = rd(abar, 0x0C);
            for p in 0..32u32 {
                if pi & (1 << p) == 0 {
                    continue;
                }
                let base = abar + 0x100 + p as usize * 0x80;
                let ssts = rd(base, 0x28);
                if ssts & 0xF != 3 {
                    continue; // no device / no PHY
                }
                let sig = rd(base, 0x24);
                if sig == 0xEB14_0101 {
                    crate::klog!("ahci: port {p}: optical drive (ATAPI) - not supported yet");
                    continue;
                }
                let Some(bufs) = bufs_for(&d, p) else { return Err("out of DMA memory".into()) };
                let info = DiskInfo {
                    model: String::new(),
                    serial: String::new(),
                    sectors: 0,
                    sector_size: 512,
                    bus: Bus::Sata,
                    removable: false,
                    write_protected: false,
                    driver: MANIFEST.id,
                };
                let mut port = Port { base, bufs, info };
                port.setup();
                match port.identify() {
                    Ok(()) if port.info.sectors > 0 => {
                        storage::register(Box::new(port));
                        self.disks += 1;
                    }
                    Ok(()) => {}
                    Err(e) => crate::klog!("ahci: port {p}: identify failed: {e}"),
                }
            }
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
        format!("{} controller(s), {} disk(s)", self.controllers.len(), self.disks)
    }
}
