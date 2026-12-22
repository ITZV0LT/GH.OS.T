//! GH.OS.T's place in the firmware's boot menu. The installer writes the entry; an installed
//! GH.OS.T checks it on every start while the firmware is still in charge (when writing
//! firmware variables is safe on every machine) and puts it right if something changed it: a
//! Windows update moving Windows Boot Manager back to the top, a firmware reset, or firmware
//! that wouldn't take the change while GH.OS.T was installing.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use uefi::runtime::{self, VariableAttributes, VariableVendor};

/// Our entry: Boot6057.
pub const ENTRY: u16 = 0x6057;

/// GH.OS.T's EFI system partition: GPT slot (1-based), first block, blocks, partition GUID
/// (as stored on disk).
#[derive(Clone, Copy, Debug)]
pub struct Esp {
    pub slot: u32,
    pub start: u64,
    pub size: u64,
    pub guid: [u8; 16],
}

/// How the boot menu should look (install.cfg "boot=").
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy {
    /// GH.OS.T has an entry; it stays where the user put it.
    Keep,
    /// GH.OS.T starts first.
    Default,
    /// GH.OS.T starts first, and other systems' loaders (Windows Boot Manager, GRUB...) are out
    /// of the boot order. Their entries stay, so the firmware's boot menu key may still offer
    /// them.
    Only,
}

impl Policy {
    pub fn parse(s: &str) -> Option<Policy> {
        match s.trim() {
            "only" => Some(Policy::Only),
            "default" => Some(Policy::Default),
            "keep" => Some(Policy::Keep),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Policy::Keep => "keep",
            Policy::Default => "default",
            Policy::Only => "only",
        }
    }
}

const ATTRS: VariableAttributes = VariableAttributes::NON_VOLATILE.union(VariableAttributes::BOOTSERVICE_ACCESS).union(VariableAttributes::RUNTIME_ACCESS);

/// HD(slot, GPT, guid, start, size)/\EFI\GHOST\ghost.efi
fn device_path(esp: &Esp) -> Vec<u8> {
    let mut dp = Vec::new();
    dp.extend_from_slice(&[0x04, 0x01, 42, 0]);
    dp.extend_from_slice(&esp.slot.to_le_bytes());
    dp.extend_from_slice(&esp.start.to_le_bytes());
    dp.extend_from_slice(&esp.size.to_le_bytes());
    dp.extend_from_slice(&esp.guid);
    dp.extend_from_slice(&[2, 2]);
    let path: Vec<u16> = "\\EFI\\GHOST\\ghost.efi".encode_utf16().chain(core::iter::once(0)).collect();
    dp.extend_from_slice(&[0x04, 0x04]);
    dp.extend_from_slice(&((4 + path.len() * 2) as u16).to_le_bytes());
    for u in &path {
        dp.extend_from_slice(&u.to_le_bytes());
    }
    dp.extend_from_slice(&[0x7F, 0xFF, 4, 0]);
    dp
}

/// The EFI_LOAD_OPTION for GH.OS.T.
fn load_option(esp: &Esp) -> Vec<u8> {
    let dp = device_path(esp);
    let mut opt = Vec::new();
    opt.extend_from_slice(&1u32.to_le_bytes()); // LOAD_OPTION_ACTIVE
    opt.extend_from_slice(&(dp.len() as u16).to_le_bytes());
    for u in "GH.OS.T".encode_utf16().chain(core::iter::once(0)) {
        opt.extend_from_slice(&u.to_le_bytes());
    }
    opt.extend_from_slice(&dp);
    opt
}

fn var_name(n: u16) -> uefi::CString16 {
    uefi::CString16::try_from(format!("Boot{n:04X}").as_str()).expect("ASCII name")
}

fn entry(n: u16) -> Option<Vec<u8>> {
    runtime::get_variable_boxed(&var_name(n), &VariableVendor::GLOBAL_VARIABLE).ok().map(|(d, _)| d.to_vec())
}

fn order() -> Vec<u16> {
    runtime::get_variable_boxed(uefi::cstr16!("BootOrder"), &VariableVendor::GLOBAL_VARIABLE)
        .map(|(d, _)| d.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect())
        .unwrap_or_default()
}

/// A boot entry's description, and whether it starts a system from a file on a disk partition
/// (Windows Boot Manager, GRUB, another GH.OS.T). Firmware entries (setup, shells, network,
/// whole-disk and USB fallbacks) aren't such loaders.
pub fn describe(opt: &[u8]) -> (String, bool) {
    if opt.len() < 8 {
        return (String::new(), false);
    }
    let dp_len = u16::from_le_bytes([opt[4], opt[5]]) as usize;
    let mut p = 6;
    let mut units = Vec::new();
    while p + 2 <= opt.len() {
        let u = u16::from_le_bytes([opt[p], opt[p + 1]]);
        p += 2;
        if u == 0 {
            break;
        }
        units.push(u);
    }
    let desc: String = char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect();
    let dp = &opt[p.min(opt.len())..(p + dp_len).min(opt.len())];
    let (mut hd, mut file) = (false, false);
    let mut i = 0;
    while i + 4 <= dp.len() {
        let (ty, sub, len) = (dp[i], dp[i + 1], u16::from_le_bytes([dp[i + 2], dp[i + 3]]) as usize);
        if ty == 0x7F || len < 4 {
            break;
        }
        hd |= ty == 4 && sub == 1;
        file |= ty == 4 && sub == 4;
        i += len;
    }
    (desc, hd && file)
}

