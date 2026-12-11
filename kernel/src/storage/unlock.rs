//! Unlocked BitLocker volumes, as drives of their own: the plain volume inside (NTFS, exFAT or
//! FAT), read and written through the encryption, appears as a disk holding one volume and is
//! mounted like any other. Locking unmounts it and forgets the key.

use super::{volumes, BlockDevice, Bus, DiskInfo, PartIo};
use crate::fs::bitlocker::{self, BitLocker};
use crate::fs::fat::ByteIo;
use crate::fs::Vfs;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

struct CryptDisk {
    vol: BitLocker<PartIo>,
    name: String,
    serial: String,
    ss: u32,
}

impl BlockDevice for CryptDisk {
    fn info(&self) -> DiskInfo {
        DiskInfo {
            model: self.name.clone(),
            serial: self.serial.clone(),
            sectors: self.vol.size() / self.ss as u64,
            sector_size: self.ss,
            bus: Bus::Unlocked,
            removable: true,
            write_protected: false,
            driver: "bitlocker",
        }
    }
    fn read(&mut self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), String> {
        let ss = self.ss as u64;
        self.vol.read_at(lba * ss, &mut buf[..(count as u64 * ss) as usize])
    }
    fn write(&mut self, lba: u64, count: u32, buf: &[u8]) -> Result<(), String> {
        let ss = self.ss as u64;
        self.vol.write_at(lba * ss, &buf[..(count as u64 * ss) as usize])?;
        // this disk's cache writes here when a filesystem operation ends; the encrypted disk's
        // own cache must pass it on then too, or it waits there (and is lost if the power goes)
        self.vol.flush()
    }
    fn flush(&mut self) -> Result<(), String> {
        self.vol.flush()
    }
    fn max_sectors(&self) -> u32 {
        256
    }
}

/// Unlocked volumes: (the plain volume's disk id, the encrypted volume's id).
static UNLOCKED: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());

/// The disk an encrypted volume was unlocked as.
pub fn unlocked_disk(volume: &str) -> Option<u32> {
    UNLOCKED.lock().iter().find(|(_, v)| v == volume).map(|(d, _)| *d)
}

/// Unlock an encrypted volume with its password or recovery key ("" for a suspended one). Slow
/// on purpose: about a million SHA-256 rounds. Returns the new disk's id.
pub fn unlock(id: &str, secret: &str) -> Result<u32, String> {
    if let Some(d) = unlocked_disk(id) {
        return Ok(d);
    }
    let v = volumes::find(id).ok_or("That drive is gone.")?;
    let io = volumes::io(&v).ok_or("That drive is gone.")?;
    let vol = BitLocker::unlock(io, secret)?;
    let ss = vol.sector_size() as u32;
    crate::klog!("bitlocker: unlocked {} ({})", v.display_name(), bitlocker::method_name(vol.method()));
    let disk = super::register(Box::new(CryptDisk { vol, name: v.display_name(), serial: format!("bitlocker:{}", v.id), ss }));
    UNLOCKED.lock().push((disk, id.into()));
    Ok(disk)
}

/// Lock an unlocked volume again: unmounted, and its key forgotten.
pub fn lock(vfs: &mut Vfs, id: &str) -> Result<(), String> {
    let Some(disk) = unlocked_disk(id) else { return Ok(()) };
    for v in volumes::volumes().into_iter().filter(|v| v.disk_id == disk && v.mount.is_some()) {
        volumes::unmount(vfs, &v.id)?;
    }
    if let Some(d) = super::disk(disk) {
        let _ = d.lock().flush();
    }
    UNLOCKED.lock().retain(|(d, _)| *d != disk);
    super::unregister(disk);
    crate::klog!("bitlocker: locked {id}");
    Ok(())
}

/// The encrypted volume went away (its drive was unplugged): its unlocked disk goes too.
pub fn forget(id: &str) {
    if let Some(disk) = unlocked_disk(id) {
        UNLOCKED.lock().retain(|(d, _)| *d != disk);
        super::unregister(disk);
    }
}
