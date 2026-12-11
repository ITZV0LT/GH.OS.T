//! LVM logical volumes as drives: when a disk (or an unlocked encrypted volume) holds an LVM
//! physical volume, each logical volume GH.OS.T can map appears as a disk of its own, and goes
//! away with its physical volume.

use super::volumes::{self, Volume};
use super::{BlockDevice, Bus, DiskInfo, PartIo};
use crate::fs::fat::ByteIo;
use crate::fs::lvm::LvIo;
use crate::fs::Vfs;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

struct LvDisk {
    io: LvIo<PartIo>,
    name: String,
    serial: String,
}

impl BlockDevice for LvDisk {
    fn info(&self) -> DiskInfo {
        DiskInfo { model: self.name.clone(), serial: self.serial.clone(), sectors: self.io.size() / 512, sector_size: 512, bus: Bus::Lvm, removable: false, write_protected: false, driver: "lvm" }
    }
    fn read(&mut self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), String> {
        self.io.read_at(lba * 512, &mut buf[..count as usize * 512])
    }
    fn write(&mut self, lba: u64, count: u32, buf: &[u8]) -> Result<(), String> {
        self.io.write_at(lba * 512, &buf[..count as usize * 512])?;
        // pass it on to the physical volume's disk now (see unlock.rs)
        self.io.flush()
    }
    fn flush(&mut self) -> Result<(), String> {
        self.io.flush()
    }
    fn max_sectors(&self) -> u32 {
        256
    }
}

/// Started logical volumes: (their disk id, the physical volume's id, the LV's name).
static ACTIVE: Mutex<Vec<(u32, String, String)>> = Mutex::new(Vec::new());

/// Stop the logical volumes of these physical volumes, their filesystems unmounted first (before
/// the encrypted volume holding them is locked).
pub fn stop(vfs: &mut Vfs, pvs: &[String]) -> Result<(), String> {
    let disks: Vec<u32> = ACTIVE.lock().iter().filter(|(_, pv, _)| pvs.contains(pv)).map(|(d, _, _)| *d).collect();
    for d in &disks {
        for v in volumes::volumes().into_iter().filter(|v| v.disk_id == *d && v.mount.is_some()) {
            volumes::unmount(vfs, &v.id)?;
        }
        if let Some(x) = super::disk(*d) {
            let _ = x.lock().flush();
        }
    }
    ACTIVE.lock().retain(|(d, _, _)| !disks.contains(d));
    for d in disks {
        super::unregister(d);
    }
    Ok(())
}

/// After a rescan: start the logical volumes of physical volumes that appeared, stop those
/// whose physical volume is gone.
pub fn sync(found: &[Volume]) {
    let gone: Vec<u32> = ACTIVE.lock().iter().filter(|(_, pv, _)| !found.iter().any(|v| &v.id == pv && v.lvm.is_some())).map(|(d, _, _)| *d).collect();
    for d in gone {
        ACTIVE.lock().retain(|(x, _, _)| *x != d);
        super::unregister(d);
    }
    for v in found {
        let Some(Ok(g)) = &v.lvm else { continue };
        for lv in g.lvs.iter().filter(|l| l.refusal.is_none()) {
            if ACTIVE.lock().iter().any(|(_, pv, n)| pv == &v.id && n == &lv.name) {
                continue;
            }
            let Some(io) = volumes::io(v) else { continue };
            let Ok(io) = LvIo::new(io, lv) else { continue };
            let name = format!("{}/{}", g.name, lv.name);
            crate::klog!("lvm: {name} ({})", crate::fs::human_size(lv.size));
            let disk = super::register(Box::new(LvDisk { io, name, serial: format!("lvm:{}:{}", v.id, lv.name) }));
            ACTIVE.lock().push((disk, v.id.clone(), lv.name.clone()));
        }
    }
}
