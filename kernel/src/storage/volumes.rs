//! Volume manager: finds partitions on every disk, identifies filesystems, mounts and
//! unmounts them, remembers per-drive choices, and locates the boot volume for persistence.

use super::{Bus, PartIo};
use crate::fs::diskfs::{DiskMount, Driver, Shared};
use crate::fs::{Mount, Vfs};
use crate::partition::{self, Partition};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

#[derive(Clone)]
pub struct Volume {
    /// Stable id: disk serial/model + partition GUID or offset.
    pub id: String,
    pub disk_id: u32,
    pub disk_model: String,
    #[allow(dead_code)]
    pub bus: Bus,
    pub removable: bool,
    #[allow(dead_code)]
    pub scheme: &'static str,
    pub part: Partition,
    /// Filesystem we can mount ("FAT32", "exFAT", "ext4"...), if any.
    pub fs_type: Option<&'static str>,
    pub can_write: bool,
    /// Why GH.OS.T only reads this volume although it can write its filesystem (e.g. Windows
    /// didn't shut down fully).
    pub write_refusal: Option<String>,
    pub label: String,
    pub mount: Option<String>,
    pub read_only: bool,
    pub is_boot: bool,
    /// Encrypted with BitLocker: what protects it (unlock it to use what's inside).
    pub bitlocker: Option<crate::fs::bitlocker::Info>,
    /// Encrypted with LUKS (Linux).
    pub luks: Option<crate::fs::luks::Info>,
    /// An LVM physical volume: its volume group (whose logical volumes become drives).
    pub lvm: Option<Result<crate::fs::lvm::Group, String>>,
    /// Encrypted parts of its filesystem still locked (a Mac's FileVault volume): their names.
    pub locked: Vec<String>,
}

impl Volume {
    /// Encrypted, and what with ("BitLocker", "LUKS").
    pub fn encryption(&self) -> Option<&'static str> {
        if self.bitlocker.is_some() {
            Some("BitLocker")
        } else if self.luks.is_some() {
            Some("LUKS")
        } else {
            None
        }
    }
}

impl Volume {
    pub fn display_name(&self) -> String {
        if !self.label.is_empty() {
            self.label.clone()
        } else if let Some(n) = self.bitlocker.as_ref().and_then(|b| b.name()) {
            n
        } else if let Some(l) = self.luks.as_ref().filter(|l| !l.label.is_empty()) {
            l.label.clone()
        } else if self.part.type_name == "Whole disk" {
            // a volume filling its disk (an unlocked BitLocker volume, a superfloppy)
            self.disk_model.clone()
        } else if !self.part.name.is_empty() && !self.part.name.starts_with("type 0x") {
            self.part.name.clone()
        } else {
            format!("{} partition {}", self.disk_model, self.part.index)
        }
    }
}

pub struct DiskView {
    pub id: u32,
    pub model: String,
    pub bus: Bus,
    pub bytes: u64,
    pub sector_size: u32,
    pub scheme: &'static str,
    /// Room for new partitions: (first, last) LBA.
    pub free: Vec<(u64, u64)>,
    pub write_protected: bool,
}

struct State {
    volumes: Vec<Volume>,
    disks: Vec<DiskView>,
    open: Vec<(String, Shared)>,
}

static STATE: Mutex<State> = Mutex::new(State { volumes: Vec::new(), disks: Vec::new(), open: Vec::new() });
static DIRTY: AtomicBool = AtomicBool::new(true);
static BOOT_ID: Mutex<Option<String>> = Mutex::new(None);
static INSTALL_CFG: Mutex<Option<String>> = Mutex::new(None);

/// \GHOST\install.cfg from the boot volume (installed systems only).
pub fn set_install_cfg(cfg: Option<String>) {
    *INSTALL_CFG.lock() = cfg;
}

pub fn install_value(key: &str) -> Option<String> {
    let cfg = INSTALL_CFG.lock();
    cfg.as_ref()?.lines().find_map(|l| l.strip_prefix(&format!("{key}=")).map(|v| v.trim().to_string()))
}

pub fn mark_dirty() {
    DIRTY.store(true, Ordering::Relaxed);
}

pub fn is_dirty() -> bool {
    DIRTY.load(Ordering::Relaxed)
}

pub fn set_boot_id(id: Option<String>) {
    *BOOT_ID.lock() = id;
}

pub fn volumes() -> Vec<Volume> {
    STATE.lock().volumes.clone()
}

