//! Removing Windows: the installer's "Replace Windows" and Disk Manager's "Remove Windows".
//!
//! 1. [`find_items`] lists what on the Windows drive is the user's (each profile's Desktop,
//!    Documents, Downloads, Pictures, Music, Videos, OneDrive, their other files, folders of
//!    their own at the top of the drive) with sizes from one pass over the volume.
//! 2. [`move_kept`] moves what they ticked into GH.OS.T's home when the drive becomes GH.OS.T's
//!    data drive (a rename on the same volume: instant, no room needed); otherwise it stays
//!    where it is.
//! 3. [`what_goes`] + the filesystem's `remove_trees` delete everything else in one go: the
//!    Windows folder, programs, ProgramData, the page and hibernation files, restore points.
//! 4. [`clean_esp`], [`crate::bootmgr::remove_windows`] and [`drop_recovery`] take away Windows'
//!    start files, its boot menu entries and its recovery partition (C: grows into that space
//!    when it's right after it).
//!
//! What's kept is never inside what's deleted: a folder that can't be moved stays where it is
//! and is left out of the deletion.

use crate::fs::diskfs::Fs;
use crate::storage::{self, volumes};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// What only Windows puts at the top of its drive (lowercase): deleted without asking. All
/// else is listed, so nothing that could be the user's goes unseen.
const SYSTEM_TOPS: &[&str] = &[
    "windows", "program files", "program files (x86)", "programdata", "perflogs", "recovery", "$recycle.bin", "system volume information",
    "$winreagent", "$windows.~bt", "$windows.~ws", "$windows.~ls", "$sysreset", "$getcurrent", "config.msi", "msocache", "onedrivetemp",
    "documents and settings", "hiberfil.sys", "pagefile.sys", "swapfile.sys", "dumpstack.log", "dumpstack.log.tmp", "bootmgr", "bootnxt",
    "bootsect.bak", "$winre_backup_partition.marker", "users",
];
/// Folders there that are usually Windows' or the PC maker's, but may hold the user's files
/// (Windows.old: the documents of a Windows before this one): listed, not ticked.
const USUALLY_SYSTEM_TOPS: &[&str] = &["windows.old", "esd", "boot", "intel", "amd", "nvidia", "drivers", "swsetup", "dell", "hp", "$av_asw"];
/// Accounts Windows makes for itself (lowercase).
const SYSTEM_PROFILES: &[&str] = &["default", "default user", "all users", "defaultuser0", "defaultuser100000", "wdagutilityaccount", "desktop.ini"];
/// Links and lists Windows keeps in a profile (lowercase); the links lead into AppData and
/// Documents. (AppData itself is listed: game saves and mail live there.)
const PROFILE_SYSTEM: &[&str] = &[
    "application data", "cookies", "local settings", "my documents", "nethood", "printhood", "recent", "sendto", "start menu", "templates",
    "desktop.ini",
];
/// A profile's folders that GH.OS.T's home has too.
const HOME_FOLDERS: &[&str] = &["Desktop", "Documents", "Downloads", "Pictures", "Music", "Videos"];
pub const HOME: &str = "/GHOST/home";
const OTHER: &str = "Other files";

/// Something of the user's on the Windows drive.
#[derive(Clone, Debug)]
pub struct Item {
    /// "Documents", "OneDrive", "Other files", "Games (a folder on the drive)"...
    pub label: String,
    /// The Windows account it belongs to ("" for things at the top of the drive).
    pub owner: String,
    /// Its paths on the volume (several for "Other files").
    pub paths: Vec<String>,
    pub bytes: u64,
    pub files: u64,
    /// Files whose contents are only in OneDrive's cloud (they can't come along).
    pub online_only: u64,
    pub keep: bool,
    /// Where it goes in GH.OS.T's home (None: it stays where it is). For several paths, the
    /// folder they go into.
    pub dest: Option<String>,
}

