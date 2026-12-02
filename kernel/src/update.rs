//! System updates: check the GH.OS.T website for a newer version, download it, verify its
//! Ed25519 signature against the key built into this kernel, and install it on the boot volume.
//!
//! The manifest (made by `tools/ghostsign`) names a version, file, size, SHA-256 and a signature
//! over "GHOST-UPDATE-1\nversion=..\nsize=..\nsha256=..\n". Downloads arrive over TLS without
//! certificate checks, so the signature is what makes an update trustworthy: anything not signed
//! by the release key, or not strictly newer than the running version, is refused.

use crate::storage::volumes;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use sha2::{Digest, Sha256};

/// Where releases are published (tried in order).
pub const MANIFEST_URLS: &[&str] = &[
    "https://ghost-os-two.vercel.app/update/manifest.json",
    "https://raw.githubusercontent.com/ITZV0LT/GH.OS.T/main/site/update/manifest.json",
];

static PUBKEY_HEX: &str = include_str!("update_pubkey.txt");

const MAX_SIZE: usize = 64 << 20;

/// Result of the last check: (uptime ms, summary) for Settings > Update.
pub static LAST_CHECK: spin::Mutex<Option<(u64, String)>> = spin::Mutex::new(None);

#[derive(Clone)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub size: usize,
    pub sha256: String,
    pub signature: Vec<u8>,
    pub notes: String,
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A string or number field of the (flat) manifest JSON.
fn field(json: &str, key: &str) -> Option<String> {
    let k = format!("\"{key}\"");
    let i = json.find(&k)? + k.len();
    let rest = json[i..].trim_start().strip_prefix(':')?.trim_start();
    if let Some(r) = rest.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = r.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => match chars.next()? {
                    'n' => out.push('\n'),
                    c => out.push(c),
                },
                c => out.push(c),
            }
        }
        None
    } else {
        Some(rest.chars().take_while(|c| c.is_ascii_digit()).collect())
    }
}

fn parse_version(v: &str) -> [u32; 3] {
    let mut out = [0; 3];
    for (i, p) in v.trim().trim_start_matches('v').split('.').take(3).enumerate() {
        out[i] = p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0);
    }
    out
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    parse_version(candidate) > parse_version(current)
}

fn message(version: &str, size: usize, sha: &str) -> String {
    format!("GHOST-UPDATE-1\nversion={version}\nsize={size}\nsha256={sha}\n")
}

fn parse_manifest(json: &str, base: &str) -> Result<Release, String> {
    let get = |k: &str| field(json, k).ok_or_else(|| format!("update manifest has no {k}"));
    let file = get("file")?;
    let url = if file.starts_with("http") { file } else { format!("{}/{}", base.rsplit_once('/').map(|b| b.0).unwrap_or(base), file) };
    Ok(Release {
        version: get("version")?,
        url,
        size: get("size")?.parse().map_err(|_| "bad size in manifest")?,
        sha256: get("sha256")?.to_lowercase(),
        signature: unhex(&get("signature")?).ok_or("bad signature in manifest")?,
        notes: field(json, "notes").unwrap_or_default(),
    })
}

/// Ask the update server whether there's a newer version. `Ok(None)` = up to date.
pub fn check() -> Result<Option<Release>, String> {
    if !crate::net::wait_online(5000) {
        return Err("No internet connection.".into());
    }
    let mut last_err = String::from("no update server configured");
    for url in MANIFEST_URLS {
        match crate::net::http::get(url, 64 * 1024, &mut |_, _| {}) {
            Ok(r) if r.status == 200 => {
                let json = String::from_utf8_lossy(&r.body).into_owned();
                let rel = parse_manifest(&json, url)?;
                crate::klog!("update: server offers {} (running {})", rel.version, crate::VERSION);
                return Ok(is_newer(&rel.version, crate::VERSION).then_some(rel));
            }
            Ok(r) => last_err = format!("update server answered HTTP {}", r.status),
            Err(e) => last_err = e,
        }
        crate::klog!("update: {url}: {last_err}");
    }
    Err(last_err)
}

/// Check a downloaded image against the release and the built-in key.
pub fn verify(rel: &Release, bin: &[u8]) -> Result<(), String> {
    if !is_newer(&rel.version, crate::VERSION) {
        return Err(format!("version {} is not newer than {}", rel.version, crate::VERSION));
    }
    if bin.len() != rel.size {
        return Err("the download has the wrong size".into());
    }
    let sha = hex(&Sha256::digest(bin));
    if sha != rel.sha256 {
        return Err("the download is damaged (checksum mismatch)".into());
    }
    let pk = unhex(PUBKEY_HEX).and_then(|k| ed25519_compact::PublicKey::from_slice(&k).ok()).ok_or("no update key built in")?;
    let sig = ed25519_compact::Signature::from_slice(&rel.signature).map_err(|_| "bad signature")?;
    pk.verify(message(&rel.version, bin.len(), &sha), &sig).map_err(|_| "the update is not signed by GH.OS.T - refusing to install".to_string())?;
    // A UEFI application starts with "MZ".
    if bin.len() < 2 || &bin[..2] != b"MZ" {
        return Err("the update is not a UEFI program".into());
    }
    Ok(())
}

/// Download and verify. `progress(received, total)`.
pub fn download(rel: &Release, progress: &mut dyn FnMut(usize, Option<usize>)) -> Result<Vec<u8>, String> {
    if rel.size > MAX_SIZE {
        return Err("the update is too large".into());
    }
    let r = crate::net::http::get(&rel.url, MAX_SIZE, progress)?;
    if r.status != 200 {
        return Err(format!("download failed (HTTP {})", r.status));
    }
    verify(rel, &r.body)?;
    crate::klog!("update: {} downloaded and verified ({} KiB)", rel.version, r.body.len() / 1024);
    Ok(r.body)
}

/// Can this system install updates? (Needs a writable boot volume: an installed disk or a
/// portable stick; the installer DVD/USB is read-only by design.)
pub fn boot_volume_mount() -> Result<String, String> {
    if crate::bootmedia::media() == crate::bootmedia::Media::Installer {
        return Err("Updates can't be installed on installation media. Install GH.OS.T first.".into());
    }
    let v = volumes::volumes().into_iter().find(|v| v.is_boot).ok_or("the boot volume wasn't found")?;
    match v.mount {
        Some(m) if !v.read_only => Ok(m),
        _ => Err("the boot volume is read-only".into()),
    }
}

/// Write a verified image over the installed kernel, keeping the old one as previous.efi.
pub fn install(vfs: &mut crate::fs::Vfs, bin: &[u8]) -> Result<(), String> {
    let root = boot_volume_mount()?;
    let targets: Vec<String> = ["/EFI/GHOST/ghost.efi", "/EFI/BOOT/BOOTX64.EFI"]
        .iter()
        .map(|p| format!("{root}{p}"))
        .filter(|p| vfs.exists(p))
        .collect();
    if targets.is_empty() {
        return Err("no GH.OS.T boot file found on the boot volume".into());
    }
    if let Some(old) = crate::bootmedia::payload() {
        vfs.mkdir_all(&format!("{root}/EFI/GHOST"));
        let _ = vfs.write(&format!("{root}/EFI/GHOST/previous.efi"), old);
    }
    for t in &targets {
        vfs.write(t, bin).map_err(|e| format!("writing {t}: {}", e.msg()))?;
        let back = vfs.read(t).map_err(|e| e.msg())?;
        if back != bin {
            return Err(format!("{t} didn't read back correctly"));
        }
    }
    volumes::flush_all();
    crate::klog!("update: installed to {}", targets.join(", "));
    Ok(())
}
