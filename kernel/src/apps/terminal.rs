//! Terminal: a command shell for files, drivers, Watchdog and system info.

use super::{Action, App, AppId, Level, Mouse, Sys};
use crate::fs::{self, magic};
use crate::gfx::font::{self, Style};
use crate::gfx::{Canvas, Color, Rect, blend};
use crate::input::{Key, KeyEvent};
use crate::settings;
use crate::ui::theme::Theme;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

#[derive(Clone, Copy)]
enum Tone {
    Normal,
    Dim,
    Accent,
    Ok,
    Warn,
    Bad,
}

/// One shell session (one tab).
struct Session {
    cwd: String,
    lines: Vec<(String, Tone)>,
    input: String,
    cursor: usize,
    hist_pos: Option<usize>,
    scroll: i32,
    close: bool,
}

const HELP: &[(&str, &str)] = &[
    ("help", "show this list"),
    ("ls [path]", "list a directory"),
    ("cd <path>", "change directory"),
    ("pwd", "print working directory"),
    ("cat <file>", "print a text file"),
    ("hexdump <file>", "show the first bytes in hex"),
    ("write <file> <text>", "write text to a file"),
    ("append <file> <text>", "append a line to a file"),
    ("touch <file>", "create an empty file"),
    ("mkdir <dir>", "create a directory"),
    ("rm <path>", "delete a file or directory"),
    ("mv <from> <to>", "move or rename"),
    ("cp <from> <to>", "copy"),
    ("tree [path]", "show a directory tree"),
    ("file <path>", "identify a file by its contents"),
    ("scan [path]", "Watchdog scan of a file or folder"),
    ("quarantine", "list quarantined files"),
    ("open <path>", "open with the matching app"),
    ("app <name>", "launch an app (explorer, settings, ...)"),
    ("drivers", "list drivers"),
    ("driver <id> start|stop|disable", "control a driver"),
    ("lspci", "list PCI devices"),
    ("mounts", "list mounted filesystems"),
    ("net / ip", "network status"),
    ("wifi [scan|connect|disconnect|forget]", "Wi-Fi networks"),
    ("fetch <url> [file]", "download over HTTP/HTTPS"),
    ("update", "check for GH.OS.T updates"),
    ("mem", "memory usage"),
    ("uptime / date", "time information"),
    ("get <key> / set <key> <n>", "read or change a setting"),
    ("log [n]", "show the system log"),
    ("history", "show command history"),
    ("ghostfetch", "system summary"),
    ("echo <text>", "print text"),
    ("clear", "clear the screen"),
    ("exit", "close the terminal"),
    ("reboot / shutdown", "power control"),
];

/// Split on spaces, keeping "quoted strings" and backslash-escaped spaces together.
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote = false;
    let mut chars = s.chars().peekable();
    let mut has = false;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quote = !quote;
                has = true;
            }
            '\\' if chars.peek() == Some(&' ') => {
                cur.push(' ');
                chars.next();
            }
            ' ' if !quote => {
                if has || !cur.is_empty() {
                    out.push(core::mem::take(&mut cur));
                    has = false;
                }
            }
            c => cur.push(c),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

impl Session {
    fn new() -> Self {
        let mut t = Session {
            cwd: "/home/ghost".into(),
            lines: Vec::new(),
            input: String::new(),
            cursor: 0,
            hist_pos: None,
            scroll: 0,
            close: false,
        };
        t.out("GH.OS.T terminal - type 'help' for commands", Tone::Accent);
        t.out("", Tone::Normal);
        t
    }

    fn set_cwd(&mut self, dir: String) {
        self.cwd = dir;
    }

    fn out(&mut self, s: &str, tone: Tone) {
        for l in s.split('\n') {
            self.lines.push((l.to_string(), tone));
        }
        let max = settings::get("term_scrollback") as usize;
        if self.lines.len() > max {
            let n = self.lines.len() - max;
            self.lines.drain(..n);
        }
    }

    fn prompt(&self) -> String {
        match settings::get("term_prompt") {
            1 => "$ ".into(),
            2 => format!("ghost@gh.os.t:{}$ ", self.cwd),
            _ => format!("ghost:{} > ", self.cwd),
        }
    }

    fn path(&self, p: &str) -> String {
        fs::join(&self.cwd, p)
    }

