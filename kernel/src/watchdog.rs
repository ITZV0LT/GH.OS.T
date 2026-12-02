//! Watchdog: GH.OS.T's built-in malware and safety scanner.
//!
//! Engine stages (each can be toggled in Settings > Watchdog & Security):
//!   1. Signature rules   - byte patterns of known threats (incl. the EICAR test file)
//!   2. Disguise checks   - extension vs. real content, double extensions, RTL-override names
//!   3. Heuristics        - suspicious strings in scripts/executables, autorun files
//! Findings are logged, and depending on policy the file is quarantined or blocked.

use crate::fs::{self, Vfs, magic};
use crate::settings;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Severity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Info => "Info",
            Severity::Low => "Low",
            Severity::Medium => "Medium",
            Severity::High => "High",
            Severity::Critical => "Critical",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub rule: &'static str,
    pub severity: Severity,
    pub detail: String,
}

#[derive(Clone)]
pub struct Event {
    pub ms: u64,
    pub path: String,
    pub finding: Finding,
    pub action: &'static str,
}

pub struct Stats {
    pub scanned: u64,
    pub threats: u64,
    pub quarantined: u64,
    pub events: Vec<Event>,
}

pub static STATS: Mutex<Stats> = Mutex::new(Stats { scanned: 0, threats: 0, quarantined: 0, events: Vec::new() });

pub const QUARANTINE: &str = "/system/watchdog/quarantine";

struct Sig {
    name: &'static str,
    pattern: &'static [u8],
    severity: Severity,
}

/// Signature database. Rules ship as data and will move to an updatable module file.
const SIGNATURES: &[Sig] = &[
    Sig { name: "EICAR-Test-File", pattern: b"EICAR-STANDARD-ANTIVIRUS-TEST-FILE", severity: Severity::High },
    Sig { name: "Ransom.Note.Generic", pattern: b"YOUR FILES HAVE BEEN ENCRYPTED", severity: Severity::High },
    Sig { name: "Shell.ForkBomb", pattern: b":(){ :|:& };:", severity: Severity::Medium },
    Sig { name: "Wiper.DdZero", pattern: b"dd if=/dev/zero of=/dev/sd", severity: Severity::Critical },
    Sig { name: "Wiper.RmRoot", pattern: b"rm -rf --no-preserve-root /", severity: Severity::Critical },
    Sig { name: "PS.EncodedCommand", pattern: b"powershell -enc", severity: Severity::Medium },
    Sig { name: "PS.HiddenDownload", pattern: b"DownloadString(", severity: Severity::Medium },
    Sig { name: "Mimikatz.Strings", pattern: b"sekurlsa::logonpasswords", severity: Severity::Critical },
];

const HEURISTIC_STRINGS: &[(&str, Severity)] = &[
    ("vssadmin delete shadows", Severity::High),
    ("bcdedit /set {default} recoveryenabled no", Severity::High),
    ("wevtutil cl", Severity::Medium),
    ("schtasks /create", Severity::Low),
    ("reg add hklm\\software\\microsoft\\windows\\currentversion\\run", Severity::Medium),
    ("curl | sh", Severity::Low),
    ("wget -o- | sh", Severity::Low),
    ("chmod 777 /", Severity::Medium),
    ("base64 -d | sh", Severity::Medium),
    ("/dev/tcp/", Severity::Medium),
];

