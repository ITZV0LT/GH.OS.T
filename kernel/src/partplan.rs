//! Partition changes planned by hand ("Edit partitions" in the installer): a disk's partitions
//! as they are, plus what the user wants different. Nothing touches the disk until [`Layout`]
//! is carried out, step by step, by the installation (install::Job).
//!
//! What can change: a partition gets smaller (from its end, files stay), one is deleted, new
//! ones are made in free space, and GH.OS.T gets a stretch of its own (its system partition and
//! its data partition). Partitions are never moved. GPT disks only; a disk with another table,
//! or none, can start over with a new, empty one.

use crate::fs::diskfs::Driver;
use crate::fs::human_size;
use crate::install;
use crate::storage::parted::{self, FsKind};
use crate::storage::{self, PartIo, volumes};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// On the disk now: its slot in the partition table.
    Existing { slot: usize },
    /// To be made, with this filesystem.
    New(FsKind),
    /// Where GH.OS.T goes (its system partition and its data partition).
    Ghost,
}

#[derive(Clone, Debug)]
pub struct Part {
    pub kind: Kind,
    /// First and last block, as planned.
    pub first: u64,
    pub last: u64,
    /// The last block it has now (existing partitions).
    pub was_last: u64,
    pub name: String,
    pub fs: String,
    /// Bytes of files in it, when GH.OS.T can tell.
    pub used: Option<u64>,
    /// The smallest it can get in bytes, or why it can't be made smaller.
    pub min: Result<u64, String>,
    /// What deleting it means beyond losing its files (a system starts from it...).
    pub caution: Option<&'static str>,
}

/// A stretch of the disk, in order: a partition (its index) or free space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seg {
    Part(usize),
    Free(u64, u64),
}

#[derive(Clone)]
pub struct Layout {
    pub disk_id: u32,
    pub name: String,
    pub ss: u64,
    align: u64,
    /// First and last usable block.
    lo: u64,
    hi: u64,
    /// The disk has a GPT now (its entries, to notice changes behind our back).
    table: Option<Vec<u8>>,
    /// Start over with a new, empty partition table.
    pub fresh: bool,
    pub parts: Vec<Part>,
    /// Existing partitions that go.
    pub gone: Vec<Part>,
    undo: Vec<(bool, Vec<Part>, Vec<Part>)>,
}

impl Layout {
    /// The disk as it is now.
    pub fn read(disk_id: u32) -> Option<Layout> {
        let (view, vols) = volumes::disks().into_iter().find(|(d, _)| d.id == disk_id)?;
        let disk = storage::disk(disk_id)?;
        let g = install::geometry(&disk);
        let mut l = Layout {
            disk_id,
            name: format!("{} {} ({})", view.bus.name(), view.model.trim(), human_size(view.bytes)),
            ss: g.ss,
            align: g.align,
            lo: 0,
            hi: 0,
            table: None,
            fresh: false,
            parts: Vec::new(),
            gone: Vec::new(),
            undo: Vec::new(),
        };
        let Some((entries, lo, hi, _)) = install::read_gpt(&disk, &g) else {
            // another kind of table (or none): shown as it is, and all it can do is start over
            l.whole_disk(&g);
            for v in &vols {
                l.parts.push(Part {
                    kind: Kind::Existing { slot: usize::MAX },
                    first: v.part.start_lba,
                    last: v.part.start_lba + v.part.sectors.max(1) - 1,
                    was_last: v.part.start_lba + v.part.sectors.max(1) - 1,
                    name: v.display_name(),
                    fs: v.fs_type.or(v.part.fs).unwrap_or("unknown").to_string(),
                    used: None,
                    min: Err(NO_GPT.into()),
                    caution: None,
                });
            }
            return Some(l);
        };
        (l.lo, l.hi) = (lo, hi);
        for slot in 0..128 {
            let e = &entries[slot * 128..slot * 128 + 128];
            if e[..16].iter().all(|&b| b == 0) {
                continue;
            }
            let n64 = |o: usize| u64::from_le_bytes(e[o..o + 8].try_into().unwrap());
            let (first, last) = (n64(32), n64(40));
            let units: Vec<u16> = e[56..128].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
            let v = vols.iter().find(|v| v.part.start_lba == first);
            let mut p = Part {
                kind: Kind::Existing { slot },
                first,
                last,
                was_last: last,
                name: v.map(|v| v.display_name()).unwrap_or_else(|| String::from_utf16_lossy(&units)),
                fs: v.and_then(|v| v.encryption().or(v.fs_type).or(v.part.fs)).unwrap_or("unknown").to_string(),
                used: None,
                min: Err("GH.OS.T doesn't know what's in it, so it can't make it smaller.".into()),
                caution: None,
            };
            if let Some(v) = v {
                p.caution = match v.part.type_name.as_str() {
                    "EFI System" => Some("The systems on this disk start from it."),
                    t if t.contains("Recovery") || t.contains("recovery") => Some("Windows repairs itself from it."),
                    _ => None,
                };
                p.min = shrink_limit(v, &mut p.used);
            }
            l.parts.push(p);
        }
        l.table = Some(entries);
        l.parts.sort_by_key(|p| p.first);
        Some(l)
    }