    fn run(&mut self, line: &str, sys: &mut Sys) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if settings::on("term_history_keep") {
            sys.term_history.push(line.to_string());
            let max = settings::get("term_history") as usize;
            if sys.term_history.len() > max {
                let n = sys.term_history.len() - max;
                sys.term_history.drain(..n);
            }
        }
        let mut parts = line.splitn(2, ' ');
        let cmd = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim();
        let owned = split_args(rest);
        let args: Vec<&str> = owned.iter().map(|s| s.as_str()).collect();
        let arg0 = args.first().copied().unwrap_or("");
        match cmd {
            "help" => {
                let col = HELP.iter().map(|(c, _)| c.chars().count()).max().unwrap_or(0) + 2;
                for (c, d) in HELP {
                    self.out(&format!("  {c:<col$} {d}"), Tone::Normal);
                }
            }
            "clear" | "cls" => self.lines.clear(),
            "echo" => self.out(rest, Tone::Normal),
            "pwd" => self.out(&self.cwd.clone(), Tone::Normal),
            "cd" => {
                let target = if arg0.is_empty() { "/home/ghost".to_string() } else { self.path(arg0) };
                if sys.vfs.is_dir(&target) {
                    self.cwd = target;
                } else {
                    self.out(&format!("cd: {arg0}: not a directory"), Tone::Bad);
                }
            }
            "ls" | "dir" => {
                let p = if arg0.is_empty() { self.cwd.clone() } else { self.path(arg0) };
                match sys.vfs.list(&p) {
                    Ok(list) => {
                        for e in list {
                            if e.is_dir {
                                self.out(&format!("  {:<40} <dir>", format!("{}/", e.name)), Tone::Accent);
                            } else {
                                self.out(&format!("  {:<40} {:>10}", e.name, fs::human_size(e.size)), Tone::Normal);
                            }
                        }
                    }
                    Err(e) => self.out(&format!("ls: {}", e.msg()), Tone::Bad),
                }
            }
            "tree" => {
                let p = if arg0.is_empty() { self.cwd.clone() } else { self.path(arg0) };
                self.out(&p.clone(), Tone::Accent);
                self.tree(sys, &p, "", 0);
            }
            "cat" => match sys.vfs.read(&self.path(arg0)) {
                Ok(d) => {
                    let t = magic::identify(&d);
                    if t.category == magic::Category::Text || d.is_empty() {
                        self.out(&String::from_utf8_lossy(&d), Tone::Normal);
                    } else {
                        self.out(&format!("cat: binary file ({}); use hexdump", t.name), Tone::Warn);
                    }
                }
                Err(e) => self.out(&format!("cat: {}", e.msg()), Tone::Bad),
            },
            "hexdump" | "xxd" => match sys.vfs.read(&self.path(arg0)) {
                Ok(d) => {
                    for (k, chunk) in d.chunks(16).take(32).enumerate() {
                        let hex: String = chunk.iter().map(|b| format!("{b:02x} ")).collect();
                        let asc: String = chunk.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
                        self.out(&format!("{:08x}  {:<48} {}", k * 16, hex, asc), Tone::Normal);
                    }
                }
                Err(e) => self.out(&format!("hexdump: {}", e.msg()), Tone::Bad),
            },
            "write" | "append" => {
                if args.len() < 2 {
                    return self.out(&format!("usage: {cmd} <file> <text>"), Tone::Warn);
                }
                let p = self.path(arg0);
                let text_owned = args[1..].join(" ");
                let text = text_owned.as_str();
                let mut data = if cmd == "append" { sys.vfs.read(&p).unwrap_or_default() } else { Vec::new() };
                data.extend_from_slice(text.as_bytes());
                data.push(b'\n');
                if let Err(e) = sys.vfs.write(&p, &data) {
                    self.out(&format!("{cmd}: {}", e.msg()), Tone::Bad);
                }
            }
            "touch" => {
                let p = self.path(arg0);
                if !sys.vfs.exists(&p) {
                    if let Err(e) = sys.vfs.write(&p, b"") {
                        self.out(&format!("touch: {}", e.msg()), Tone::Bad);
                    }
                }
            }
            "mkdir" => {
                let p = self.path(arg0);
                if let Err(e) = sys.vfs.mkdir(&p) {
                    self.out(&format!("mkdir: {}", e.msg()), Tone::Bad);
                }
            }
            "rm" | "del" => {
                let p = self.path(arg0);
                if arg0.is_empty() || p == "/" {
                    return self.out("rm: refusing", Tone::Bad);
                }
                if let Err(e) = sys.vfs.remove_all(&p) {
                    self.out(&format!("rm: {}", e.msg()), Tone::Bad);
                }
            }
            "mv" | "cp" => {
                if args.len() < 2 {
                    return self.out(&format!("usage: {cmd} <from> <to>"), Tone::Warn);
                }
                let (a, mut b) = (self.path(args[0]), self.path(args[1]));
                if sys.vfs.is_dir(&b) {
                    b = fs::join(&b, fs::file_name(&a));
                }
                let r = if cmd == "mv" { sys.vfs.rename(&a, &b) } else { sys.vfs.copy(&a, &b) };
                if let Err(e) = r {
                    self.out(&format!("{cmd}: {}", e.msg()), Tone::Bad);
                }
            }
            "file" => {
                for a in if args.is_empty() { alloc::vec!["."] } else { args.clone() } {
                    let p = self.path(a);
                    if sys.vfs.is_dir(&p) {
                        self.out(&format!("{a}: directory"), Tone::Normal);
                        continue;
                    }
                    match sys.vfs.read(&p) {
                        Ok(d) => {
                            let t = magic::identify_named(&p, &d);
                            self.out(&format!("{a}: {} [{}]", t.name, t.mime), Tone::Normal);
                            if let Some(m) = magic::mismatch(&p, &t) {
                                self.out(&format!("  ! {m}"), Tone::Warn);
                            }
                        }
                        Err(e) => self.out(&format!("{a}: {}", e.msg()), Tone::Bad),
                    }
                }
            }
            "scan" => {
                let p = if arg0.is_empty() { self.cwd.clone() } else { self.path(arg0) };
                if sys.vfs.is_dir(&p) {
                    self.out(&format!("Watchdog: scanning {p} ..."), Tone::Accent);
                    let (n, hits) = crate::watchdog::scan_tree(&sys.vfs, &p);
                    for (path, f) in &hits {
                        self.out(&format!("  [{}] {} - {} ({})", f.severity.label(), path, f.rule, f.detail), Tone::Bad);
                    }
                    let tone = if hits.is_empty() { Tone::Ok } else { Tone::Warn };
                    self.out(&format!("{n} files scanned, {} findings", hits.len()), tone);
                } else {
                    match sys.vfs.read(&p) {
                        Ok(d) => {
                            let f = crate::watchdog::scan(&p, &d);
                            if f.is_empty() {
                                self.out(&format!("{arg0}: clean"), Tone::Ok);
                            }
                            for x in f {
                                self.out(&format!("{arg0}: [{}] {} - {}", x.severity.label(), x.rule, x.detail), Tone::Bad);
                            }
                        }
                        Err(e) => self.out(&format!("scan: {}", e.msg()), Tone::Bad),
                    }
                }
            }
            "quarantine" => match sys.vfs.list(crate::watchdog::QUARANTINE) {
                Ok(l) if !l.is_empty() => {
                    for e in l.iter().filter(|e| e.name.ends_with(".quarantined")) {
                        self.out(&format!("  {}", e.name), Tone::Warn);
                    }
                }
                _ => self.out("Quarantine is empty.", Tone::Ok),
            },
            "open" | "start" => {
                let p = self.path(arg0);
                if sys.vfs.is_dir(&p) {
                    sys.actions.push(Action::Open(AppId::Explorer, Some(p)));
                } else {
                    sys.open_file(&p);
                }
            }
            "app" => {
                let q = rest.to_lowercase();
                match super::ALL_APPS.iter().find(|a| a.name().to_lowercase().contains(&q) || a.keywords().contains(&q)) {
                    Some(&a) if !q.is_empty() => sys.actions.push(Action::Open(a, None)),
                    _ => self.out("app: no match. Apps: explorer, settings, terminal, task manager, watchdog, disk, archive, editor, image", Tone::Warn),
                }
            }
            "drivers" => {
                let rows: Vec<String> = sys
                    .drivers
                    .entries
                    .iter()
                    .map(|e| {
                        let m = e.driver.manifest();
                        format!("  {:<12} {:<28} {:<10} {}", m.id, m.name, m.kind.name(), e.state.label())
                    })
                    .collect();
                for r in rows {
                    self.out(&r, Tone::Normal);
                }
            }
            "driver" => {
                let Some(i) = sys.drivers.find(arg0) else {
                    return self.out("driver: unknown id (see 'drivers')", Tone::Bad);
                };
                match args.get(1).copied() {
                    Some("start") | Some("enable") => sys.actions.push(Action::StartDriver(i)),
                    Some("stop") => sys.actions.push(Action::StopDriver(i, false)),
                    Some("disable") => sys.actions.push(Action::StopDriver(i, true)),
                    _ => self.out("usage: driver <id> start|stop|disable", Tone::Warn),
                }
            }
            "lspci" => {
                let devs = crate::drivers::pci::DEVICES.lock().clone();
                for d in devs {
                    self.out(&format!("  {} {:04x}:{:04x} {} [{}]", d.location(), d.vendor, d.device, d.friendly(), d.class_name()), Tone::Normal);
                }
            }
            "mounts" | "df" => {
                let rows: Vec<String> = sys
                    .vfs
                    .mounts
                    .iter()
                    .map(|m| format!("  {:<20} {:<10} {:<4} {}", m.point, m.fs.fs_type(), if m.fs.read_only() { "ro" } else { "rw" }, m.label))
                    .collect();
                for r in rows {
                    self.out(&r, Tone::Normal);
                }
            }
            "net" | "ip" | "ifconfig" => {
                let st = crate::net::status();
                match &st.adapter {
                    None => self.out("No network adapter.", Tone::Dim),
                    Some(a) => {
                        self.out(&format!("{a}  {}", st.mac), Tone::Normal);
                        self.out(&format!("  link     {}", if st.link { "up" } else { "down" }), Tone::Normal);
                        self.out(&format!("  address  {}", st.ip.as_deref().unwrap_or("(waiting for DHCP)")), Tone::Normal);
                        self.out(&format!("  gateway  {}", st.gateway.as_deref().unwrap_or("-")), Tone::Normal);
                        self.out(&format!("  dns      {}", if st.dns.is_empty() { "-".to_string() } else { st.dns.join(", ") }), Tone::Normal);
                        let c = &st.counters;
                        self.out(&format!("  rx {} packets ({})  tx {} packets ({})", c.rx_packets, crate::fs::human_size(c.rx_bytes), c.tx_packets, crate::fs::human_size(c.tx_bytes)), Tone::Dim);
                    }
                }
                for w in crate::drivers::wifi::adapters() {
                    self.out(&format!("{}  (Wi-Fi: {})", w.name, w.status()), Tone::Dim);
                }
                if let Some(d) = crate::drivers::usbwifi::dongle() {
                    let id = d.driver();
                    let st = d.error.map(|e| format!("didn't start: {e}")).or_else(|| crate::drivers::wifi::running_status(id)).unwrap_or_else(|| "starting".into());
                    self.out(&format!("{} (USB)  (Wi-Fi: {st})", d.name), Tone::Dim);
                }
            }
            "fetch" | "curl" | "wget" => {
                if arg0.is_empty() {
                    self.out("usage: fetch <url> [file]", Tone::Bad);
                } else {
                    let t = crate::time::uptime_ms();
                    match crate::net::http::get(arg0, 64 << 20, &mut |_, _| {}) {
                        Ok(r) => {
                            let ms = (crate::time::uptime_ms() - t).max(1);
                            self.out(&format!("HTTP {}  {} in {} ms", r.status, crate::fs::human_size(r.body.len() as u64), ms), Tone::Ok);
                            if let Some(f) = args.get(1) {
                                match sys.vfs.write(&self.path(f), &r.body) {
                                    Ok(()) => self.out(&format!("saved to {}", self.path(f)), Tone::Ok),
                                    Err(e) => self.out(&format!("fetch: {}", e.msg()), Tone::Bad),
                                }
                            } else {
                                let text = String::from_utf8_lossy(&r.body[..r.body.len().min(2000)]).into_owned();
                                for l in text.lines().take(30) {
                                    self.out(l, Tone::Normal);
                                }
                            }
                        }
                        Err(e) => self.out(&format!("fetch: {e}"), Tone::Bad),
                    }
                }
            }
            "update" => sys.actions.push(Action::CheckUpdates(true)),
            "wifi" => match arg0 {
                "" | "list" | "status" => {
                    let st = crate::wifi::status();
                    match &st.adapter {
                        None => self.out("No Wi-Fi adapter with a working driver.", Tone::Dim),
                        Some(a) => {
                            let state = match (&st.phase, &st.ssid) {
                                (Some(crate::wifi::Phase::Connected), Some(s)) => format!("connected to {s} ({} dBm)", st.signal),
                                (Some(p), Some(s)) if *p != crate::wifi::Phase::Idle => format!("{p:?} {s}"),
                                (Some(p), _) => format!("{p:?}"),
                                _ => "-".into(),
                            };
                            self.out(&format!("{a}: {state}"), Tone::Normal);
                            if let Some(e) = &st.error {
                                self.out(&format!("  last error: {e}"), Tone::Warn);
                            }
                        }
                    }
                    for n in crate::wifi::networks() {
                        let bars = ["    ", "#   ", "##  ", "### ", "####"][n.bars as usize];
                        let mark = if n.connected { "*" } else if n.known { "+" } else { " " };
                        self.out(&format!(" {mark} {bars} {:>4} dBm  ch {:<3} {:<18} {}", n.signal, crate::wifi::ieee80211::channel_of(n.freq), n.security.label(), n.ssid), Tone::Normal);
                    }
                }
                "scan" => {
                    crate::wifi::scan();
                    self.out("Scanning... run `wifi` in a moment to see the list.", Tone::Dim);
                }
                "connect" => match args.get(1) {
                    Some(ssid) => {
                        let pw = args.get(2).cloned().unwrap_or_default();
                        crate::wifi::connect(ssid, &pw, "");
                        self.out(&format!("Connecting to {ssid}..."), Tone::Dim);
                    }
                    None => self.out("usage: wifi connect <name> [password]", Tone::Bad),
                },
                "disconnect" => crate::wifi::disconnect(),
                "forget" => match args.get(1) {
                    Some(ssid) => crate::wifi::forget(ssid),
                    None => self.out("usage: wifi forget <name>", Tone::Bad),
                },
                "selftest" => match crate::wifi::crypto::selftest() {
                    Ok(()) => self.out("Wi-Fi crypto self-test passed (PBKDF2, PRF, CCMP, AES key wrap).", Tone::Ok),
                    Err(e) => self.out(&format!("Wi-Fi crypto self-test FAILED: {e}"), Tone::Bad),
                },
                _ => self.out("usage: wifi [scan | connect <name> [password] | disconnect | forget <name> | selftest]", Tone::Bad),
            },
            "mem" | "free" => {
                let (u, t) = crate::heap::stats();
                self.out(&format!("heap: {} used / {} ({}%)", fs::human_size(u as u64), fs::human_size(t as u64), u * 100 / t.max(1)), Tone::Normal);
                self.out(&format!("system RAM: {}", fs::human_size(crate::boot_info().total_ram)), Tone::Normal);
            }
            "uptime" => {
                let s = crate::time::uptime_ms() / 1000;
                self.out(&format!("up {}h {:02}m {:02}s", s / 3600, s / 60 % 60, s % 60), Tone::Normal);
            }
            "date" => {
                let t = crate::ui::local_time();
                self.out(&format!("{} {:02}:{:02}:{:02}", crate::ui::format_date(&t), t.hour, t.minute, t.second), Tone::Normal);
            }
            "get" => match settings::def(arg0) {
                Some(d) => self.out(&format!("{} = {} ({})", d.key, settings::get(d.key), settings::value_label(d, settings::get(d.key))), Tone::Normal),
                None => self.out("get: unknown setting", Tone::Bad),
            },
            "set" => match (settings::def(arg0), args.get(1).and_then(|v| v.parse::<i32>().ok())) {
                (Some(d), Some(v)) => {
                    sys.actions.push(Action::SetSetting(d.key, v));
                    self.out(&format!("{} -> {v}", d.key), Tone::Ok);
                }
                _ => self.out("usage: set <key> <number>", Tone::Warn),
            },
            "log" | "dmesg" => {
                let n = arg0.parse::<usize>().unwrap_or(25);
                let lines: Vec<String> = crate::syslog::with(|l| {
                    l.iter().rev().take(n).rev().map(|e| format!("[{:>6}.{:03}] {}", e.ms / 1000, e.ms % 1000, e.text)).collect()
                });
                for l in lines {
                    self.out(&l, Tone::Dim);
                }
            }
            "history" => {
                let h = sys.term_history.clone();
                for (i, c) in h.iter().enumerate() {
                    self.out(&format!("  {:>4}  {c}", i + 1), Tone::Normal);
                }
            }
            "ghostfetch" | "neofetch" | "ver" => {
                let info = crate::boot_info();
                let (u, t) = crate::heap::stats();
                let s = crate::time::uptime_ms() / 1000;
                let art = ["   .-----.   ", "  /  o o  \\  ", "  |       |  ", "  |       |  ", "  \\/\\/\\/\\/  "];
                let facts = [
                    format!("ghost@gh.os.t"),
                    format!("OS:     GH.OS.T {}", env!("CARGO_PKG_VERSION")),
                    format!("CPU:    {}", info.cpu),
                    format!("Memory: {} / {} heap", fs::human_size(u as u64), fs::human_size(t as u64)),
                    format!("Uptime: {}m {}s  ·  {}x{}", s / 60, s % 60, info.fb.width, info.fb.height),
                ];
                for (a, f) in art.iter().zip(facts.iter()) {
                    self.out(&format!("{a}  {f}"), Tone::Accent);
                }
            }
            "exit" => self.close = true,
            "reboot" | "restart" => sys.actions.push(Action::Reboot),
            "shutdown" | "poweroff" => sys.actions.push(Action::Shutdown),
            "notify" => sys.notify("Terminal", rest, Level::Info),
            _ => self.out(&format!("{cmd}: command not found (try 'help')"), Tone::Bad),
        }
    }

    fn tree(&mut self, sys: &Sys, dir: &str, prefix: &str, depth: usize) {
        if depth > 6 {
            return;
        }
        let Ok(list) = sys.vfs.list(dir) else { return };
        let n = list.len();
        for (i, e) in list.iter().enumerate() {
            let last = i + 1 == n;
            let branch = if last { "`-- " } else { "|-- " };
            let tone = if e.is_dir { Tone::Accent } else { Tone::Normal };
            self.out(&format!("{prefix}{branch}{}", e.name), tone);
            if e.is_dir {
                let np = format!("{prefix}{}", if last { "    " } else { "|   " });
                self.tree(sys, &fs::join(dir, &e.name), &np, depth + 1);
            }
        }
    }

    fn complete(&mut self, sys: &Sys) {
        let start = self.input.rfind(' ').map(|i| i + 1).unwrap_or(0);
        let word = self.input[start..].to_string();
        let (dir, stem) = match word.rfind('/') {
            Some(i) => (self.path(&word[..i + 1]), &word[i + 1..]),
            None => (self.cwd.clone(), word.as_str()),
        };
        let Ok(list) = sys.vfs.list(&dir) else { return };
        let matches: Vec<_> = list.iter().filter(|e| e.name.starts_with(stem)).collect();
        if matches.len() == 1 {
            let add = &matches[0].name[stem.len()..];
            self.input.push_str(add);
            if matches[0].is_dir {
                self.input.push('/');
            }
            self.cursor = self.input.chars().count();
        } else if matches.len() > 1 {
            let names: Vec<&str> = matches.iter().map(|e| e.name.as_str()).collect();
            let p = format!("{}{}", self.prompt(), self.input);
            self.out(&p, Tone::Dim);
            self.out(&names.join("  "), Tone::Normal);
        }
    }
}