pub fn disks() -> Vec<(DiskView, Vec<Volume>)> {
    let st = STATE.lock();
    st.disks
        .iter()
        .map(|d| {
            let view = DiskView { id: d.id, model: d.model.clone(), bus: d.bus, bytes: d.bytes, sector_size: d.sector_size, scheme: d.scheme, free: d.free.clone(), write_protected: d.write_protected };
            (view, st.volumes.iter().filter(|v| v.disk_id == d.id).cloned().collect())
        })
        .collect()
}

pub fn find(id: &str) -> Option<Volume> {
    STATE.lock().volumes.iter().find(|v| v.id == id).cloned()
}

fn part_io(disk_id: u32, p: &Partition) -> Option<PartIo> {
    Some(PartIo { disk: super::disk(disk_id)?, start: p.byte_start(), len: p.byte_len() })
}

/// Byte access to a volume (for layers over it, like BitLocker).
pub fn io(v: &Volume) -> Option<PartIo> {
    part_io(v.disk_id, &v.part)
}

/// Re-read every disk. Returns (new volume ids, removed volume ids with their mount points).
pub fn rescan() -> (Vec<String>, Vec<(String, Option<String>)>) {
    DIRTY.store(false, Ordering::Relaxed);
    let boot_id = BOOT_ID.lock().clone();
    let mut found = Vec::new();
    let mut disk_views = Vec::new();
    for (disk_id, disk) in super::disks() {
        let info = disk.lock().info.clone();
        let mut read = |off: u64, len: usize| {
            let mut v = alloc::vec![0u8; len];
            let _ = disk.lock().read_at(off, &mut v);
            v
        };
        let (scheme, parts) = partition::parse_src(&mut partition::Src { read: &mut read, size: info.bytes(), ss: info.sector_size as u64 });
        let free = super::parted::free_ranges(&mut read, info.sectors, info.sector_size as u64, parts.is_empty());
        disk_views.push(DiskView { id: disk_id, model: info.model.clone(), bus: info.bus, bytes: info.bytes(), sector_size: info.sector_size, scheme, free, write_protected: info.write_protected });
        let disk_key = if info.serial.is_empty() { format!("{}-{}", info.model, info.sectors) } else { info.serial.clone() };
        for p in parts {
            let mut v = Volume {
                id: format!("{}:{}", disk_key.replace(' ', "_"), p.uuid),
                disk_id,
                disk_model: info.model.clone(),
                bus: info.bus,
                removable: info.removable,
                scheme,
                part: p,
                fs_type: None,
                can_write: false,
                write_refusal: None,
                label: String::new(),
                mount: None,
                read_only: true,
                is_boot: false,
                bitlocker: None,
                luks: None,
                lvm: None,
                locked: Vec::new(),
            };
            // BitLocker first: a BitLocker To Go stick also looks like a FAT drive (the small
            // volume holding its reader), which must not be mounted
            if let Some(mut io) = part_io(disk_id, &v.part) {
                v.bitlocker = crate::fs::bitlocker::probe(&mut io);
                if v.bitlocker.is_none() {
                    v.luks = crate::fs::luks::probe(&mut io);
                }
                if v.bitlocker.is_none() && v.luks.is_none() {
                    v.lvm = crate::fs::lvm::probe(&mut io);
                }
            }
            if v.bitlocker.is_some() || v.luks.is_some() || v.lvm.is_some() {
                found.push(v);
                continue;
            }
            if let Some(io) = part_io(disk_id, &v.part) {
                let disk_id2 = disk_id;
                let part2 = v.part.clone();
                let mk = move || part_io(disk_id2, &part2).unwrap_or(PartIo { disk: io.disk.clone(), start: 0, len: 0 });
                if let Ok(mut drv) = Driver::open(mk, true) {
                    if let Some((_, k)) = KEYS.lock().iter().find(|(i, _)| *i == v.id) {
                        drv.fs().set_keys(k);
                    }
                    v.locked = drv.fs().locked();
                    v.fs_type = Some(drv.type_name());
                    v.can_write = drv.can_write() && !info.write_protected;
                    v.write_refusal = drv.write_refusal();
                    v.label = drv.label();
                    if let Some(bid) = &boot_id {
                        if let Ok(d) = drv.fs().read("/GHOST/boot.id") {
                            v.is_boot = String::from_utf8_lossy(&d).trim() == bid;
                        }
                    }
                }
            }
            found.push(v);
        }
    }
    let mut st = STATE.lock();
    let added: Vec<String> = found.iter().filter(|v| !st.volumes.iter().any(|o| o.id == v.id)).map(|v| v.id.clone()).collect();
    let removed: Vec<(String, Option<String>)> =
        st.volumes.iter().filter(|o| !found.iter().any(|v| v.id == o.id)).map(|o| (o.id.clone(), o.mount.clone())).collect();
    // Keep mount state of volumes that are still present.
    for v in &mut found {
        if let Some(old) = st.volumes.iter().find(|o| o.id == v.id) {
            v.mount = old.mount.clone();
            v.read_only = old.read_only;
        }
    }
    for (id, _) in &removed {
        st.open.retain(|(i, _)| i != id);
    }
    st.volumes = found;
    st.disks = disk_views;
    drop(st);
    // unplugged encrypted drives take their unlocked volumes (and keys) with them
    for (id, _) in &removed {
        super::unlock::forget(id);
        KEYS.lock().retain(|(i, _)| i != id);
    }
    // LVM physical volumes' logical volumes come and go with them
    super::lvm::sync(&volumes());
    (added, removed)
}