impl Item {
    /// "→ Documents", "→ From Windows\Royce", "stays where it is".
    pub fn where_to(&self) -> String {
        match &self.dest {
            Some(d) => {
                let rel = d.strip_prefix(HOME).unwrap_or(d).trim_start_matches('/');
                if rel.is_empty() { "into your home".into() } else { format!("into home\\{}", rel.replace('/', "\\")) }
            }
            None => "stays where it is".into(),
        }
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether a filesystem holds a Windows installation.
pub fn has_windows(fs: &mut dyn Fs) -> bool {
    ["/Windows/System32/config/SYSTEM", "/Windows/System32/ntoskrnl.exe"].iter().any(|p| fs.stat(p).is_ok())
}

/// Another drive that has Windows on it, or may (BitLocker, on a disk inside the PC): the start
/// files, boot menu entries and recovery partition may be its too, so they stay then.
pub fn other_windows(id: &str) -> Option<String> {
    volumes::volumes()
        .iter()
        .filter(|v| v.id != id && !v.part.system)
        .find(|v| {
            (v.bitlocker.is_some() && !v.removable && storage::unlock::unlocked_disk(&v.id).is_none())
                || (v.fs_type == Some("NTFS") && volumes::with_fs(&v.id, false, |fs| Ok(has_windows(fs))).unwrap_or(false))
        })
        .map(|v| format!("{} on {}", v.display_name(), v.disk_model.trim()))
}

/// Everything of the user's, with sizes (`progress`: records looked at, of all). `into_home`:
/// the drive becomes GH.OS.T's data drive, so kept profile folders move into the home.
pub fn find_items(fs: &mut dyn Fs, into_home: bool, progress: &mut dyn FnMut(u64, u64)) -> Result<Vec<Item>, String> {
    let mut items: Vec<Item> = Vec::new();
    let mut add = |label: String, owner: &str, paths: Vec<String>, keep: bool| {
        if !paths.is_empty() {
            items.push(Item { label, owner: owner.to_string(), paths, bytes: 0, files: 0, online_only: 0, keep, dest: None });
        }
    };
    let mut top_files: Vec<String> = Vec::new();
    for e in fs.list("/")? {
        let l = e.name.to_ascii_lowercase();
        if SYSTEM_TOPS.contains(&l.as_str()) || l == "ghost" {
            continue;
        }
        if e.is_dir {
            add(format!("{} (a folder on the drive)", e.name), "", Vec::from([join("/", &e.name)]), !USUALLY_SYSTEM_TOPS.contains(&l.as_str()));
        } else {
            top_files.push(join("/", &e.name));
        }
    }
    add("Files at the top of the drive".into(), "", top_files, true);
    // (a folder that can't be read stops this: what isn't listed would be deleted unseen)
    let users = match fs.stat("/Users") {
        Ok(_) => fs.list("/Users").map_err(|e| format!("the Users folder can't be read ({e})"))?,
        Err(_) => Vec::new(),
    };
    add("Files in the Users folder".into(), "", users.iter().filter(|u| !u.is_dir && !u.name.eq_ignore_ascii_case("desktop.ini")).map(|u| join("/Users", &u.name)).collect(), true);
    for p in users.iter().filter(|p| p.is_dir && !SYSTEM_PROFILES.contains(&p.name.to_ascii_lowercase().as_str())) {
        let dir = join("/Users", &p.name);
        let mut other: Vec<String> = Vec::new();
        let mut appdata: Vec<String> = Vec::new();
        for e in fs.list(&dir).map_err(|e| format!("{}'s folder can't be read ({e})", p.name))? {
            let l = e.name.to_ascii_lowercase();
            if PROFILE_SYSTEM.contains(&l.as_str()) || (l.starts_with("ntuser") && !e.is_dir) {
                continue;
            }
            let path = join(&dir, &e.name);
            if let Some(f) = HOME_FOLDERS.iter().find(|f| f.eq_ignore_ascii_case(&e.name)).filter(|_| e.is_dir) {
                add(f.to_string(), &p.name, Vec::from([path]), true);
            } else if e.is_dir && (l.starts_with("onedrive") || l == "saved games") {
                add(e.name.clone(), &p.name, Vec::from([path]), true);
            } else if l == "appdata" {
                appdata.push(path);
            } else {
                other.push(path);
            }
        }
        add(OTHER.into(), &p.name, other, true);
        add("AppData: programs' settings, some mail and game saves".into(), &p.name, appdata, false);
    }
    // sizes: one pass over the volume for all of them
    let all: Vec<String> = items.iter().flat_map(|i| i.paths.iter().cloned()).collect();
    let sizes = fs.tree_sizes(&all, progress).ok_or("GH.OS.T can only look inside NTFS drives for this")??;
    let mut k = 0;
    for it in &mut items {
        for _ in 0..it.paths.len() {
            let (b, f, o) = sizes[k];
            it.bytes += b;
            it.files += f;
            it.online_only += o;
            k += 1;
        }
    }
    items.retain(|i| i.files > 0 || i.bytes > 0);
    if into_home {
        // the account with the most files is "you": its folders go straight into the home
        let mut owners: Vec<(String, u64)> = Vec::new();
        for i in items.iter().filter(|i| !i.owner.is_empty() && !i.owner.eq_ignore_ascii_case("public")) {
            // (AppData doesn't count: it's the biggest folder of accounts nobody uses, too)
            if !i.keep {
                continue;
            }
            match owners.iter_mut().find(|(o, _)| *o == i.owner) {
                Some(e) => e.1 += i.bytes,
                None => owners.push((i.owner.clone(), i.bytes)),
            }
        }
        let main = owners.iter().max_by_key(|o| o.1).map(|o| o.0.clone()).unwrap_or_default();
        for i in &mut items {
            if i.owner.is_empty() {
                continue; // folders at the top of the drive stay there
            }
            i.dest = Some(if i.owner == main && HOME_FOLDERS.contains(&i.label.as_str()) {
                format!("{HOME}/{}", i.label)
            } else if i.label == OTHER {
                format!("{HOME}/From Windows/{}", i.owner)
            } else {
                format!("{HOME}/From Windows/{}/{}", i.owner, base(&i.paths[0]))
            });
        }
    }
    Ok(items)
}

fn mkdirs(fs: &mut dyn Fs, path: &str) -> Result<(), String> {
    let mut cur = String::new();
    for p in path.split('/').filter(|s| !s.is_empty()) {
        cur.push('/');
        cur.push_str(p);
        if fs.stat(&cur).is_err() {
            fs.mkdir(&cur)?;
        }
    }
    Ok(())
}

/// A name in `dir` that isn't taken: "x", "x (from Windows)", "x (from Windows 2)"...
fn free_name(fs: &mut dyn Fs, dir: &str, name: &str) -> String {
    if fs.stat(&join(dir, name)).is_err() {
        return join(dir, name);
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for k in 1..1000 {
        let n = if k == 1 { format!("{stem} (from Windows){ext}") } else { format!("{stem} (from Windows {k}){ext}") };
        if fs.stat(&join(dir, &n)).is_err() {
            return join(dir, &n);
        }
    }
    join(dir, name)
}

/// Move `src` to `dst`: a rename, or (when `dst` is a folder already) its entries one by one.
/// What couldn't be moved is added to `stuck` (it stays, and is kept where it is).
fn merge(fs: &mut dyn Fs, src: &str, dst: &str, stuck: &mut Vec<String>, depth: u32) {
    let Ok(s) = fs.stat(src) else { return };
    if mkdirs(fs, parent(dst)).is_err() {
        stuck.push(src.to_string());
        return;
    }
    match fs.stat(dst) {
        Err(_) => {
            if fs.rename(src, dst).is_err() {
                stuck.push(src.to_string());
            }
        }
        Ok(d) if d.is_dir && s.is_dir && depth < 32 => {
            let Ok(children) = fs.list(src) else {
                stuck.push(src.to_string());
                return;
            };
            for c in children {
                merge(fs, &join(src, &c.name), &join(dst, &c.name), stuck, depth + 1);
            }
        }
        Ok(_) => {
            let to = free_name(fs, parent(dst), base(dst));
            if fs.rename(src, &to).is_err() {
                stuck.push(src.to_string());
            }
        }
    }
}

/// Move the kept items that have a place in GH.OS.T's home there. Returns the paths that
/// couldn't be moved (they must be kept where they are).
pub fn move_kept(fs: &mut dyn Fs, items: &[Item]) -> Vec<String> {
    let mut stuck = Vec::new();
    for it in items.iter().filter(|i| i.keep) {
        let Some(dest) = &it.dest else { continue };
        if it.label != OTHER {
            merge(fs, &it.paths[0], dest, &mut stuck, 0);
        } else {
            for p in &it.paths {
                merge(fs, p, &join(dest, base(p)), &mut stuck, 0);
            }
        }
        crate::klog!("winremove: {} of {} moved {}", it.label, if it.owner.is_empty() { "the drive" } else { &it.owner }, it.where_to());
    }
    stuck
}

/// What stays: GH.OS.T's folder, kept items that stay where they are, and what couldn't move.
pub fn keep_paths(items: &[Item], stuck: &[String]) -> Vec<String> {
    let mut keep: Vec<String> = Vec::from([String::from("/GHOST")]);
    for it in items.iter().filter(|i| i.keep && i.dest.is_none()) {
        keep.extend(it.paths.iter().cloned());
    }
    keep.extend(stuck.iter().cloned());
    keep
}

/// What to delete: everything on the drive but `keep` (and the folders that lead to it), as
/// the fewest whole trees.
pub fn what_goes(fs: &mut dyn Fs, keep: &[String]) -> Result<Vec<String>, String> {
    let lower: Vec<String> = keep.iter().map(|k| k.to_ascii_lowercase()).collect();
    let mut out = Vec::new();
    fn walk(fs: &mut dyn Fs, dir: &str, keep: &[String], out: &mut Vec<String>, depth: u32) -> Result<(), String> {
        for e in fs.list(dir)? {
            let path = join(dir, &e.name);
            let l = path.to_ascii_lowercase();
            if keep.iter().any(|k| *k == l) {
                continue;
            }
            if e.is_dir && depth < 64 && keep.iter().any(|k| k.starts_with(&l) && k.as_bytes().get(l.len()) == Some(&b'/')) {
                walk(fs, &path, keep, out, depth + 1)?;
            } else {
                out.push(path);
            }
        }
        Ok(())
    }
    walk(fs, "/", &lower, &mut out, 0)?;
    Ok(out)
}

/// Delete a folder and everything in it, one entry at a time (small trees on FAT).
pub fn remove_all(fs: &mut dyn Fs, path: &str) -> Result<(), String> {
    let Ok(st) = fs.stat(path) else { return Ok(()) };
    if st.is_dir {
        for e in fs.list(path)? {
            remove_all(fs, &join(path, &e.name))?;
        }
    }
    fs.remove(path)
}

/// Take Windows' start files off an EFI system partition. The firmware's fallback file, when
/// it was Windows' loader, goes too; if GH.OS.T starts from this partition (\EFI\GHOST), its
/// loader takes that place.
pub fn clean_esp(fat: &mut dyn Fs) -> Result<Vec<String>, String> {
    const FALLBACK: &str = "/EFI/BOOT/BOOTX64.EFI";
    let mut log = Vec::new();
    let windows = fat.read("/EFI/Microsoft/Boot/bootmgfw.efi").ok();
    let ghost = fat.read("/EFI/GHOST/ghost.efi").ok();
    if let (None, Ok(f)) = (&ghost, fat.read(FALLBACK)) {
        // Windows' loader: the same file, or one that says Microsoft made it (its version
        // information; a Linux shim only has Microsoft's name in its signature, as ASCII)
        let maker: Vec<u8> = "Microsoft Corporation".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        if windows.as_ref() == Some(&f) || f.windows(maker.len()).any(|w| w == &maker[..]) {
            fat.remove(FALLBACK)?;
            log.push("Windows' fallback start file deleted".to_string());
        }
    }
    if fat.stat("/EFI/Microsoft").is_ok() {
        remove_all(fat, "/EFI/Microsoft")?;
        log.push("Windows' start files deleted from the EFI system partition".to_string());
    }
    // (after Windows' files, which make room for it: these partitions are small)
    if let Some(g) = ghost {
        mkdirs(fat, "/EFI/BOOT")?;
        fat.write(FALLBACK, &g)?;
        log.push("the firmware's fallback start file is GH.OS.T now".to_string());
    }
    Ok(log)
}

pub const RECOVERY_TYPE: &str = "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC";
pub const MSR_TYPE: &str = "E3C9E316-0B5C-4DB8-817D-F92DF00215AE";

/// Windows' recovery partitions on a disk: (first block, blocks, bytes).
pub fn recovery_partitions(disk_id: u32) -> Vec<(u64, u64, u64)> {
    let Some(disk) = storage::disk(disk_id) else { return Vec::new() };
    let g = crate::install::geometry(&disk);
    let Some((entries, _, _, _)) = crate::install::read_gpt(&disk, &g) else { return Vec::new() };
    let re = crate::install::guid_bytes(RECOVERY_TYPE);
    (0..128)
        .map(|i| &entries[i * 128..i * 128 + 128])
        .filter(|e| e[..16] == re)
        .map(|e| {
            let (a, b) = (u64::from_le_bytes(e[32..40].try_into().unwrap()), u64::from_le_bytes(e[40..48].try_into().unwrap()));
            (a, b - a + 1, (b - a + 1) * g.ss)
        })
        .collect()
}

/// Delete Windows' recovery (and reserved) partitions on a disk; when the space right after the
/// Windows partition (`windows_uuid`) is free then, that partition's entry grows into it (with
/// `grow`; its filesystem is grown by the caller). Returns what was done and the Windows partition's new size in bytes (None: unchanged).
pub fn drop_recovery(disk_id: u32, windows_uuid: &str, grow: bool) -> Result<(Vec<String>, Option<u64>), String> {
    use crate::install::{free_regions, geometry, guid_bytes, read_gpt, write_tables};
    let disk = storage::disk(disk_id).ok_or("the disk disappeared")?;
    let g = geometry(&disk);
    let (mut entries, _, _, disk_guid) = read_gpt(&disk, &g).ok_or("the disk has no GPT partition table")?;
    let (re, msr) = (guid_bytes(RECOVERY_TYPE), guid_bytes(MSR_TYPE));
    let mut log = Vec::new();
    for i in 0..128 {
        let e = &mut entries[i * 128..i * 128 + 128];
        if e[..16] == re || e[..16] == msr {
            let blocks = u64::from_le_bytes(e[40..48].try_into().unwrap()) - u64::from_le_bytes(e[32..40].try_into().unwrap()) + 1;
            log.push(format!("{} partition ({}) deleted", if e[..16] == re { "Windows recovery" } else { "Microsoft reserved" }, crate::fs::human_size(blocks * g.ss)));
            e.fill(0);
        }
    }
    if log.is_empty() {
        return Ok((log, None));
    }
    write_tables(&disk, &g, &entries, &disk_guid)?;
    storage::volumes::mark_dirty();
    if !grow {
        return Ok((log, None));
    }
    // can the Windows partition grow into what's free right after it?
    let wg = guid_bytes(windows_uuid);
    let Some(slot) = (0..128).find(|&i| entries[i * 128 + 16..i * 128 + 32] == wg) else { return Ok((log, None)) };
    let first = u64::from_le_bytes(entries[slot * 128 + 32..slot * 128 + 40].try_into().unwrap());
    let last = u64::from_le_bytes(entries[slot * 128 + 40..slot * 128 + 48].try_into().unwrap());
    let after = (last + 1).next_multiple_of(g.align);
    let Some(&(_, end, _)) = free_regions(disk_id).iter().find(|&&(s, _, _)| s == after || s == last + 1) else { return Ok((log, None)) };
    entries[slot * 128 + 40..slot * 128 + 48].copy_from_slice(&end.to_le_bytes());
    write_tables(&disk, &g, &entries, &disk_guid)?;
    let bytes = (end - first + 1) * g.ss;
    log.push(format!("the Windows partition grows by {}", crate::fs::human_size((end - last) * g.ss)));
    Ok((log, Some(bytes)))
}

// ---------------------------------------------------------------- the whole job, in GH.OS.T

/// The steps of [`run`].
pub const STEPS: &[&str] = &["Moving the files you keep", "Deleting Windows", "Removing Windows' start files", "Deleting the recovery partition", "Finishing"];

/// Removing Windows from a running GH.OS.T.
pub struct Job {
    /// The Windows drive (volume id): GH.OS.T's data drive, or one that isn't mounted.
    pub volume: String,
    pub items: Vec<Item>,
    pub drop_recovery: bool,
}

/// Do it, in a background task. `progress` hears (step, percent of it). Returns things the
/// user should know about.
pub fn run(job: &Job, progress: &mut dyn FnMut(usize, u64)) -> Result<Vec<String>, String> {
    let id = &job.volume;
    let v = volumes::find(id).ok_or("the drive disappeared")?;
    let name = v.display_name();
    let shared = volumes::in_use(id);
    let mut notes = Vec::new();
    progress(0, 0);
    let stuck = volumes::with_fs(id, true, |fs| {
        if !has_windows(fs) {
            return Err(format!("Windows isn't on {name} any more"));
        }
        Ok(move_kept(fs, &job.items))
    })?;
    for s in &stuck {
        crate::klog!("winremove: couldn't move {s}; it stays where it is");
    }
    if !stuck.is_empty() {
        notes.push(format!("{} kept item(s) couldn't be moved into your home; they're still where they were on {name}.", stuck.len()));
    }
    progress(1, 0);
    let (files, bytes) = volumes::with_fs(id, true, |fs| {
        let keep = keep_paths(&job.items, &stuck);
        let tops = what_goes(fs, &keep)?;
        crate::klog!("winremove: deleting {}", tops.join(", "));
        let mut pct = |d: u64, t: u64| {
            progress(1, d * 100 / t.max(1));
            crate::task::maybe_yield();
        };
        fs.remove_trees(&tops, &keep, &mut pct).ok_or("this drive's filesystem can't do that")?
    })?;
    crate::klog!("winremove: {files} files deleted from {name}, {} freed", crate::fs::human_size(bytes));
    notes.insert(0, format!("{files} files deleted, {} freed.", crate::fs::human_size(bytes)));
    let other = other_windows(id);
    progress(2, 0);
    if let Some(o) = &other {
        notes.push(format!("{o} has (or may have) Windows too, so the start files, boot menu and recovery partition were left alone."));
    } else {
        for l in remove_start_files(v.disk_id, &mut notes) {
            crate::klog!("winremove: {l}");
        }
    }
    progress(3, 0);
    if job.drop_recovery && other.is_none() {
        let (log, grown) = drop_recovery(v.disk_id, &v.part.uuid, !shared)?;
        for l in &log {
            crate::klog!("winremove: {l}");
        }
        if let Some(size) = grown {
            grow_volume(&v, size)?;
        } else if !log.is_empty() {
            notes.push("The recovery partition's space is free now: Disk Manager can make a partition there.".into());
        }
    }
    progress(4, 0);
    if let Some(d) = storage::disk(v.disk_id) {
        d.lock().flush()?;
    }
    volumes::mark_dirty();
    Ok(notes)
}

/// Windows' start files (on the EFI system partitions of its disk) and boot menu entries.
pub fn remove_start_files(disk_id: u32, notes: &mut Vec<String>) -> Vec<String> {
    let mut log = Vec::new();
    for e in volumes::volumes().iter().filter(|e| e.disk_id == disk_id && e.part.type_name == "EFI System" && e.fs_type.is_some_and(|f| f.starts_with("FAT"))) {
        match volumes::with_fs(&e.id, true, clean_esp) {
            Ok(l) => log.extend(l),
            // (Windows itself is gone by now: worth a note, not a failure)
            Err(err) => notes.push(format!("Windows' start files couldn't all be removed from the EFI system partition: {err}")),
        }
    }
    match crate::firmware::call("removing Windows from the boot menu", crate::bootmgr::remove_windows) {
        Ok(Ok(list)) => log.extend(list),
        Ok(Err(e)) | Err(e) => notes.push(format!("Windows' boot menu entry is still there, but it can't start anything: {e}")),
    }
    log
}

/// Grow the (unmounted) volume's filesystem to its partition's new size.
pub fn grow_volume(v: &volumes::Volume, size: u64) -> Result<(), String> {
    let mut io = volumes::io(v).ok_or("the disk disappeared")?;
    io.len = size;
    let mut d = crate::fs::diskfs::Driver::open(|| io.clone(), false)?;
    d.set_read_only(false);
    d.fs().grow(size).ok_or("this drive's filesystem can't grow")??;
    Ok(())
}