impl Session {
    /// Draw the session into `r`. Only the rows that are on screen are wrapped, so long
    /// scrollback costs nothing.
    fn draw_in(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, blink: bool) {
        let sc = scheme(th);
        let lh = settings::get("term_line_height").clamp(16, 30);
        let cw = Style::Mono.char_w();
        let pad = settings::get("term_padding").clamp(0, 40);
        let inner = r.inset(pad);
        let scrollbar = settings::on("term_scrollbar");
        let text_w = inner.w - if scrollbar { 10 } else { 0 };
        let cols = (text_w / cw).max(10) as usize;
        let visible = (inner.h / lh).max(1) as usize;
        let rows_of = |n: usize| -> usize { if n == 0 { 1 } else { n.div_ceil(cols) } };
        // prompt rows
        let prompt = self.prompt();
        let full: Vec<char> = format!("{prompt}{}", self.input).chars().collect();
        let mut prompt_rows = rows_of(full.len());
        let caret_pos = prompt.chars().count() + self.cursor;
        if caret_pos >= prompt_rows * cols {
            prompt_rows += 1;
        }
        let total: usize = self.lines.iter().map(|(l, _)| rows_of(l.chars().count())).sum::<usize>() + prompt_rows;
        let max_scroll = total.saturating_sub(visible) as i32;
        self.scroll = self.scroll.clamp(0, max_scroll);
        // rows from the bottom: skip `scroll` rows, take `visible`
        let skip = self.scroll as usize;
        let mut out: Vec<(String, Color, bool)> = Vec::with_capacity(visible); // (text, color, is prompt row)
        let mut idx = 0usize; // row index counted from the bottom
        let mut caret_row_from_bottom = None;
        // prompt (bottom-most rows)
        for k in (0..prompt_rows).rev() {
            if k * cols <= caret_pos && caret_pos < (k + 1) * cols {
                caret_row_from_bottom = Some(idx);
            }
            if idx >= skip && out.len() < visible {
                let row: String = full.iter().skip(k * cols).take(cols).collect();
                out.push((row, if k == 0 { sc.prompt } else { sc.text }, k == 0));
            }
            idx += 1;
        }
        'lines: for (l, tone) in self.lines.iter().rev() {
            let chars: Vec<char> = if idx + rows_of(l.len()) >= skip { l.chars().collect() } else { Vec::new() };
            let n = rows_of(if chars.is_empty() { l.chars().count() } else { chars.len() });
            for k in (0..n).rev() {
                if idx >= skip {
                    if out.len() >= visible {
                        break 'lines;
                    }
                    let row: String = chars.iter().skip(k * cols).take(cols).collect();
                    out.push((row, sc.tone(*tone), false));
                }
                idx += 1;
            }
        }
        // paint, top to bottom
        let top_pad = (visible - out.len().min(visible)) as i32;
        let _ = top_pad;
        for (k, (text, color, is_prompt)) in out.iter().rev().enumerate() {
            let y = inner.y + k as i32 * lh + (lh - 18) / 2;
            if *is_prompt {
                let pl = prompt.chars().count().min(text.chars().count());
                let p: String = text.chars().take(pl).collect();
                let rest: String = text.chars().skip(pl).collect();
                let w = font::draw(cv, inner.x, y, &p, sc.prompt, Style::Mono);
                font::draw(cv, inner.x + w, y, &rest, sc.text, Style::Mono);
            } else {
                font::draw(cv, inner.x, y, text, *color, Style::Mono);
            }
        }
        // caret
        if let Some(cr) = caret_row_from_bottom {
            if cr >= skip && cr < skip + out.len() && (blink || !settings::on("term_blink")) {
                let row_on_screen = out.len() - 1 - (cr - skip);
                let x = inner.x + (caret_pos % cols) as i32 * cw;
                let y = inner.y + row_on_screen as i32 * lh + (lh - 18) / 2;
                let c = sc.cursor;
                match settings::get("term_cursor") {
                    1 => cv.fill(Rect::new(x, y + 16, cw, 2), c),
                    2 => cv.fill(Rect::new(x, y, 2, 18), c),
                    3 => {
                        let b = Rect::new(x, y, cw, 18);
                        cv.fill(Rect::new(b.x, b.y, b.w, 1), c);
                        cv.fill(Rect::new(b.x, b.bottom() - 1, b.w, 1), c);
                        cv.fill(Rect::new(b.x, b.y, 1, b.h), c);
                        cv.fill(Rect::new(b.right() - 1, b.y, 1, b.h), c);
                    }
                    _ => cv.fill_a(Rect::new(x, y, cw, 18), c, 170),
                }
            }
        }
        // scrollbar
        if scrollbar && total > visible {
            let track_h = inner.h;
            let th_h = (track_h * visible as i32 / total as i32).max(24);
            let pos = (max_scroll - self.scroll) as i64 * (track_h - th_h) as i64 / max_scroll.max(1) as i64;
            cv.round_rect(Rect::new(inner.right() - 6, inner.y + pos as i32, 4, th_h), 2, sc.dim, 200);
        }
    }

    fn mouse_in(&mut self, ev: Mouse) -> bool {
        if let Mouse::Wheel { lines, .. } = ev {
            self.scroll += lines;
            return true;
        }
        false
    }

    fn key_in(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        self.scroll = 0;
        let n = self.input.chars().count();
        match k.key {
            Key::Enter => {
                let line = core::mem::take(&mut self.input);
                let p = format!("{}{}", self.prompt(), line);
                self.out(&p, Tone::Normal);
                self.cursor = 0;
                self.hist_pos = None;
                self.run(&line, sys);
            }
            Key::Char('l') if k.mods.ctrl => self.lines.clear(),
            Key::Char('c') if k.mods.ctrl => {
                let p = format!("{}{}^C", self.prompt(), self.input);
                self.out(&p, Tone::Dim);
                self.input.clear();
                self.cursor = 0;
            }
            Key::Char(c) if !c.is_control() => {
                let idx = self.input.char_indices().nth(self.cursor).map(|(i, _)| i).unwrap_or(self.input.len());
                self.input.insert(idx, c);
                self.cursor += 1;
            }
            Key::Backspace if self.cursor > 0 => {
                let idx = self.input.char_indices().nth(self.cursor - 1).map(|(i, _)| i).unwrap();
                self.input.remove(idx);
                self.cursor -= 1;
            }
            Key::Delete if self.cursor < n => {
                let idx = self.input.char_indices().nth(self.cursor).map(|(i, _)| i).unwrap();
                self.input.remove(idx);
            }
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(n),
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = n,
            Key::Tab => self.complete(sys),
            Key::Up | Key::Down => {
                let h = &sys.term_history;
                if h.is_empty() {
                    return true;
                }
                let pos = match (self.hist_pos, k.key) {
                    (None, Key::Up) => Some(h.len() - 1),
                    (Some(p), Key::Up) => Some(p.saturating_sub(1)),
                    (Some(p), Key::Down) if p + 1 < h.len() => Some(p + 1),
                    _ => None,
                };
                self.hist_pos = pos;
                self.input = pos.map(|p| h[p].clone()).unwrap_or_default();
                self.cursor = self.input.chars().count();
            }
            Key::PageUp => self.scroll += 10,
            _ => return false,
        }
        true
    }
}