    fn whole_disk(&mut self, g: &install::Geometry) {
        let es = 128 * 128 / g.ss;
        self.lo = 2 + es;
        self.hi = g.sectors.saturating_sub(2 + es);
    }

    pub fn has_gpt(&self) -> bool {
        self.table.is_some() || self.fresh
    }

    pub fn changed(&self) -> bool {
        self.fresh || !self.gone.is_empty() || self.parts.iter().any(|p| p.last != p.was_last || !matches!(p.kind, Kind::Existing { .. }))
    }

    pub fn ghost(&self) -> Option<&Part> {
        self.parts.iter().find(|p| p.kind == Kind::Ghost)
    }

    pub fn size(&self, p: &Part) -> u64 {
        (p.last - p.first + 1) * self.ss
    }

    /// The disk from start to end. Free stretches under 1 MiB aren't worth showing.
    pub fn segs(&self) -> Vec<Seg> {
        let mut out = Vec::new();
        let mut cursor = self.lo;
        let mut order: Vec<usize> = (0..self.parts.len()).collect();
        order.sort_by_key(|&i| self.parts[i].first);
        for i in order {
            let p = &self.parts[i];
            self.free_between(cursor, p.first, &mut out);
            out.push(Seg::Part(i));
            cursor = cursor.max(p.last + 1);
        }
        self.free_between(cursor, self.hi + 1, &mut out);
        out
    }

    fn free_between(&self, from: u64, to: u64, out: &mut Vec<Seg>) {
        if !self.has_gpt() {
            return;
        }
        let first = from.next_multiple_of(self.align);
        let end = to / self.align * self.align;
        if end > first {
            out.push(Seg::Free(first, end - 1));
        }
    }

    fn save(&mut self) {
        self.undo.push((self.fresh, self.parts.clone(), self.gone.clone()));
        if self.undo.len() > 100 {
            self.undo.remove(0);
        }
    }

