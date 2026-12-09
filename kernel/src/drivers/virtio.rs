//! Virtio devices (the fast paravirtual hardware of QEMU/KVM, Proxmox, UTM, Hyper-V's Linux
//! guests...): the modern PCI transport and split virtqueues, plus the network card
//! (virtio-net) and the disk (virtio-blk) on top.
//!
//! Written from the Virtio 1.2 specification. Only the modern (1.0+) interface is used; QEMU's
//! default "transitional" devices offer it next to the legacy one. Everything is polled.

use super::pci::Device;
use super::{Driver, Kind, Manifest};
use crate::storage::{self, BlockDevice, Bus, DiskInfo};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

static NET_MANIFEST: Manifest = Manifest {
    id: "virtio-net",
    name: "Virtio network",
    version: "0.1.0",
    kind: Kind::Network,
    description: "The paravirtual network card of QEMU/KVM, Proxmox and other hypervisors.",
    essential: false,
};

static BLK_MANIFEST: Manifest = Manifest {
    id: "virtio-blk",
    name: "Virtio disks",
    version: "0.1.0",
    kind: Kind::Storage,
    description: "The paravirtual disks of QEMU/KVM, Proxmox and other hypervisors.",
    essential: false,
};

// device status
const S_ACK: u8 = 1;
const S_DRIVER: u8 = 2;
const S_DRIVER_OK: u8 = 4;
const S_FEATURES_OK: u8 = 8;
// common configuration
const C_DEV_FEAT_SEL: usize = 0x00;
const C_DEV_FEAT: usize = 0x04;
const C_DRV_FEAT_SEL: usize = 0x08;
const C_DRV_FEAT: usize = 0x0C;
const C_STATUS: usize = 0x14;
const C_Q_SELECT: usize = 0x16;
const C_Q_SIZE: usize = 0x18;
const C_Q_ENABLE: usize = 0x1C;
const C_Q_NOTIFY_OFF: usize = 0x1E;
const C_Q_DESC: usize = 0x20;
const C_Q_DRIVER: usize = 0x28;
const C_Q_DEVICE: usize = 0x30;
/// Feature bit 32: a modern (1.0) device.
const F_VERSION_1: u64 = 1 << 32;
const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;

fn dma(size: usize, align: usize) -> Result<usize, String> {
    crate::dma::alloc(size, align).map(|p| p as usize).ok_or_else(|| String::from("out of DMA memory"))
}

fn rd<T>(a: usize) -> T {
    unsafe { (a as *const T).read_volatile() }
}
fn wr<T>(a: usize, v: T) {
    unsafe { (a as *mut T).write_volatile(v) }
}

/// The modern PCI transport: where the configuration structures live.
struct Transport {
    common: usize,
    notify: usize,
    notify_mul: u32,
    device: usize,
}

impl Transport {
    fn find(d: &Device) -> Result<Transport, String> {
        d.enable_dma();
        let (mut common, mut notify, mut notify_mul, mut device) = (0, 0, 0, 0);
        let mut ptr = (d.read(0x34) & 0xFC) as u8;
        for _ in 0..48 {
            if ptr < 0x40 {
                break;
            }
            let h = d.read(ptr);
            if h & 0xFF == 0x09 {
                let typ = (h >> 24) & 0xFF;
                let w1 = d.read(ptr + 4);
                let bar = (w1 & 0xFF) as u8;
                let off = d.read(ptr + 8) as usize;
                let base = d.bar(bar).unwrap_or(0) as usize;
                if base != 0 {
                    match typ {
                        1 => common = base + off,
                        2 => {
                            notify = base + off;
                            notify_mul = d.read(ptr + 16);
                        }
                        4 => device = base + off,
                        _ => {}
                    }
                }
            }
            ptr = ((h >> 8) & 0xFC) as u8;
        }
        if common == 0 || notify == 0 {
            return Err("no modern virtio interface (legacy-only device)".into());
        }
        Ok(Transport { common, notify, notify_mul, device })
    }