fn mount_name(vfs: &Vfs, v: &Volume) -> String {
    let base: String = v
        .display_name()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .to_string();
    let base = if base.is_empty() { format!("disk{}p{}", v.disk_id, v.part.index) } else { base };
    let mut name = format!("/mnt/{base}");
    let mut n = 2;
    while vfs.mounts.iter().any(|m| m.point == name) {
        name = format!("/mnt/{base}-{n}");
        n += 1;
    }
    name
}

/// Keys of encrypted parts unlocked inside volumes' filesystems (APFS), by volume: every
/// driver opened on the volume gets them, until it's locked again or unplugged.
static KEYS: Mutex<Vec<(String, Vec<u8>)>> = Mutex::new(Vec::new());

/// A volume's filesystem driver, with what's been unlocked in it.
fn open_driver(v: &Volume, read_only: bool) -> Result<Driver, String> {
    let (disk_id, part) = (v.disk_id, v.part.clone());
    part_io(disk_id, &part).ok_or("disk is gone")?;
    let mut drv = Driver::open(move || part_io(disk_id, &part).unwrap(), read_only)?;
    if let Some((_, k)) = KEYS.lock().iter().find(|(i, _)| *i == v.id) {
        drv.fs().set_keys(k);
    }
    Ok(drv)
}

/// Something inside this volume's filesystem was unlocked (and can be locked again).
pub fn unlocked_inside(id: &str) -> bool {
    KEYS.lock().iter().any(|(i, _)| i == id)
}

/// Unlock the encrypted parts of a volume's filesystem (a Mac drive's FileVault volume) with a
/// password, and open the volume (read-only unless it was open for writing already). Returns
/// where it's mounted.
pub fn unlock_inside(vfs: &mut Vfs, id: &str, secret: &str) -> Result<String, String> {
    let v = find(id).ok_or("That drive is gone.")?;
    let shared = STATE.lock().open.iter().find(|(i, _)| *i == id).map(|(_, s)| s.clone());
    let unlock = |d: &mut Driver| -> Result<(Vec<u8>, Vec<String>), String> {
        d.fs().unlock(secret).unwrap_or_else(|| Err("Nothing on this drive takes a password.".into()))?;
        Ok((d.fs().keys(), d.fs().locked()))
    };
    // a mounted volume is unlocked in its own driver: its files appear where it's mounted
    let (keys, locked) = match &shared {
        Some(s) => unlock(&mut *crate::task::lock(&s))?,
        None => unlock(&mut open_driver(&v, true)?)?,
    };
    {
        let mut k = KEYS.lock();
        k.retain(|(i, _)| i != id);
        k.push((id.into(), keys));
    }
    if let Some(x) = STATE.lock().volumes.iter_mut().find(|x| x.id == id) {
        x.locked = locked;
    }
    vfs.version += 1;
    crate::klog!("unlock: unlocked inside {}", v.display_name());
    match v.mount {
        Some(m) => Ok(m),
        None => mount(vfs, id, false),
    }
}

/// Lock it again: unmounted, and the keys forgotten.
pub fn lock_inside(vfs: &mut Vfs, id: &str) -> Result<(), String> {
    let v = find(id).ok_or("That drive is gone.")?;
    if v.mount.is_some() {
        unmount(vfs, id)?;
    }
    KEYS.lock().retain(|(i, _)| i != id);
    let locked = open_driver(&v, true).map(|mut d| d.fs().locked()).unwrap_or_default();
    if let Some(x) = STATE.lock().volumes.iter_mut().find(|x| x.id == id) {
        x.locked = locked;
    }
    crate::klog!("unlock: locked {} again", v.display_name());
    Ok(())
}