// ---------------------------------------------------------------- color schemes

struct Scheme {
    bg: Color,
    text: Color,
    dim: Color,
    accent: Color,
    ok: Color,
    warn: Color,
    bad: Color,
    prompt: Color,
    cursor: Color,
}

impl Scheme {
    fn tone(&self, t: Tone) -> Color {
        match t {
            Tone::Normal => self.text,
            Tone::Dim => self.dim,
            Tone::Accent => self.accent,
            Tone::Ok => self.ok,
            Tone::Warn => self.warn,
            Tone::Bad => self.bad,
        }
    }
}


fn scheme(th: &Theme) -> Scheme {
    let mut s = match settings::get("term_scheme") {
        1 => Scheme { bg: 0x0C0C0C, text: 0xCCCCCC, dim: 0x767676, accent: 0x3B78FF, ok: 0x16C60C, warn: 0xC19C00, bad: 0xE74856, prompt: 0x3B78FF, cursor: 0xFFFFFF },
        2 => Scheme { bg: 0x282C34, text: 0xDCDFE4, dim: 0x5C6370, accent: 0x61AFEF, ok: 0x98C379, warn: 0xE5C07B, bad: 0xE06C75, prompt: 0xC678DD, cursor: 0xDCDFE4 },
        3 => Scheme { bg: 0x002B36, text: 0x93A1A1, dim: 0x586E75, accent: 0x268BD2, ok: 0x859900, warn: 0xB58900, bad: 0xDC322F, prompt: 0x2AA198, cursor: 0x93A1A1 },
        4 => Scheme { bg: 0x000000, text: 0x33FF66, dim: 0x1A8C3A, accent: 0x7CFFA0, ok: 0x7CFFA0, warn: 0xCCFF66, bad: 0xFF5555, prompt: 0x7CFFA0, cursor: 0x33FF66 },
        5 => Scheme { bg: 0xFAFAFA, text: 0x1E1E1E, dim: 0x7A7A7A, accent: 0x0451A5, ok: 0x107C10, warn: 0x986801, bad: 0xC50F1F, prompt: 0x0451A5, cursor: 0x1E1E1E },
        _ => Scheme { bg: blend(th.bg, 0x000000, 80), text: th.text, dim: th.dim, accent: th.accent, ok: th.ok, warn: th.warn, bad: th.bad, prompt: th.accent, cursor: th.accent },
    };
    s.cursor = match settings::get("term_cursor_color") {
        1 => s.text,
        2 => 0xFFFFFF,
        3 => 0xFFB000,
        4 => 0x33FF66,
        _ => s.cursor,
    };
    // text brightness: fade the text colors toward the background
    let b = settings::get("term_brightness").clamp(40, 100) as u32;
    if b < 100 {
        let k = (100 - b) * 255 / 100;
        for c in [&mut s.text, &mut s.dim, &mut s.accent, &mut s.ok, &mut s.warn, &mut s.bad, &mut s.prompt] {
            *c = blend(*c, s.bg, k);
        }
    }
    s
}