    /// Reset, negotiate `wanted` features; returns the accepted set.
    fn start(&self, wanted: u64) -> Result<u64, String> {
        let c = self.common;
        wr::<u8>(c + C_STATUS, 0);
        for _ in 0..1000 {
            if rd::<u8>(c + C_STATUS) == 0 {
                break;
            }
            crate::time::busy_wait_us(10);
        }
        wr::<u8>(c + C_STATUS, S_ACK);
        wr::<u8>(c + C_STATUS, S_ACK | S_DRIVER);
        wr::<u32>(c + C_DEV_FEAT_SEL, 0);
        let lo = rd::<u32>(c + C_DEV_FEAT) as u64;
        wr::<u32>(c + C_DEV_FEAT_SEL, 1);
        let hi = rd::<u32>(c + C_DEV_FEAT) as u64;
        let offered = lo | hi << 32;
        if offered & F_VERSION_1 == 0 {
            return Err("device doesn't speak virtio 1.0".into());
        }
        let accept = offered & (wanted | F_VERSION_1);
        wr::<u32>(c + C_DRV_FEAT_SEL, 0);
        wr::<u32>(c + C_DRV_FEAT, accept as u32);
        wr::<u32>(c + C_DRV_FEAT_SEL, 1);
        wr::<u32>(c + C_DRV_FEAT, (accept >> 32) as u32);
        wr::<u8>(c + C_STATUS, S_ACK | S_DRIVER | S_FEATURES_OK);
        if rd::<u8>(c + C_STATUS) & S_FEATURES_OK == 0 {
            return Err("device refused the features".into());
        }
        Ok(accept)
    }

    fn ready(&self) {
        wr::<u8>(self.common + C_STATUS, S_ACK | S_DRIVER | S_FEATURES_OK | S_DRIVER_OK);
    }

    fn stop(&self) {
        wr::<u8>(self.common + C_STATUS, 0);
    }

    fn queue(&self, index: u16, max: u16) -> Result<Queue, String> {
        let c = self.common;
        wr::<u16>(c + C_Q_SELECT, index);
        let size = rd::<u16>(c + C_Q_SIZE).min(max);
        if size == 0 {
            return Err(format!("queue {index} doesn't exist"));
        }
        let n = size as usize;
        let desc = dma(16 * n, 16)?;
        let avail = dma(6 + 2 * n, 2)?;
        let used = dma(6 + 8 * n, 4)?;
        wr::<u16>(c + C_Q_SIZE, size);
        wr::<u64>(c + C_Q_DESC, desc as u64);
        wr::<u64>(c + C_Q_DRIVER, avail as u64);
        wr::<u64>(c + C_Q_DEVICE, used as u64);
        let off = rd::<u16>(c + C_Q_NOTIFY_OFF) as usize;
        wr::<u16>(c + C_Q_ENABLE, 1);
        Ok(Queue { index, size, desc, avail, used, notify: self.notify + off * self.notify_mul as usize, avail_idx: 0, used_idx: 0, free: (0..size).collect() })
    }
}

/// A split virtqueue.
struct Queue {
    index: u16,
    size: u16,
    desc: usize,
    avail: usize,
    used: usize,
    notify: usize,
    avail_idx: u16,
    used_idx: u16,
    free: Vec<u16>,
}

impl Queue {
    /// Post a chain of buffers: (address, length, device writes it). Returns the head.
    fn post(&mut self, bufs: &[(usize, u32, bool)]) -> Option<u16> {
        if self.free.len() < bufs.len() {
            return None;
        }
        let ids: Vec<u16> = (0..bufs.len()).map(|_| self.free.pop().unwrap()).collect();
        for (k, &(addr, len, write)) in bufs.iter().enumerate() {
            let d = self.desc + ids[k] as usize * 16;
            let mut flags = if write { DESC_WRITE } else { 0 };
            if k + 1 < bufs.len() {
                flags |= DESC_NEXT;
            }
            wr::<u64>(d, addr as u64);
            wr::<u32>(d + 8, len);
            wr::<u16>(d + 12, flags);
            wr::<u16>(d + 14, if k + 1 < bufs.len() { ids[k + 1] } else { 0 });
        }
        let slot = self.avail_idx % self.size;
        wr::<u16>(self.avail + 4 + slot as usize * 2, ids[0]);
        fence(Ordering::SeqCst);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        wr::<u16>(self.avail + 2, self.avail_idx);
        fence(Ordering::SeqCst);
        Some(ids[0])
    }

    fn kick(&self) {
        wr::<u16>(self.notify, self.index);
    }

    /// A finished chain: (head, bytes written by the device). Its descriptors are freed.
    fn take(&mut self) -> Option<(u16, u32)> {
        fence(Ordering::SeqCst);
        if rd::<u16>(self.used + 2) == self.used_idx {
            return None;
        }
        let e = self.used + 4 + (self.used_idx % self.size) as usize * 8;
        let (id, len) = (rd::<u32>(e) as u16, rd::<u32>(e + 4));
        self.used_idx = self.used_idx.wrapping_add(1);
        // free the chain
        let mut d = id;
        for _ in 0..self.size {
            self.free.push(d);
            let flags = rd::<u16>(self.desc + d as usize * 16 + 12);
            if flags & DESC_NEXT == 0 {
                break;
            }
            d = rd::<u16>(self.desc + d as usize * 16 + 14);
        }
        Some((id, len))
    }
}