fn open_shared(v: &Volume, read_only: bool) -> Result<Shared, String> {
    // (STATE is let go before waiting for the driver: a task holding it may need STATE)
    let open = STATE.lock().open.iter().find(|(i, _)| *i == v.id).map(|(_, s)| s.clone());
    if let Some(s) = open {
        crate::task::lock(&s).set_read_only(read_only);
        return Ok(s);
    }
    let drv = open_driver(v, read_only)?;
    let shared = Arc::new(Mutex::new(drv));
    STATE.lock().open.push((v.id.clone(), shared.clone()));
    Ok(shared)
}

/// Whether a volume's driver is open (mounted, or holding GH.OS.T's home and settings).
pub fn in_use(id: &str) -> bool {
    STATE.lock().open.iter().any(|(i, _)| i == id)
}

/// Whether GH.OS.T keeps its home and settings on this volume.
pub fn is_data_drive(v: &Volume) -> bool {
    install_value("data").is_some_and(|d| d.trim().eq_ignore_ascii_case(&v.part.uuid))
}

/// Do something with a volume's filesystem, mounted or not: through the driver it's mounted
/// with (two drivers writing one volume would each go by their own idea of what's free), or
/// one opened for this. With `write`, writing is on meanwhile, or this fails with why not.
pub fn with_fs<R>(id: &str, write: bool, f: impl FnOnce(&mut dyn crate::fs::diskfs::Fs) -> Result<R, String>) -> Result<R, String> {
    let v = find(id).ok_or("the drive disappeared")?;
    let open = STATE.lock().open.iter().find(|(i, _)| i == id).map(|(_, s)| s.clone());
    let run = |d: &mut Driver| -> Result<R, String> {
        if !write {
            return f(d.fs());
        }
        let was = d.writable();
        d.set_read_only(false);
        if !d.writable() {
            return Err(format!("GH.OS.T can't write to {}: {}", v.display_name(), d.write_refusal().unwrap_or_else(|| "it's read-only".into())));
        }
        let r = f(d.fs());
        d.set_read_only(!was);
        r
    };
    let r = match open {
        Some(s) => run(&mut crate::task::lock(&s)),
        None => run(&mut open_driver(&v, !write)?),
    };
    if write {
        if let Some(d) = super::disk(v.disk_id) {
            d.lock().flush()?;
        }
    }
    r
}

/// Mount a volume at /mnt/<name>. Write access only if requested *and* the driver supports it.
pub fn mount(vfs: &mut Vfs, id: &str, want_write: bool) -> Result<String, String> {
    let v = find(id).ok_or("volume not found")?;
    if let Some(m) = &v.mount {
        return Ok(m.clone());
    }
    let fs_type = v.fs_type.ok_or_else(|| format!("{} isn't supported yet", v.part.fs.unwrap_or("This filesystem")))?;
    let read_only = !(want_write && v.can_write);
    let shared = open_shared(&v, read_only)?;
    let point = mount_name(vfs, &v);
    vfs.mkdir_all("/mnt");
    vfs.mounts.push(Mount { point: point.clone(), label: v.display_name(), fs: Box::new(DiskMount { fs: shared, prefix: String::new(), type_name: fs_type }) });
    vfs.version += 1;
    let mut st = STATE.lock();
    if let Some(x) = st.volumes.iter_mut().find(|x| x.id == id) {
        x.mount = Some(point.clone());
        x.read_only = read_only;
    }
    crate::klog!("mount: {} ({fs_type}) at {point} {}", v.display_name(), if read_only { "read-only" } else { "read-write" });
    Ok(point)
}

/// Mount a sub-directory of an already-opened volume somewhere else (used for persistence).
pub fn mount_subdir(vfs: &mut Vfs, id: &str, prefix: &str, point: &str) -> Result<(), String> {
    let v = find(id).ok_or("volume not found")?;
    let shared = open_shared(&v, false)?;
    {
        let mut d = crate::task::lock(&shared);
        let f = d.fs();
        let mut cur = String::new();
        for part in prefix.split('/').filter(|s| !s.is_empty()) {
            cur.push('/');
            cur.push_str(part);
            if f.stat(&cur).is_err() {
                f.mkdir(&cur)?;
            }
        }
    }
    vfs.mounts.push(Mount { point: point.into(), label: format!("{} {}", v.display_name(), prefix), fs: Box::new(DiskMount { fs: shared, prefix: prefix.into(), type_name: v.fs_type.unwrap_or("FAT") }) });
    vfs.version += 1;
    Ok(())
}