    /// Is that saved state the plan as it is now? (A size dragged back to where it was, or
    /// already at its limit, is not a step worth undoing.)
    fn is_now(&self, s: &(bool, Vec<Part>, Vec<Part>)) -> bool {
        let same = |a: &[Part], b: &[Part]| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.kind == b.kind && a.first == b.first && a.last == b.last);
        s.0 == self.fresh && same(&s.1, &self.parts) && same(&s.2, &self.gone)
    }

    pub fn can_undo(&self) -> bool {
        self.undo.iter().any(|s| !self.is_now(s))
    }

    /// Back to the last state that differs from the plan now.
    pub fn undo(&mut self) {
        while let Some(s) = self.undo.pop() {
            if !self.is_now(&s) {
                (self.fresh, self.parts, self.gone) = s;
                break;
            }
        }
    }

    /// Take a partition away: a planned one is forgotten, an existing one goes when the plan is
    /// carried out.
    pub fn remove(&mut self, i: usize) -> Result<(), String> {
        let p = self.parts.get(i).ok_or("no such partition")?.clone();
        if !self.has_gpt() {
            return Err(NO_GPT.into());
        }
        self.save();
        self.parts.remove(i);
        if matches!(p.kind, Kind::Existing { .. }) {
            self.gone.push(p);
        }
        Ok(())
    }

    /// Start over: a new partition table, everything on the disk goes.
    pub fn clear(&mut self) {
        self.save();
        self.fresh = true;
        let gone = core::mem::take(&mut self.parts);
        self.gone.extend(gone.into_iter().filter(|p| matches!(p.kind, Kind::Existing { .. })));
        if let Some(disk) = storage::disk(self.disk_id) {
            let g = install::geometry(&disk);
            self.whole_disk(&g);
        }
    }

    /// How small and how big partition `i` can be planned, in bytes.
    pub fn limits(&self, i: usize) -> Result<(u64, u64), String> {
        let p = &self.parts[i];
        match &p.kind {
            Kind::Existing { .. } => {
                let max = (p.was_last - p.first + 1) * self.ss;
                let min = p.min.clone()?;
                if min + MIB >= max {
                    return Err(format!("{} is full: there's nothing to take from it.", p.name));
                }
                Ok((min.next_multiple_of(MIB), max))
            }
            k => {
                // up to the next partition (or the end of the disk)
                let next = self.parts.iter().map(|q| q.first).filter(|&f| f > p.first).min().unwrap_or(self.hi + 1);
                let max = (next / self.align * self.align - p.first) * self.ss;
                Ok((min_size(k).min(max), max))
            }
        }
    }

    /// The step a size changes by, for partition `i`.
    pub fn step(&self, i: usize) -> u64 {
        let max = self.limits(i).map(|l| l.1).unwrap_or(GIB);
        match max {
            m if m > 256 * GIB => 8 * GIB,
            m if m > 64 * GIB => 4 * GIB,
            m if m > 8 * GIB => GIB,
            m if m > GIB => 128 * MIB,
            _ => 16 * MIB,
        }
    }

    /// Plan partition `i` at `bytes` (kept within its limits, on a megabyte boundary).
    pub fn resize(&mut self, i: usize, bytes: u64, first_of_drag: bool) -> Result<(), String> {
        let (min, max) = self.limits(i)?;
        let bytes = bytes.clamp(min, max);
        if first_of_drag {
            self.save();
        }
        let p = &self.parts[i];
        // full size keeps the exact end it has now
        let last = if bytes == max && matches!(p.kind, Kind::Existing { .. }) { p.was_last } else { ((p.first + bytes / self.ss) / self.align * self.align).max(p.first + self.align) - 1 };
        self.parts[i].last = last;
        Ok(())
    }

    /// A new partition (or GH.OS.T's place) at the start of a free stretch.
    pub fn create(&mut self, first: u64, last: u64, kind: Kind) -> Result<usize, String> {
        let room = (last - first + 1) * self.ss;
        let need = min_size(&kind);
        let what = match &kind {
            Kind::Ghost => "GH.OS.T".to_string(),
            Kind::New(k) => format!("{} partition", k.name()),
            _ => return Err("not a new partition".into()),
        };
        if room < need {
            return Err(format!("{what}: this free space is too small, it needs {}.", human_size(need)));
        }
        let taken: usize = self.parts.iter().map(|p| if p.kind == Kind::Ghost { 2 } else { 1 }).sum();
        if taken + 2 > 128 {
            return Err("this disk's partition table is full".into());
        }
        self.save();
        if kind == Kind::Ghost {
            self.parts.retain(|p| p.kind != Kind::Ghost); // it has one place
        }
        let (name, fs) = match &kind {
            Kind::New(k) => (String::new(), k.name().to_string()),
            _ => ("GH.OS.T".to_string(), "its own partitions".to_string()),
        };
        // (removing GH.OS.T's old place may have made this stretch longer: that stays free)
        self.parts.push(Part { kind, first, last, was_last: last, name, fs, used: None, min: Ok(need), caution: None });
        Ok(self.parts.len() - 1)
    }

    /// Everything that will change, in plain words.
    pub fn changes(&self) -> Vec<String> {
        let mut v = Vec::new();
        if self.fresh {
            v.push(match self.gone.len() {
                0 => "Make a new, empty partition table".to_string(),
                n => format!("Start over with an empty partition table: everything on the disk goes ({n} partition{})", if n == 1 { "" } else { "s" }),
            });
        } else {
            for p in &self.gone {
                v.push(format!("Delete {} ({}, {}) and everything in it", p.label(), p.fs, human_size((p.was_last - p.first + 1) * self.ss)));
            }
        }
        for p in &self.parts {
            match &p.kind {
                Kind::Existing { .. } if p.last != p.was_last => {
                    v.push(format!("Shrink {} from {} to {} (its files stay)", p.label(), human_size((p.was_last - p.first + 1) * self.ss), human_size(self.size(p))));
                }
                Kind::New(k) => v.push(format!("New {} partition of {}", k.name(), human_size(self.size(p)))),
                Kind::Ghost => v.push(format!("Install GH.OS.T in {}", human_size(self.size(p)))),
                _ => {}
            }
        }
        v
    }

    // ------------------------------------------------------------ carrying it out

    /// Is the disk still as it was when the plan was made?
    fn unchanged(&self) -> Result<(Vec<u8>, [u8; 16]), String> {
        let disk = storage::disk(self.disk_id).ok_or("the disk disappeared")?;
        let g = install::geometry(&disk);
        match (install::read_gpt(&disk, &g), &self.table) {
            (Some((e, _, _, guid)), Some(t)) if e == *t => Ok((e, guid)),
            (None, None) => Ok((vec![0u8; 128 * 128], install::random_guid())),
            _ => Err(format!("the partitions on {} changed since you planned this; go back and plan it again", self.name)),
        }
    }

    fn open(&self, p: &Part) -> Result<Driver, String> {
        let disk = storage::disk(self.disk_id).ok_or("the disk disappeared")?;
        let io = PartIo { disk, start: p.first * self.ss, len: (p.was_last - p.first + 1) * self.ss };
        let mut d = Driver::open(|| io.clone(), false)?;
        d.set_read_only(false);
        if let Some(why) = d.write_refusal() {
            return Err(format!("GH.OS.T can't change {}: {why}", p.label()));
        }
        Ok(d)
    }

    fn shrinking(&self) -> Vec<&Part> {
        self.parts.iter().filter(|p| matches!(p.kind, Kind::Existing { .. }) && p.last != p.was_last).collect()
    }

    /// First step: is everything still possible? (Nothing is written.)
    pub fn verify(&self) -> Result<(), String> {
        self.unchanged()?;
        for p in self.shrinking() {
            let mut d = self.open(p)?;
            let (_, _, min) = d.fs().shrink_info().ok_or_else(|| format!("GH.OS.T can't shrink {}", d.type_name()))??;
            if self.size(p) < min {
                return Err(format!("{} can only shrink to {}", p.label(), human_size(min)));
            }
        }
        Ok(())
    }

    /// Second: the filesystems get smaller, inside partitions that are still as big as before.
    pub fn shrink(&self, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
        for p in self.shrinking() {
            crate::klog!("partitions: shrinking {} to {}", p.label(), human_size(self.size(p)));
            let mut d = self.open(p)?;
            let got = d.fs().shrink(self.size(p), progress).ok_or("this filesystem can't be shrunk")??;
            if got > self.size(p) {
                return Err(format!("{} didn't get small enough", p.label()));
            }
        }
        storage::disk(self.disk_id).ok_or("the disk disappeared")?.lock().flush()
    }

    /// Third: the partition table, in one write. Returns GH.OS.T's system and data partitions
    /// (first, last, GUID, table slot) if it goes on this disk.
    pub fn write_table(&self) -> Result<Option<[(u64, u64, [u8; 16], u32); 2]>, String> {
        let (mut entries, mut guid) = self.unchanged()?;
        let disk = storage::disk(self.disk_id).ok_or("the disk disappeared")?;
        let g = install::geometry(&disk);
        if self.fresh {
            entries.fill(0);
            guid = install::random_guid();
            // both ends of the disk: no old table or filesystem signature lingers
            let z = vec![0u8; MIB as usize];
            let mut d = disk.lock();
            d.write_at(0, &z)?;
            d.write_at((g.sectors * g.ss).saturating_sub(MIB), &z)?;
        }
        for p in self.gone.iter().filter(|_| !self.fresh) {
            if let Kind::Existing { slot } = p.kind {
                entries[slot * 128..slot * 128 + 128].fill(0);
            }
        }
        for p in self.shrinking() {
            if let Kind::Existing { slot } = p.kind {
                entries[slot * 128 + 40..slot * 128 + 48].copy_from_slice(&p.last.to_le_bytes());
            }
        }
        let mut ghost = None;
        let mut starts = Vec::new();
        for p in &self.parts {
            let mut put = |ty: &str, first: u64, last: u64, name: &str| -> Result<(u64, u64, [u8; 16], u32), String> {
                let slot = (0..128).find(|i| entries[i * 128..i * 128 + 16].iter().all(|&b| b == 0)).ok_or("the partition table is full")?;
                let id = install::random_guid();
                install::set_entry(&mut entries, slot, ty, &id, first, last, name);
                starts.push(first);
                Ok((first, last, id, slot as u32 + 1))
            };
            match &p.kind {
                Kind::New(k) => {
                    put(k.gpt_type(), p.first, p.last, "Basic data partition")?;
                }
                Kind::Ghost => {
                    let esp_last = p.first + install::ESP_MIB * MIB / self.ss - 1;
                    let data_first = (esp_last + 1).next_multiple_of(self.align);
                    let esp = put(install::ESP_TYPE, p.first, esp_last, "GH.OS.T system")?;
                    let data = put(install::DATA_TYPE, data_first, p.last, "GH.OS.T data")?;
                    ghost = Some([esp, data]);
                }
                Kind::Existing { .. } => {}
            }
        }
        install::write_tables(&disk, &g, &entries, &guid)?;
        // what used to be there mustn't look like a filesystem in the new partitions
        let z = vec![0u8; 64 * 1024];
        for s in starts {
            disk.lock().write_at(s * self.ss, &z)?;
        }
        volumes::mark_dirty();
        Ok(ghost)
    }

    /// Fourth: filesystems on the new partitions (GH.OS.T's own are the installation's work).
    pub fn format_new(&self) -> Result<(), String> {
        for p in &self.parts {
            if let Kind::New(k) = p.kind {
                parted::format_region(self.disk_id, p.first, p.last - p.first + 1, k, &p.name).map_err(|e| format!("couldn't format the new {} partition: {e}", k.name()))?;
            }
        }
        Ok(())
    }
}