// ---------------------------------------------------------------- network
const NET_F_MAC: u64 = 1 << 5;
const NET_HDR: usize = 12;
const NET_BUF: usize = 2048;
const RX_N: usize = 64;
const TX_N: usize = 32;

struct NetCard {
    rx: Queue,
    tx: Queue,
    rx_buf: usize,
    tx_buf: usize,
    /// rx descriptor head -> buffer index
    rx_map: Vec<u16>,
    tx_next: usize,
    tx_busy: VecDeque<u16>,
    mac: [u8; 6],
}

impl NetCard {
    fn post_rx(&mut self, i: usize) {
        if let Some(head) = self.rx.post(&[(self.rx_buf + i * NET_BUF, NET_BUF as u32, true)]) {
            if self.rx_map.len() <= head as usize {
                self.rx_map.resize(head as usize + 1, 0);
            }
            self.rx_map[head as usize] = i as u16;
        }
    }
}

impl crate::net::Nic for NetCard {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn link_up(&self) -> bool {
        true
    }
    fn send(&mut self, frame: &[u8]) -> bool {
        while self.tx.take().is_some() {
            self.tx_busy.pop_front();
        }
        if frame.len() + NET_HDR > NET_BUF || self.tx_busy.len() >= TX_N {
            return false;
        }
        let b = self.tx_buf + self.tx_next * NET_BUF;
        self.tx_next = (self.tx_next + 1) % TX_N;
        unsafe {
            core::ptr::write_bytes(b as *mut u8, 0, NET_HDR);
            core::ptr::copy_nonoverlapping(frame.as_ptr(), (b + NET_HDR) as *mut u8, frame.len());
        }
        match self.tx.post(&[(b, (NET_HDR + frame.len()) as u32, false)]) {
            Some(h) => {
                self.tx_busy.push_back(h);
                self.tx.kick();
                true
            }
            None => false,
        }
    }
    fn recv(&mut self, f: &mut dyn FnMut(&[u8])) -> bool {
        let Some((head, len)) = self.rx.take() else { return false };
        let i = self.rx_map.get(head as usize).copied().unwrap_or(0) as usize;
        let b = self.rx_buf + i * NET_BUF;
        let len = (len as usize).min(NET_BUF);
        if len > NET_HDR {
            let frame = unsafe { core::slice::from_raw_parts((b + NET_HDR) as *const u8, len - NET_HDR) };
            f(frame);
        }
        self.post_rx(i);
        self.rx.kick();
        true
    }
}

#[derive(Default)]
pub struct VirtioNet {
    dev: Option<Device>,
    transport: Option<Transport>,
    summary: String,
}

impl Driver for VirtioNet {
    fn manifest(&self) -> &'static Manifest {
        &NET_MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.dev = super::pci::find(|d| d.vendor == 0x1AF4 && (d.device == 0x1000 || d.device == 0x1041)).into_iter().next();
        self.dev.is_some()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.vendor == 0x1AF4 && (d.device == 0x1000 || d.device == 0x1041)
    }
    fn start(&mut self) -> Result<(), String> {
        let d = self.dev.clone().ok_or("no device")?;
        let t = Transport::find(&d)?;
        let feat = t.start(NET_F_MAC)?;
        let mut mac = [0u8; 6];
        if feat & NET_F_MAC != 0 && t.device != 0 {
            for (k, m) in mac.iter_mut().enumerate() {
                *m = rd::<u8>(t.device + k);
            }
        } else {
            let r = crate::net::rng::u64().to_le_bytes();
            mac = [0x02, r[0], r[1], r[2], r[3], r[4]];
        }
        let rx = t.queue(0, RX_N as u16)?;
        let tx = t.queue(1, TX_N as u16)?;
        let mut card = NetCard { rx, tx, rx_buf: dma(RX_N * NET_BUF, 4096)?, tx_buf: dma(TX_N * NET_BUF, 4096)?, rx_map: Vec::new(), tx_next: 0, tx_busy: VecDeque::new(), mac };
        t.ready();
        for i in 0..(card.rx.size as usize).min(RX_N) {
            card.post_rx(i);
        }
        card.rx.kick();
        self.summary = format!("virtio-net {}", crate::net::fmt_mac(mac));
        crate::klog!("virtio: network card at {} ({})", d.location(), crate::net::fmt_mac(mac));
        crate::net::attach(NET_MANIFEST.id, String::from("Virtio network"), false, Box::new(card));
        self.transport = Some(t);
        Ok(())
    }
    fn stop(&mut self) {
        crate::net::detach(NET_MANIFEST.id);
        if let Some(t) = self.transport.take() {
            t.stop();
        }
    }
    fn details(&self) -> String {
        self.summary.clone()
    }
}