// ---------------------------------------------------------------- the tabbed window

const T_TAB: u32 = 100;
const T_TABX: u32 = 200;
const T_NEW: u32 = 1;
const T_GEAR: u32 = 2;
const T_SET: u32 = 1000;
const TABS_H: i32 = 34;

/// Settings shown in the gear panel (all live in Settings > Terminal too).
const PANEL: &[&str] = &[
    "term_scheme",
    "term_brightness",
    "term_cursor",
    "term_cursor_color",
    "term_blink",
    "term_prompt",
    "term_line_height",
    "term_opacity",
    "term_effect",
    "term_padding",
    "term_edge",
    "term_scrollbar",
];

pub struct Terminal {
    tabs: Vec<Session>,
    cur: usize,
    hits: crate::ui::widgets::Hits,
    hover: Option<u32>,
    panel: bool,
    panel_scroll: i32,
}

impl Terminal {
    pub fn new(_sys: &mut Sys) -> Self {
        Terminal { tabs: alloc::vec![Session::new()], cur: 0, hits: Default::default(), hover: None, panel: false, panel_scroll: 0 }
    }

    pub fn set_cwd(&mut self, dir: String) {
        self.tabs[self.cur].set_cwd(dir);
    }

    fn new_tab(&mut self) {
        let mut s = Session::new();
        s.cwd = self.tabs[self.cur].cwd.clone();
        self.tabs.push(s);
        self.cur = self.tabs.len() - 1;
    }