/// Unmount everything backed by a volume and flush its disk.
pub fn unmount(vfs: &mut Vfs, id: &str) -> Result<(), String> {
    let v = find(id).ok_or("volume not found")?;
    let shared = STATE.lock().open.iter().find(|(i, _)| *i == id).map(|(_, s)| s.clone());
    // disk images stored on this volume are detached first
    if let Some(s) = &shared {
        for img in super::image::backed_by(Arc::as_ptr(s) as usize) {
            for iv in volumes().into_iter().filter(|x| x.disk_id == img && x.mount.is_some()) {
                let _ = unmount(vfs, &iv.id);
            }
            super::image::detach(img);
        }
    }
    if let Some(s) = &shared {
        vfs.mounts.retain(|m| !m.fs_ptr_eq(s));
    } else if let Some(m) = &v.mount {
        vfs.mounts.retain(|x| x.point != *m);
    }
    vfs.version += 1;
    if let Some(d) = super::disk(v.disk_id) {
        let _ = d.lock().flush();
    }
    let mut st = STATE.lock();
    st.open.retain(|(i, _)| i != id);
    if let Some(x) = st.volumes.iter_mut().find(|x| x.id == id) {
        x.mount = None;
    }
    crate::klog!("unmount: {}", v.display_name());
    Ok(())
}

/// Filesystems GH.OS.T can check (and the ones it can also repair).
pub fn can_check(fs_type: &str) -> bool {
    matches!(fs_type, "exFAT" | "NTFS" | "ext4" | "ext3" | "ext2")
}

pub fn can_repair(fs_type: &str) -> bool {
    matches!(fs_type, "exFAT" | "ext4" | "ext3" | "ext2")
}

/// Check a volume for problems; with `fix`, repair them. A mounted volume is unmounted for a
/// repair and mounted again afterwards (read-write, if that's allowed now).
pub fn check(vfs: &mut Vfs, id: &str, fix: bool) -> Result<crate::fs::fat::Checked, String> {
    let v = find(id).ok_or("volume not found")?;
    if fix && v.is_boot {
        return Err("GH.OS.T is running from this drive, so it can't repair it.".into());
    }
    let mounted = v.mount.is_some();
    if fix && mounted {
        unmount(vfs, id)?;
    }
    let shared = STATE.lock().open.iter().find(|(i, _)| *i == id).map(|(_, s)| s.clone());
    let r = match shared {
        // a mounted volume is checked through its own driver (it knows about files in use)
        Some(s) if !fix => crate::task::lock(&s).fs().check(false),
        _ => {
            let mut drv = open_driver(&v, true)?;
            let r = drv.fs().check(fix);
            if let Some(d) = super::disk(v.disk_id) {
                let _ = d.lock().flush();
            }
            r
        }
    };
    if fix {
        mark_dirty();
        if mounted {
            let _ = mount(vfs, id, true);
        }
    }
    r.unwrap_or_else(|| Err(format!("GH.OS.T can't check {} drives yet.", v.fs_type.unwrap_or("these"))))
}

/// Flush every disk (before shutdown/restart).
pub fn flush_all() {
    for (_, d) in super::disks() {
        let _ = d.lock().flush();
    }
}

// ---------------------------------------------------------------- remembered choices

pub const DRIVES_CONF: &str = "/system/config/drives.conf";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    Open,
    ReadOnly,
    Ignore,
}

pub fn remembered(vfs: &Vfs, id: &str) -> Option<Choice> {
    let text = vfs.read_string(DRIVES_CONF).ok()?;
    for line in text.lines() {
        if let Some((k, v)) = line.rsplit_once('=') {
            if k.trim() == id {
                return match v.trim() {
                    "open" => Some(Choice::Open),
                    "ro" => Some(Choice::ReadOnly),
                    "ignore" => Some(Choice::Ignore),
                    _ => None,
                };
            }
        }
    }
    None
}

pub fn remember(vfs: &mut Vfs, id: &str, c: Choice) {
    let text = vfs.read_string(DRIVES_CONF).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().filter(|l| l.rsplit_once('=').map(|(k, _)| k.trim() != id).unwrap_or(true)).map(|l| l.to_string()).collect();
    let v = match c {
        Choice::Open => "open",
        Choice::ReadOnly => "ro",
        Choice::Ignore => "ignore",
    };
    lines.push(format!("{id}={v}"));
    let _ = vfs.write(DRIVES_CONF, lines.join("\n").as_bytes());
}