// ---------------------------------------------------------------- disks
const BLK_MAX: usize = 65536;

struct BlkDisk {
    q: Queue,
    hdr: usize,
    buf: usize,
    status: usize,
    sectors: u64,
    serial: String,
    index: usize,
}

impl BlkDisk {
    fn request(&mut self, write: bool, lba: u64, bytes: usize) -> Result<(), String> {
        wr::<u32>(self.hdr, if write { 1 } else { 0 });
        wr::<u32>(self.hdr + 4, 0);
        wr::<u64>(self.hdr + 8, lba);
        wr::<u8>(self.status, 0xFF);
        let head = self.q.post(&[(self.hdr, 16, false), (self.buf, bytes as u32, !write), (self.status, 1, true)]).ok_or("queue full")?;
        self.q.kick();
        let end = crate::time::uptime_ms() + 10_000;
        loop {
            if let Some((h, _)) = self.q.take() {
                if h == head {
                    break;
                }
            }
            if crate::time::uptime_ms() > end {
                return Err("virtio disk timed out".into());
            }
            crate::arch::spin_hint();
        }
        match rd::<u8>(self.status) {
            0 => Ok(()),
            s => Err(format!("virtio disk error {s}")),
        }
    }
}

impl BlockDevice for BlkDisk {
    fn info(&self) -> DiskInfo {
        DiskInfo { model: format!("Virtio disk {}", self.index), serial: self.serial.clone(), sectors: self.sectors, sector_size: 512, bus: Bus::Virtio, removable: false, write_protected: false, driver: BLK_MANIFEST.id }
    }
    fn read(&mut self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), String> {
        let mut done = 0usize;
        while done < count as usize {
            let n = (count as usize - done).min(BLK_MAX / 512);
            self.request(false, lba + done as u64, n * 512)?;
            unsafe { core::ptr::copy_nonoverlapping(self.buf as *const u8, buf.as_mut_ptr().add(done * 512), n * 512) };
            done += n;
        }
        Ok(())
    }
    fn write(&mut self, lba: u64, count: u32, buf: &[u8]) -> Result<(), String> {
        let mut done = 0usize;
        while done < count as usize {
            let n = (count as usize - done).min(BLK_MAX / 512);
            unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr().add(done * 512), self.buf as *mut u8, n * 512) };
            self.request(true, lba + done as u64, n * 512)?;
            done += n;
        }
        Ok(())
    }
    fn max_sectors(&self) -> u32 {
        (BLK_MAX / 512) as u32
    }
}

#[derive(Default)]
pub struct VirtioBlk {
    devs: Vec<Device>,
    transports: Vec<Transport>,
    summary: String,
}

impl Driver for VirtioBlk {
    fn manifest(&self) -> &'static Manifest {
        &BLK_MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.devs = super::pci::find(|d| d.vendor == 0x1AF4 && (d.device == 0x1001 || d.device == 0x1042));
        !self.devs.is_empty()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.vendor == 0x1AF4 && (d.device == 0x1001 || d.device == 0x1042)
    }
    fn start(&mut self) -> Result<(), String> {
        let mut n = 0;
        for (index, d) in self.devs.clone().into_iter().enumerate() {
            let r = (|| -> Result<(), String> {
                let t = Transport::find(&d)?;
                t.start(0)?;
                let sectors = if t.device != 0 { rd::<u64>(t.device) } else { 0 };
                let q = t.queue(0, 64)?;
                t.ready();
                let disk = BlkDisk { q, hdr: dma(16, 16)?, buf: dma(BLK_MAX, 4096)?, status: dma(16, 16)?, sectors, serial: format!("{}", d.location()), index };
                crate::klog!("virtio: disk at {} ({})", d.location(), crate::fs::human_size(sectors * 512));
                storage::register(Box::new(disk));
                self.transports.push(t);
                Ok(())
            })();
            match r {
                Ok(()) => n += 1,
                Err(e) => crate::klog!("virtio: disk at {}: {e}", d.location()),
            }
        }
        self.summary = format!("{n} disk(s)");
        if n == 0 {
            return Err("no virtio disk started".into());
        }
        Ok(())
    }
    fn stop(&mut self) {
        storage::unregister_driver(BLK_MANIFEST.id);
        for t in self.transports.drain(..) {
            t.stop();
        }
    }
    fn details(&self) -> String {
        self.summary.clone()
    }
}