    fn close_tab(&mut self, i: usize) {
        if self.tabs.len() == 1 {
            self.tabs[0].close = true;
            return;
        }
        self.tabs.remove(i);
        self.cur = self.cur.min(self.tabs.len() - 1);
    }

    fn tab_title(s: &Session) -> String {
        let name = s.cwd.rsplit('/').find(|p| !p.is_empty()).unwrap_or("/");
        format!("{name}")
    }

    fn draw_panel(&mut self, cv: &mut Canvas, r: Rect, th: &Theme) {
        let w = 400.min(r.w - 20);
        let row_h = 44;
        let h = (PANEL.len() as i32 * row_h + 56).min(r.h - TABS_H - 16);
        let pr = Rect::new(r.right() - w - 10, r.y + TABS_H + 6, w, h);
        crate::ui::widgets::panel(cv, th, pr);
        self.hits.add(pr, T_SET - 1);
        font::draw(cv, pr.x + 18, pr.y + 14, "Terminal settings", th.text, Style::Bold);
        let old = cv.set_clip(Rect::new(pr.x, pr.y + 44, pr.w, pr.h - 50).intersect(&cv.clip()));
        let mut y = pr.y + 46 - self.panel_scroll;
        for (k, key) in PANEL.iter().enumerate() {
            let Some(d) = settings::def(key) else { continue };
            let row = Rect::new(pr.x + 8, y, pr.w - 16, row_h - 4);
            let tag = T_SET + k as u32 * 2;
            if self.hover == Some(tag) || self.hover == Some(tag + 1) {
                cv.round_rect(row, 6, th.hover, 255);
            }
            font::draw_fit(cv, row.x + 10, row.y + 11, d.label, th.text, Style::Body, row.w - 170);
            let v = settings::get(key);
            let value = settings::value_label(d, v);
            // [-] value [+]
            let minus = Rect::new(row.right() - 152, row.y + 6, 28, 28);
            let plus = Rect::new(row.right() - 34, row.y + 6, 28, 28);
            self.hits.add(minus, tag);
            self.hits.add(plus, tag + 1);
            font::draw_center(cv, minus.x, minus.w, minus.y + 4, "\u{2039}", th.dim, Style::Title);
            font::draw_center(cv, plus.x, plus.w, plus.y + 4, "\u{203A}", th.dim, Style::Title);
            font::draw_fit(cv, minus.right() + 4 + (90 - font::width(&value, Style::Small).min(86)) / 2, row.y + 13, &value, th.accent, Style::Small, 86);
            y += row_h;
        }
        cv.set_clip(old);
    }