const NO_GPT: &str = "This disk has an older kind of partition table (or none). GH.OS.T starts from GPT disks: clear the disk to use it.";

impl Part {
    pub fn label(&self) -> String {
        match (&self.kind, self.name.is_empty()) {
            (_, false) => self.name.clone(),
            (Kind::New(k), true) => format!("New {} partition", k.name()),
            _ => "a partition without a name".to_string(),
        }
    }
}

/// The least a new partition needs.
fn min_size(k: &Kind) -> u64 {
    match k {
        Kind::Ghost => install::MIN_BYTES,
        Kind::New(FsKind::Fat32) => 64 * MIB,
        Kind::New(FsKind::ExFat) => 16 * MIB,
        _ => 64 * MIB,
    }
}

/// The smallest an existing partition can get (its files, and room to go on being used).
fn shrink_limit(v: &volumes::Volume, used: &mut Option<u64>) -> Result<u64, String> {
    if v.part.system {
        return Err("It belongs to a system and stays as it is (or goes).".into());
    }
    if let Some(e) = v.encryption() {
        return Err(match e {
            "BitLocker" => "It's encrypted with BitLocker. Turn that off in Windows first, then it can be made smaller.".into(),
            e => format!("It's encrypted ({e}); GH.OS.T can't make encrypted partitions smaller."),
        });
    }
    let Some(fs) = v.fs_type else { return Err("GH.OS.T doesn't know what's in it, so it can't make it smaller.".into()) };
    if let Some(why) = &v.write_refusal {
        return Err(why.clone());
    }
    let io = volumes::io(v).ok_or("The disk is gone.")?;
    let mut d = Driver::open(|| io.clone(), true)?;
    match d.fs().shrink_info() {
        None => Err(format!("GH.OS.T can't make {fs} partitions smaller yet.")),
        Some(Err(e)) => Err(format!("It can't be made smaller: {e}")),
        Some(Ok((size, u, min))) => {
            *used = Some(u);
            // a tenth of the files' size to spare, up to 1 GiB more on big partitions
            let spare = (size / 20).min(GIB);
            Ok(min.max(u + u / 10 + spare))
        }
    }
}
