//! File operations shared by the desktop, File Explorer and context menus.

use super::{Clip, Level, Sys};
use crate::fs;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub const DESKTOP: &str = "/home/ghost/Desktop";
pub const LINK_EXT: &str = "ghostlink";

/// "name", "name (2)", "name (3)"... whichever doesn't exist in `dir`.
pub fn unique_name(sys: &Sys, dir: &str, name: &str) -> String {
    if !sys.vfs.exists(&fs::join(dir, name)) {
        return name.into();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2..1000 {
        let cand = format!("{stem} ({n}){ext}");
        if !sys.vfs.exists(&fs::join(dir, &cand)) {
            return cand;
        }
    }
    name.into()
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.contains('/') && name != "." && name != ".."
}

/// Paste the clipboard (one path, or several separated by newlines) into `dir`.
pub fn paste(sys: &mut Sys, dir: &str) {
    let Some(clip) = sys.clipboard.clone() else { return };
    let (all, cut) = match clip {
        Clip::Copy(p) => (p, false),
        Clip::Cut(p) => (p, true),
    };
    let paths: Vec<String> = all.lines().filter(|l| !l.is_empty()).map(|l| l.to_string()).collect();
    if paths.len() > 1 {
        let n = transfer(sys, &paths, dir, !cut);
        if cut {
            sys.clipboard = None;
        }
        if n > 0 && crate::settings::on("notif_files") {
            sys.notify(if cut { "Moved" } else { "Copied" }, &format!("{n} items"), Level::Success);
        }
        return;
    }
    let src = all;
    if !sys.vfs.exists(&src) {
        sys.clipboard = None;
        return sys.notify("Nothing to paste", "The copied item no longer exists.", Level::Warning);
    }
    let name = unique_name(sys, dir, fs::file_name(&src));
    let dest = fs::join(dir, &name);
    if dest.starts_with(&format!("{src}/")) {
        return sys.notify("Can't paste", "A folder can't be pasted inside itself.", Level::Warning);
    }
    let r = if cut { sys.vfs.rename(&src, &dest) } else { sys.vfs.copy(&src, &dest) };
    match r {
        Ok(()) => {
            if cut {
                sys.clipboard = None;
            }
            if crate::settings::on("notif_files") {
                sys.notify(if cut { "Moved" } else { "Copied" }, &name, Level::Success);
            }
        }
        Err(e) => sys.notify("Paste failed", &e.msg(), Level::Warning),
    }
}

/// Copy or move `paths` into `dir` (drag and drop, multi-item paste). Returns how many worked.
pub fn transfer(sys: &mut Sys, paths: &[String], dir: &str, copy: bool) -> usize {
    let mut done = 0;
    for src in paths {
        if !sys.vfs.exists(src) || fs::parent(src) == fs::normalize(dir) && !copy {
            continue;
        }
        let name = unique_name(sys, dir, fs::file_name(src));
        let dest = fs::join(dir, &name);
        if dest == *src || dest.starts_with(&format!("{src}/")) {
            sys.notify("Can't do that", "A folder can't be put inside itself.", Level::Warning);
            continue;
        }
        let r = if copy { sys.vfs.copy(src, &dest) } else { sys.vfs.rename(src, &dest) };
        match r {
            Ok(()) => done += 1,
            Err(e) => sys.notify(if copy { "Copy failed" } else { "Move failed" }, &format!("{}: {}", fs::file_name(src), e.msg()), Level::Warning),
        }
    }
    done
}

pub fn rename(sys: &mut Sys, from: &str, new_name: &str) {
    let new_name = new_name.trim();
    if !valid_name(new_name) {
        return sys.notify("Invalid name", "Names can't be empty or contain '/'.", Level::Warning);
    }
    if fs::file_name(from) == new_name {
        return;
    }
    let to = fs::join(&fs::parent(from), new_name);
    if let Err(e) = sys.vfs.rename(from, &to) {
        sys.notify("Rename failed", &e.msg(), Level::Warning);
    }
}

pub fn new_folder(sys: &mut Sys, dir: &str, name: &str) {
    if !valid_name(name) {
        return sys.notify("Invalid name", "Names can't be empty or contain '/'.", Level::Warning);
    }
    if let Err(e) = sys.vfs.mkdir(&fs::join(dir, name.trim())) {
        sys.notify("Couldn't create the folder", &e.msg(), Level::Warning);
    }
}

pub fn new_file(sys: &mut Sys, dir: &str, name: &str) {
    if !valid_name(name) {
        return sys.notify("Invalid name", "Names can't be empty or contain '/'.", Level::Warning);
    }
    let p = fs::join(dir, name.trim());
    if sys.vfs.exists(&p) {
        return sys.notify("Already exists", name, Level::Warning);
    }
    if let Err(e) = sys.vfs.write(&p, b"") {
        sys.notify("Couldn't create the file", &e.msg(), Level::Warning);
    }
}

/// Pack a file or folder into "<name>.zip" next to it.
pub fn compress(sys: &mut Sys, src: &str) {
    let base = fs::file_name(src).to_string();
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut stack = alloc::vec![(String::from(src), base.clone())];
    while let Some((path, rel)) = stack.pop() {
        if sys.vfs.is_dir(&path) {
            files.push((format!("{rel}/"), Vec::new()));
            for e in sys.vfs.list(&path).unwrap_or_default() {
                stack.push((fs::join(&path, &e.name), format!("{rel}/{}", e.name)));
            }
        } else if let Ok(d) = sys.vfs.read(&path) {
            files.push((rel, d));
        }
    }
    let zip = crate::formats::zip::write(&files);
    let dir = fs::parent(src);
    let name = unique_name(sys, &dir, &format!("{base}.zip"));
    match sys.vfs.write(&fs::join(&dir, &name), &zip) {
        Ok(()) => sys.notify("Compressed", &format!("{name} ({})", fs::human_size(zip.len() as u64)), Level::Success),
        Err(e) => sys.notify("Compress failed", &e.msg(), Level::Warning),
    }
}

/// Extract an archive into a folder next to it, with the same safety checks as Archive Manager.
pub fn extract_here(sys: &mut Sys, path: &str) {
    let data = match sys.vfs.read(path) {
        Ok(d) => d,
        Err(e) => return sys.notify("Can't extract", &e.msg(), Level::Warning),
    };
    let packed = data.len() as u64;
    let arc = match crate::formats::open_archive(data) {
        Ok(a) => a,
        Err(e) => return sys.notify("Can't extract", &e, Level::Warning),
    };
    let stem = {
        let n = fs::file_name(path);
        let n = n.strip_suffix(".gz").unwrap_or(n);
        match n.rfind('.') {
            Some(i) if i > 0 => String::from(&n[..i]),
            _ => format!("{n} (extracted)"),
        }
    };
    let parent = fs::parent(path);
    let dest = fs::join(&parent, &unique_name(sys, &parent, &stem));
    let budget = (packed.max(1) * crate::settings::get("arc_bomb_ratio") as u64).max(1 << 20) as usize;
    let (mut written, mut ok, mut blocked) = (0usize, 0, 0);
    sys.vfs.mkdir_all(&dest);
    for (i, e) in arc.entries().iter().enumerate() {
        let Some(rel) = crate::formats::safe_path(&e.path) else {
            blocked += 1;
            continue;
        };
        let target = fs::join(&dest, &rel);
        if e.is_dir {
            sys.vfs.mkdir_all(&target);
            continue;
        }
        if e.method == "symlink" || e.method == "hardlink" {
            continue;
        }
        let Ok(d) = arc.read(i, budget.saturating_sub(written)) else {
            sys.notify("Extraction stopped", &e.path, Level::Warning);
            break;
        };
        written += d.len();
        if crate::watchdog::scan(&target, &d).iter().any(|f| f.severity >= crate::watchdog::Severity::Medium) {
            blocked += 1;
            continue;
        }
        sys.vfs.mkdir_all(&fs::parent(&target));
        if sys.vfs.write(&target, &d).is_ok() {
            ok += 1;
        }
    }
    let level = if blocked > 0 { Level::Warning } else { Level::Success };
    sys.notify("Extracted", &format!("{ok} file(s) to {}{}", fs::file_name(&dest), if blocked > 0 { format!(", {blocked} blocked") } else { String::new() }), level);
}

/// Put a file on the desktop: files are copied, folders get a shortcut.
pub fn send_to_desktop(sys: &mut Sys, path: &str) {
    sys.vfs.mkdir_all(DESKTOP);
    if sys.vfs.is_dir(path) {
        return create_link(sys, path, DESKTOP);
    }
    let name = unique_name(sys, DESKTOP, fs::file_name(path));
    match sys.vfs.copy(path, &fs::join(DESKTOP, &name)) {
        Ok(()) => sys.notify("Added to desktop", &name, Level::Success),
        Err(e) => sys.notify("Couldn't add to desktop", &e.msg(), Level::Warning),
    }
}

/// Create "<name>.ghostlink" in `dir` pointing at `target`.
pub fn create_link(sys: &mut Sys, target: &str, dir: &str) {
    let base = if target == "/" { "This PC" } else { fs::file_name(target) };
    let name = unique_name(sys, dir, &format!("{base}.{LINK_EXT}"));
    let body = format!("# GH.OS.T shortcut\ntarget={target}\n");
    match sys.vfs.write(&fs::join(dir, &name), body.as_bytes()) {
        Ok(()) => sys.notify("Shortcut created", base, Level::Success),
        Err(e) => sys.notify("Couldn't create the shortcut", &e.msg(), Level::Warning),
    }
}

/// Target of a .ghostlink file.
pub fn link_target(sys: &Sys, path: &str) -> Option<String> {
    if fs::extension(path).as_deref() != Some(LINK_EXT) {
        return None;
    }
    let text = sys.vfs.read_string(path).ok()?;
    text.lines().find_map(|l| l.strip_prefix("target=").map(|t| t.trim().to_string()))
}

/// Display name for a desktop/explorer entry (shortcuts lose their extension).
pub fn display_name(name: &str) -> &str {
    name.strip_suffix(".ghostlink").unwrap_or(name)
}