/// Make the boot menu follow the policy. Returns what changed (nothing when it already did:
/// firmware variables are only written when they must be).
pub fn ensure(esp: &Esp, policy: Policy) -> Result<Vec<String>, String> {
    let mut changes = Vec::new();
    let want = load_option(esp);
    if entry(ENTRY).as_deref() != Some(&want[..]) {
        runtime::set_variable(&var_name(ENTRY), &VariableVendor::GLOBAL_VARIABLE, ATTRS, &want).map_err(|e| format!("the firmware refused GH.OS.T's boot entry ({:?})", e.status()))?;
        changes.push("GH.OS.T's boot menu entry written".into());
    }
    let old = order();
    let mut new: Vec<u16> = Vec::new();
    for &n in &old {
        if n == ENTRY {
            continue;
        }
        if policy == Policy::Only {
            if let Some(o) = entry(n) {
                let (d, loader) = describe(&o);
                if loader {
                    changes.push(format!("\"{d}\" (Boot{n:04X}) taken out of the boot order"));
                    continue;
                }
            }
        }
        new.push(n);
    }
    match policy {
        Policy::Keep => match old.iter().position(|&n| n == ENTRY) {
            Some(i) => new.insert(i.min(new.len()), ENTRY),
            None => new.push(ENTRY),
        },
        Policy::Default | Policy::Only => new.insert(0, ENTRY),
    }
    if new != old {
        let bytes: Vec<u8> = new.iter().flat_map(|n| n.to_le_bytes()).collect();
        runtime::set_variable(uefi::cstr16!("BootOrder"), &VariableVendor::GLOBAL_VARIABLE, ATTRS, &bytes).map_err(|e| format!("the firmware refused the boot order ({:?})", e.status()))?;
        if old.first() != Some(&ENTRY) && new.first() == Some(&ENTRY) {
            changes.push("GH.OS.T is first in the boot order".into());
        }
    }
    Ok(changes)
}

/// The file a boot entry starts (its device path's FilePath node), if it has one.
pub fn file_path(opt: &[u8]) -> Option<String> {
    if opt.len() < 8 {
        return None;
    }
    let dp_len = u16::from_le_bytes([opt[4], opt[5]]) as usize;
    let mut p = 6;
    while p + 2 <= opt.len() {
        let u = u16::from_le_bytes([opt[p], opt[p + 1]]);
        p += 2;
        if u == 0 {
            break;
        }
    }
    let dp = &opt[p.min(opt.len())..(p + dp_len).min(opt.len())];
    let mut i = 0;
    while i + 4 <= dp.len() {
        let (ty, sub, len) = (dp[i], dp[i + 1], u16::from_le_bytes([dp[i + 2], dp[i + 3]]) as usize);
        if ty == 0x7F || len < 4 || i + len > dp.len() {
            break;
        }
        if ty == 4 && sub == 4 {
            let units: Vec<u16> = dp[i + 4..i + len].chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
            return Some(char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect());
        }
        i += len;
    }
    None
}

/// Delete Windows' boot entries (those starting a file under \EFI\Microsoft\) and take them out
/// of the boot order. Returns what was removed.
pub fn remove_windows() -> Result<Vec<String>, String> {
    let mut removed = Vec::new();
    let mut gone: Vec<u16> = Vec::new();
    for (n, desc, _, _) in entries() {
        let Some(opt) = entry(n) else { continue };
        let Some(path) = file_path(&opt) else { continue };
        if !path.to_ascii_lowercase().replace('/', "\\").contains("\\efi\\microsoft\\") {
            continue;
        }
        runtime::delete_variable(&var_name(n), &VariableVendor::GLOBAL_VARIABLE).map_err(|e| format!("the firmware wouldn't delete \"{desc}\" ({:?})", e.status()))?;
        removed.push(format!("\"{desc}\" (Boot{n:04X}) deleted"));
        gone.push(n);
    }
    let old = order();
    let new: Vec<u16> = old.iter().copied().filter(|n| !gone.contains(n)).collect();
    if new != old {
        let bytes: Vec<u8> = new.iter().flat_map(|n| n.to_le_bytes()).collect();
        runtime::set_variable(uefi::cstr16!("BootOrder"), &VariableVendor::GLOBAL_VARIABLE, ATTRS, &bytes).map_err(|e| format!("the firmware refused the boot order ({:?})", e.status()))?;
    }
    Ok(removed)
}

/// Every boot entry, in the boot order or not: (number, description, starts a system from a
/// disk, in the boot order). Boot order entries come first, in their order.
pub fn entries() -> Vec<(u16, String, bool, bool)> {
    let o = order();
    let mut nums: Vec<u16> = o.clone();
    for key in runtime::variable_keys().flatten() {
        if key.vendor != VariableVendor::GLOBAL_VARIABLE {
            continue;
        }
        let name = format!("{}", key.name);
        let Some(hex) = name.strip_prefix("Boot").filter(|h| h.len() == 4) else { continue };
        if let Ok(n) = u16::from_str_radix(hex, 16) {
            if !nums.contains(&n) {
                nums.push(n);
            }
        }
    }
    let mut out = Vec::new();
    for n in nums {
        if let Some(e) = entry(n) {
            let (d, l) = describe(&e);
            out.push((n, d, l, o.contains(&n)));
        }
    }
    out
}