    fn panel_change(&mut self, k: usize, up: bool, sys: &mut Sys) {
        let key = PANEL[k];
        let Some(d) = settings::def(key) else { return };
        let v = settings::get(key);
        let nv = match d.kind {
            settings::Kind::Toggle => (v == 0) as i32,
            settings::Kind::Choice(opts) => {
                let n = opts.len() as i32;
                (v + if up { 1 } else { n - 1 }) % n
            }
            settings::Kind::Slider { min, max, step, .. } => (v + if up { step } else { -step }).clamp(min, max),
        };
        settings::set(key, nv);
        crate::ui::save_settings(sys);
    }
}

impl App for Terminal {
    fn id(&self) -> AppId {
        AppId::Terminal
    }
    fn title(&self) -> String {
        format!("Terminal - {}", self.tabs[self.cur].cwd)
    }
    fn default_size(&self) -> (i32, i32) {
        (940, 580)
    }
    fn wants_close(&self) -> bool {
        self.tabs.len() == 1 && self.tabs[0].close
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        // closed tabs (exit command)
        if self.tabs.len() > 1 {
            if let Some(i) = self.tabs.iter().position(|t| t.close) {
                self.tabs.remove(i);
                self.cur = self.cur.min(self.tabs.len() - 1);
            }
        }
        let sc = scheme(th);
        let alpha = settings::get("term_opacity") as u32 * 255 / 100;
        // tab strip
        let strip = Rect::new(r.x, r.y, r.w, TABS_H);
        cv.fill(strip, th.bg);
        let tw = ((r.w - 90) / self.tabs.len().max(1) as i32).clamp(70, 200);
        for i in 0..self.tabs.len() {
            let tr = Rect::new(r.x + 6 + i as i32 * tw, r.y + 4, tw - 4, TABS_H - 4);
            if tr.right() > r.right() - 80 {
                break;
            }
            let active = i == self.cur;
            self.hits.add(tr, T_TAB + i as u32);
            if active {
                cv.round_rect(Rect::new(tr.x, tr.y, tr.w, tr.h + 6), 7, blend(sc.bg, th.bg, 255 - alpha), 255);
            } else if self.hover == Some(T_TAB + i as u32) {
                cv.round_rect(tr, 7, th.hover, 255);
            }
            crate::gfx::icons::draw(cv, crate::gfx::icons::Icon::Terminal, Rect::new(tr.x + 9, tr.y + 8, 14, 14), if active { th.accent } else { th.dim });
            let title = Self::tab_title(&self.tabs[i]);
            font::draw_fit(cv, tr.x + 30, tr.y + 7, &title, if active { th.text } else { th.dim }, Style::Small, tr.w - 58);
            let xb = Rect::new(tr.right() - 24, tr.y + 4, 20, 20);
            self.hits.add(xb, T_TABX + i as u32);
            if self.hover == Some(T_TABX + i as u32) {
                cv.round_rect(xb, 4, th.hover, 255);
            }
            font::draw_center(cv, xb.x, xb.w, xb.y + 2, "\u{00D7}", th.dim, Style::Body);
        }
        let nb = Rect::new((r.x + 6 + self.tabs.len() as i32 * tw).min(r.right() - 76), r.y + 5, 28, 24);
        self.hits.add(nb, T_NEW);
        if self.hover == Some(T_NEW) {
            cv.round_rect(nb, 5, th.hover, 255);
        }
        font::draw_center(cv, nb.x, nb.w, nb.y + 1, "+", th.text, Style::Title);
        let gear = Rect::new(r.right() - 40, r.y + 4, 30, 26);
        self.hits.add(gear, T_GEAR);
        if self.hover == Some(T_GEAR) || self.panel {
            cv.round_rect(gear, 5, th.hover, 255);
        }
        crate::gfx::icons::draw(cv, crate::gfx::icons::Icon::Gear, Rect::new(gear.x + 6, gear.y + 4, 18, 18), th.dim);
        // content
        let body = Rect::new(r.x, strip.bottom(), r.w, r.h - TABS_H);
        cv.fill_a(body, sc.bg, alpha);
        match settings::get("term_effect") {
            1 => {
                // scanlines
                let mut y = body.y;
                while y < body.bottom() {
                    cv.fill_a(Rect::new(body.x, y, body.w, 1), 0x000000, 60);
                    y += 3;
                }
            }
            2 => {
                // vignette: darker edges
                for k in 0..24 {
                    let a = (24 - k) as u32 * 4;
                    let e = Rect::new(body.x + k, body.y + k, body.w - 2 * k, body.h - 2 * k);
                    cv.fill_a(Rect::new(e.x, e.y, e.w, 1), 0x000000, a);
                    cv.fill_a(Rect::new(e.x, e.bottom() - 1, e.w, 1), 0x000000, a);
                    cv.fill_a(Rect::new(e.x, e.y, 1, e.h), 0x000000, a);
                    cv.fill_a(Rect::new(e.right() - 1, e.y, 1, e.h), 0x000000, a);
                }
            }
            _ => {}
        }
        let blink = sys.blink;
        self.tabs[self.cur].draw_in(cv, body, th, blink);
        match settings::get("term_edge") {
            1 => cv.fill_a(Rect::new(body.x, body.y, body.w, 1), th.border, 255),
            2 | 3 => {
                let c = sc.accent;
                let e = body.inset(2);
                let mut rings = alloc::vec![(e, 200u32)];
                if settings::get("term_edge") == 3 {
                    rings.push((e.inset(-1), 90));
                    rings.push((e.inset(1), 60));
                }
                for (rr, a) in &rings {
                    cv.fill_a(Rect::new(rr.x, rr.y, rr.w, 1), c, *a);
                    cv.fill_a(Rect::new(rr.x, rr.bottom() - 1, rr.w, 1), c, *a);
                    cv.fill_a(Rect::new(rr.x, rr.y, 1, rr.h), c, *a);
                    cv.fill_a(Rect::new(rr.right() - 1, rr.y, 1, rr.h), c, *a);
                }
            }
            _ => {}
        }
        if self.panel {
            self.draw_panel(cv, r, th);
        }
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Wheel { x, y, lines } => {
                if self.panel && self.hits.at(x, y).is_some_and(|(t, _)| t >= T_SET - 1) {
                    self.panel_scroll = (self.panel_scroll - lines * 30).max(0);
                    return true;
                }
                self.tabs[self.cur].mouse_in(ev)
            }
            Mouse::Down { x, y, .. } => {
                let hit = self.hits.at(x, y).map(|(t, _)| t);
                match hit {
                    Some(T_NEW) => self.new_tab(),
                    Some(T_GEAR) => self.panel = !self.panel,
                    Some(t) if (T_TABX..T_TABX + 100).contains(&t) => self.close_tab((t - T_TABX) as usize),
                    Some(t) if (T_TAB..T_TAB + 100).contains(&t) => self.cur = (t - T_TAB) as usize,
                    Some(t) if t >= T_SET => self.panel_change(((t - T_SET) / 2) as usize, (t - T_SET) % 2 == 1, sys),
                    Some(t) if t == T_SET - 1 => {}
                    _ => self.panel = false,
                }
                true
            }
            Mouse::Up { .. } => false,
        }
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        let ctrl_shift = k.mods.ctrl && k.mods.shift;
        match k.key {
            Key::Char('t') | Key::Char('T') if ctrl_shift => {
                self.new_tab();
                return true;
            }
            Key::Char('w') | Key::Char('W') if ctrl_shift => {
                let c = self.cur;
                self.close_tab(c);
                return true;
            }
            Key::Tab if k.mods.ctrl => {
                let n = self.tabs.len();
                self.cur = if k.mods.shift { (self.cur + n - 1) % n } else { (self.cur + 1) % n };
                return true;
            }
            Key::Escape if self.panel => {
                self.panel = false;
                return true;
            }
            _ => {}
        }
        self.tabs[self.cur].key_in(k, sys)
    }
}
