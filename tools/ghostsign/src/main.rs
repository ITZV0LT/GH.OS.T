//! ghostsign - signs GH.OS.T updates.
//!
//!   ghostsign keygen                         create the signing key (once)
//!   ghostsign release <efi> <version> <dir> [notes]
//!                                            write <dir>/manifest.json + <dir>/ghost-<version>.efi
//!   ghostsign verify <dir>                   check a release directory
//!
//! The private key lives in %USERPROFILE%\.ghost-signing\update.key (or $GHOST_SIGNING_KEY) and
//! must never be committed. Its public half is written to kernel/src/update_pubkey.txt and built
//! into every kernel, which refuses updates not signed by this key.
//!
//! What is signed (the kernel rebuilds the same text from the manifest):
//!   GHOST-UPDATE-1\nversion=<v>\nsize=<bytes>\nsha256=<hex>\n

use ed25519_compact::{KeyPair, PublicKey, Seed, Signature};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn die(msg: &str) -> ! {
    eprintln!("ghostsign: {msg}");
    std::process::exit(1)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    let s = s.trim();
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap_or_else(|_| die("bad hex"))).collect()
}

fn key_path() -> PathBuf {
    if let Ok(p) = std::env::var("GHOST_SIGNING_KEY") {
        return PathBuf::from(p);
    }
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| die("no home directory"));
    Path::new(&home).join(".ghost-signing").join("update.key")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn pubkey_file() -> PathBuf {
    repo_root().join("kernel").join("src").join("update_pubkey.txt")
}

pub fn message(version: &str, size: usize, sha: &str) -> String {
    format!("GHOST-UPDATE-1\nversion={version}\nsize={size}\nsha256={sha}\n")
}

/// Pull a string or number field out of our flat manifest JSON.
fn field(json: &str, key: &str) -> Option<String> {
    let k = format!("\"{key}\"");
    let i = json.find(&k)? + k.len();
    let rest = json[i..].trim_start().strip_prefix(':')?.trim_start();
    if let Some(r) = rest.strip_prefix('"') {
        Some(r[..r.find('"')?].to_string())
    } else {
        Some(rest.chars().take_while(|c| c.is_ascii_digit()).collect())
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

fn load_key() -> KeyPair {
    let p = key_path();
    let text = std::fs::read_to_string(&p).unwrap_or_else(|_| die(&format!("no signing key at {} - run `ghostsign keygen` first", p.display())));
    KeyPair::from_slice(&unhex(&text)).unwrap_or_else(|_| die("signing key file is corrupt"))
}

fn verify_dir(dir: &Path) {
    let json = std::fs::read_to_string(dir.join("manifest.json")).unwrap_or_else(|e| die(&format!("manifest.json: {e}")));
    let version = field(&json, "version").unwrap_or_else(|| die("manifest has no version"));
    let file = field(&json, "file").unwrap_or_else(|| die("manifest has no file"));
    let bin = std::fs::read(dir.join(&file)).unwrap_or_else(|e| die(&format!("{file}: {e}")));
    let sha = hex(&Sha256::digest(&bin));
    if field(&json, "sha256").as_deref() != Some(sha.as_str()) {
        die("sha256 mismatch");
    }
    if field(&json, "size").and_then(|s| s.parse().ok()) != Some(bin.len()) {
        die("size mismatch");
    }
    let pk = PublicKey::from_slice(&unhex(&std::fs::read_to_string(pubkey_file()).unwrap_or_else(|_| die("kernel/src/update_pubkey.txt missing")))).unwrap();
    let sig = Signature::from_slice(&unhex(&field(&json, "signature").unwrap_or_default())).unwrap_or_else(|_| die("bad signature field"));
    pk.verify(message(&version, bin.len(), &sha), &sig).unwrap_or_else(|_| die("SIGNATURE INVALID"));
    println!("ok: {file} v{version} ({} KiB), signature valid", bin.len() / 1024);
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(|s| s.as_str()) {
        Some("keygen") => {
            let p = key_path();
            if p.exists() && a.get(2).map(|s| s.as_str()) != Some("--force") {
                die(&format!("{} already exists (use --force to replace it; old releases will stop verifying)", p.display()));
            }
            let mut seed = [0u8; 32];
            getrandom::fill(&mut seed).unwrap_or_else(|_| die("no OS randomness"));
            let kp = KeyPair::from_seed(Seed::new(seed));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, hex(kp.as_ref())).unwrap_or_else(|e| die(&e.to_string()));
            std::fs::write(pubkey_file(), hex(kp.pk.as_ref()) + "\n").unwrap_or_else(|e| die(&e.to_string()));
            println!("private key: {} (keep it safe, never commit it)", p.display());
            println!("public key:  {} -> {}", hex(kp.pk.as_ref()), pubkey_file().display());
        }
        Some("release") if a.len() >= 5 => {
            let kp = load_key();
            let on_disk = unhex(&std::fs::read_to_string(pubkey_file()).unwrap_or_default());
            if on_disk != kp.pk.as_ref() {
                die("kernel/src/update_pubkey.txt doesn't match your signing key");
            }
            let bin = std::fs::read(&a[2]).unwrap_or_else(|e| die(&format!("{}: {e}", a[2])));
            let version = &a[3];
            let dir = Path::new(&a[4]);
            let notes = a.get(5).cloned().unwrap_or_default();
            let sha = hex(&Sha256::digest(&bin));
            let sig = kp.sk.sign(message(version, bin.len(), &sha), None);
            let file = format!("ghost-{version}.efi");
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(&file), &bin).unwrap();
            let json = format!(
                "{{\n  \"version\": \"{version}\",\n  \"file\": \"{file}\",\n  \"size\": {},\n  \"sha256\": \"{sha}\",\n  \"signature\": \"{}\",\n  \"notes\": \"{}\"\n}}\n",
                bin.len(),
                hex(sig.as_ref()),
                esc(&notes)
            );
            std::fs::write(dir.join("manifest.json"), json).unwrap();
            println!("signed {file} ({} KiB)", bin.len() / 1024);
            verify_dir(dir);
        }
        Some("verify") if a.len() == 3 => verify_dir(Path::new(&a[2])),
        _ => die("usage: ghostsign keygen [--force] | release <efi> <version> <dir> [notes] | verify <dir>"),
    }
}
