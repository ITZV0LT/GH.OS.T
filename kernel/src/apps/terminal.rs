//! Terminal: a command shell for files, drivers, Watchdog and system info.

use super::{Action, App, AppId, Level, Mouse, Sys};
use crate::fs::{self, magic};
use crate::gfx::font::{self, Style};
use crate::gfx::{Canvas, Rect, blend};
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

pub struct Terminal {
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

impl Terminal {
    pub fn new(_sys: &mut Sys) -> Self {
        let mut t = Terminal {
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

    pub fn set_cwd(&mut self, dir: String) {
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
                for (c, d) in HELP {
                    self.out(&format!("  {c:<32} {d}"), Tone::Normal);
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
                    self.out(&format!("{}  (Wi-Fi: detected, not supported yet)", w.name), Tone::Dim);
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

impl App for Terminal {
    fn id(&self) -> AppId {
        AppId::Terminal
    }
    fn title(&self) -> String {
        format!("Terminal - {}", self.cwd)
    }
    fn default_size(&self) -> (i32, i32) {
        (940, 560)
    }
    fn wants_close(&self) -> bool {
        self.close
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        let a = settings::get("term_opacity") as u32 * 255 / 100;
        cv.fill_a(r, blend(th.bg, 0x000000, 80), a);
        let lh = 20;
        let cw = Style::Mono.char_w();
        let inner = r.inset(12);
        let cols = (inner.w / cw).max(10) as usize;
        // Wrap all lines plus the prompt line.
        let mut rows: Vec<(String, Tone)> = Vec::new();
        for (l, t) in &self.lines {
            if l.is_empty() {
                rows.push((String::new(), *t));
            }
            let chars: Vec<char> = l.chars().collect();
            for c in chars.chunks(cols) {
                rows.push((c.iter().collect(), *t));
            }
        }
        let prompt = self.prompt();
        let full = format!("{prompt}{}", self.input);
        let chars: Vec<char> = full.chars().collect();
        let prompt_rows_start = rows.len();
        for c in chars.chunks(cols) {
            rows.push((c.iter().collect(), Tone::Normal));
        }
        if chars.is_empty() || chars.len() % cols == 0 && !chars.is_empty() && self.cursor == self.input.chars().count() {
            rows.push((String::new(), Tone::Normal));
        }
        let visible = (inner.h / lh) as usize;
        let max_scroll = rows.len().saturating_sub(visible) as i32;
        self.scroll = self.scroll.clamp(0, max_scroll);
        let start = (max_scroll - self.scroll) as usize;
        for (k, (text, tone)) in rows.iter().enumerate().skip(start).take(visible) {
            let y = inner.y + (k - start) as i32 * lh;
            let c = match tone {
                Tone::Normal => th.text,
                Tone::Dim => th.dim,
                Tone::Accent => th.accent,
                Tone::Ok => th.ok,
                Tone::Warn => th.warn,
                Tone::Bad => th.bad,
            };
            if k == prompt_rows_start {
                let pl = prompt.chars().count().min(text.chars().count());
                let p: String = text.chars().take(pl).collect();
                let rest: String = text.chars().skip(pl).collect();
                let w = font::draw(cv, inner.x, y, &p, th.accent, Style::Mono);
                font::draw(cv, inner.x + w, y, &rest, th.text, Style::Mono);
            } else {
                font::draw(cv, inner.x, y, text, c, Style::Mono);
            }
        }
        // caret
        let pos = prompt.chars().count() + self.cursor;
        let row = prompt_rows_start + pos / cols;
        if row >= start && row < start + visible && (sys.blink || !settings::on("term_blink")) {
            let x = inner.x + (pos % cols) as i32 * cw;
            let y = inner.y + (row - start) as i32 * lh;
            match settings::get("term_cursor") {
                1 => cv.fill(Rect::new(x, y + 16, cw, 2), th.accent),
                2 => cv.fill(Rect::new(x, y, 2, 18), th.accent),
                _ => cv.fill_a(Rect::new(x, y, cw, 18), th.accent, 170),
            }
        }
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, _sys: &mut Sys) -> bool {
        if let Mouse::Wheel { lines, .. } = ev {
            self.scroll += lines;
            return true;
        }
        false
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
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