fn find(hay: &[u8], needle: &[u8]) -> bool {
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

fn find_ci(hay: &[u8], needle: &str) -> bool {
    let n = needle.as_bytes();
    n.len() <= hay.len() && hay.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Scan data without side effects.
pub fn scan(name: &str, data: &[u8]) -> Vec<Finding> {
    let mut out = Vec::new();
    if !settings::on("wd_enabled") {
        return out;
    }
    let max = settings::get("wd_max_size") as usize * 1024 * 1024;
    let data = &data[..data.len().min(max)];
    let sens = settings::get("wd_sensitivity");
    let base = fs::file_name(name).to_ascii_lowercase();

    if settings::on("wd_signatures") {
        for s in SIGNATURES {
            if find(data, s.pattern) {
                out.push(Finding { rule: s.name, severity: s.severity, detail: "matched signature".into() });
            }
        }
    }

    let t = magic::identify_named(name, data);
    if settings::on("wd_mismatch") {
        if let Some(m) = magic::mismatch(name, &t) {
            let sev = if t.category == magic::Category::Executable { Severity::High } else { Severity::Low };
            if sev >= Severity::Medium || sens >= 2 {
                out.push(Finding { rule: "Disguised.File", severity: sev, detail: m });
            }
        }
    }

    if settings::on("wd_double_ext") {
        let parts: Vec<&str> = base.split('.').collect();
        if parts.len() >= 3 {
            let last = parts[parts.len() - 1];
            let prev = parts[parts.len() - 2];
            let exec = ["exe", "scr", "com", "bat", "cmd", "js", "vbs", "ps1", "msi", "jar", "lnk", "hta"];
            let doc = ["pdf", "doc", "docx", "xls", "xlsx", "jpg", "jpeg", "png", "txt", "mp4", "zip"];
            if exec.contains(&last) && doc.contains(&prev) {
                out.push(Finding { rule: "Double.Extension", severity: Severity::High, detail: alloc::format!(".{prev}.{last} name trick") });
            }
        }
        if name.contains('\u{202E}') {
            out.push(Finding { rule: "RTL.Override.Name", severity: Severity::High, detail: "right-to-left override in file name".into() });
        }
    }

    if settings::on("wd_autorun") && base == "autorun.inf" {
        out.push(Finding { rule: "Autorun.File", severity: Severity::Medium, detail: "autorun files are never executed".into() });
    }

    if settings::on("wd_heuristics") {
        let head = &data[..data.len().min(1 << 20)];
        let mut hits = 0;
        for (s, sev) in HEURISTIC_STRINGS {
            if find_ci(head, s) {
                hits += 1;
                if *sev >= Severity::Medium || sens >= 2 {
                    out.push(Finding { rule: "Heuristic.Suspicious", severity: *sev, detail: alloc::format!("contains \"{s}\"") });
                }
            }
        }
        if hits >= 3 {
            out.push(Finding { rule: "Heuristic.Multiple", severity: Severity::High, detail: alloc::format!("{hits} suspicious indicators") });
        }
    }
    out
}

pub enum Verdict {
    Clean,
    /// Allowed but flagged (low severity / log-only policy).
    Warn(Vec<Finding>),
    /// Access denied; file may have been quarantined.
    Blocked(Vec<Finding>, &'static str),
}

/// Scan-on-access hook: call before opening/executing/extracting a file.
pub fn check_access(vfs: &mut Vfs, path: &str, data: &[u8]) -> Verdict {
    if !settings::on("wd_enabled") || !settings::on("wd_on_access") || path.starts_with(QUARANTINE) {
        return Verdict::Clean;
    }
    let findings = scan(path, data);
    STATS.lock().scanned += 1;
    if findings.is_empty() {
        return Verdict::Clean;
    }
    let worst = findings.iter().map(|f| f.severity).max().unwrap_or(Severity::Info);
    let policy = settings::get("wd_action");
    let action: &'static str = if worst < Severity::Medium || policy == 3 {
        "logged"
    } else if policy == 0 {
        if quarantine(vfs, path).is_ok() { "quarantined" } else { "blocked" }
    } else {
        "blocked"
    };
    {
        let mut st = STATS.lock();
        st.threats += 1;
        if action == "quarantined" {
            st.quarantined += 1;
        }
        for f in &findings {
            st.events.push(Event { ms: crate::time::uptime_ms(), path: path.to_string(), finding: f.clone(), action });
        }
        let n = st.events.len();
        if n > 1000 {
            st.events.drain(..n - 1000);
        }
    }
    crate::klog!("watchdog: {} {} -> {}", findings[0].rule, path, action);
    if action == "logged" { Verdict::Warn(findings) } else { Verdict::Blocked(findings, action) }
}

pub fn quarantine(vfs: &mut Vfs, path: &str) -> Result<String, fs::FsError> {
    vfs.mkdir_all(QUARANTINE);
    let id = crate::time::uptime_ms();
    let dest = alloc::format!("{QUARANTINE}/{id}_{}.quarantined", fs::file_name(path));
    vfs.rename(path, &dest)?;
    let _ = vfs.write(&alloc::format!("{dest}.origin"), path.as_bytes());
    Ok(dest)
}

pub fn restore(vfs: &mut Vfs, qpath: &str) -> Result<String, fs::FsError> {
    let origin = vfs.read_string(&alloc::format!("{qpath}.origin"))?;
    vfs.rename(qpath, &origin)?;
    let _ = vfs.remove(&alloc::format!("{qpath}.origin"));
    Ok(origin)
}

/// Full scan of a directory tree. Returns (files scanned, findings with paths).
pub fn scan_tree(vfs: &Vfs, root: &str) -> (u64, Vec<(String, Finding)>) {
    let mut n = 0;
    let mut hits = Vec::new();
    let mut stack = alloc::vec![fs::normalize(root)];
    while let Some(dir) = stack.pop() {
        if dir.starts_with(QUARANTINE) {
            continue;
        }
        let Ok(entries) = vfs.list(&dir) else { continue };
        for e in entries {
            let p = fs::join(&dir, &e.name);
            if e.is_dir {
                stack.push(p);
            } else if let Ok(data) = vfs.read(&p) {
                n += 1;
                for f in scan(&p, &data) {
                    hits.push((p.clone(), f));
                }
            }
        }
    }
    STATS.lock().scanned += n;
    (n, hits)
}
