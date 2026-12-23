//! Tor for GH.OS.T: the ghost-tor client (libs/ghost-tor) wired to the kernel's networking,
//! clock, random numbers and storage. The Browser routes through [`connect`] when Tor is on.
//!
//! One background task ([`serve`]) loads the directory, connects to the entry relay and builds
//! circuits; page loads tell it what they want ([`Want`]) and look for it in [`CLIENT`]. That
//! lock is only ever held for a moment, never while waiting, so requests run side by side.
//!
//! The directory cache (authority certificates, consensus, relay descriptors) and the entry
//! guards are kept in /system/config/tor/ so later starts are fast and keep the same guards,
//! like Tor Browser.

use crate::net::tcp::TcpStream;
use crate::net::tls::{TlsStream, Transport, Verify};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use embedded_io::{Read, Write};
use ghost_tor::circuit::Chan;
use ghost_tor::{Client, Directory, Have, Link, Net};
use sha2::{Digest, Sha256};
use spin::Mutex;

/// The kernel runs on one CPU: the client (and the TLS links inside it) never cross threads.
struct Shared(Option<Client>);
unsafe impl Send for Shared {}
static CLIENT: Mutex<Shared> = Mutex::new(Shared(None));
static DIR_NOW: Mutex<Option<Arc<Directory>>> = Mutex::new(None);
/// Files the Tor client keeps (name -> contents) and the ones changed since the last save.
static FILES: Mutex<BTreeMap<String, Vec<u8>>> = Mutex::new(BTreeMap::new());
static DIRTY: Mutex<Vec<String>> = Mutex::new(Vec::new());
static STATUS: Mutex<String> = Mutex::new(String::new());

pub const DIR: &str = "/system/config/tor";
const FILE_NAMES: &[&str] = &["tor-certs", "tor-consensus", "tor-guard", "tor-relays"];

/// Load the saved Tor state at boot.
pub fn load_state(vfs: &crate::fs::Vfs) {
    let mut f = FILES.lock();
    for n in FILE_NAMES {
        if let Ok(d) = vfs.read(&alloc::format!("{DIR}/{n}")) {
            f.insert((*n).into(), d);
        }
    }
}

/// Write changed Tor state (called from the desktop's tick).
pub fn save_state(vfs: &mut crate::fs::Vfs) {
    let names: Vec<String> = core::mem::take(&mut *DIRTY.lock());
    if names.is_empty() {
        return;
    }
    vfs.mkdir_all(DIR);
    let f = FILES.lock();
    for n in names {
        if let Some(d) = f.get(&n) {
            let _ = vfs.write(&alloc::format!("{DIR}/{n}"), d);
        }
    }
}

/// What Tor is doing (for status lines).
pub fn status() -> String {
    STATUS.lock().clone()
}

/// TCP to the entry relay that takes everything at once and sends it as the network allows, so
/// nobody waits while holding the Tor client.
struct Queued {
    tcp: TcpStream,
    out: Arc<Mutex<Vec<u8>>>,
}

impl Queued {
    fn push(&mut self) -> Result<(), String> {
        let mut out = self.out.lock();
        while !out.is_empty() {
            let n = self.tcp.try_write(&out).map_err(|e| alloc::format!("{e}"))?;
            if n == 0 {
                break;
            }
            out.drain(..n);
        }
        Ok(())
    }
}

impl Transport for Queued {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        crate::net::wait_until(30_000, || self.try_read_some(buf).transpose()).unwrap_or(Err("the entry relay didn't answer".into()))
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        self.out.lock().extend_from_slice(data);
        self.push()
    }
    fn try_read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, String> {
        self.push()?;
        self.tcp.try_read_some(buf)
    }
}

struct RelayLink {
    tls: TlsStream,
    out: Arc<Mutex<Vec<u8>>>,
    cert: Option<[u8; 32]>,
}

impl Link for RelayLink {
    fn send(&mut self, data: &[u8]) -> Result<(), String> {
        self.tls.write_all(data)
    }
    fn recv(&mut self, buf: &mut [u8], wait: bool) -> Result<Option<usize>, String> {
        if wait { self.tls.read(buf).map(Some) } else { self.tls.try_read_some(buf) }
    }
    fn backlog(&self) -> usize {
        self.out.lock().len()
    }
    fn peer_cert_sha256(&self) -> Option<[u8; 32]> {
        self.cert
    }
}

struct KernelNet;

/// Unix time in seconds (0 if the clock isn't set).
fn now_secs() -> u64 {
    let t = crate::drivers::rtc::epoch_now();
    if t > 1_600_000_000 { t as u64 } else { 0 }
}

impl Net for KernelNet {
    fn http_get(&mut self, ip: [u8; 4], port: u16, path: &str) -> Result<Vec<u8>, String> {
        let addr = smoltcp::wire::Ipv4Address::new(ip[0], ip[1], ip[2], ip[3]);
        let mut s = TcpStream::connect(addr, port, 10_000).map_err(|e| alloc::format!("{e}"))?;
        s.timeout_ms = 30_000;
        let req = alloc::format!("GET {path} HTTP/1.0\r\nHost: {}.{}.{}.{}\r\n\r\n", ip[0], ip[1], ip[2], ip[3]);
        Write::write_all(&mut s, req.as_bytes()).map_err(|e| alloc::format!("{e}"))?;
        let mut v = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(crate::net::tcp::NetError::Closed) => break,
                Ok(n) => {
                    v.extend_from_slice(&buf[..n]);
                    if v.len() > 16 << 20 {
                        return Err("directory response too large".into());
                    }
                }
                Err(e) => return Err(alloc::format!("{e}")),
            }
        }
        let i = v.windows(4).position(|w| w == b"\r\n\r\n").ok_or("bad directory response")?;
        if !v.starts_with(b"HTTP/1.0 200") && !v.starts_with(b"HTTP/1.1 200") {
            return Err(String::from_utf8_lossy(&v[..i.min(60)]).into_owned());
        }
        Ok(v[i + 4..].to_vec())
    }

    fn connect(&mut self, ip: [u8; 4], port: u16) -> Result<Box<dyn Link>, String> {
        let addr = smoltcp::wire::Ipv4Address::new(ip[0], ip[1], ip[2], ip[3]);
        let tcp = TcpStream::connect_with(addr, port, 10_000, 512 * 1024).map_err(|e| alloc::format!("{e}"))?;
        let out = Arc::new(Mutex::new(Vec::new()));
        // Relays use self-signed certificates; Tor checks their identity in its own handshake.
        let tls = TlsStream::connect_over(Queued { tcp, out: out.clone() }, "www.example.com", Verify::InProtocol)?;
        let cert = tls.peer_certs.first().map(|c| Sha256::digest(c).into());
        Ok(Box::new(RelayLink { tls, out, cert }))
    }

    fn now(&self) -> u64 {
        now_secs()
    }

    fn random(&mut self, buf: &mut [u8]) {
        crate::net::rng::fill(buf);
    }

    fn log(&mut self, msg: &str) {
        // (the paths of circuits stay out of the log on the drive)
        if msg.contains("->") {
            crate::private_log!("{msg}");
        } else {
            crate::klog!("{msg}");
        }
        // (paths are for the log; people want to know what it's waiting for)
        *STATUS.lock() = if msg.starts_with("tor: circuit") || msg.contains("connected after") { String::new() } else { msg.trim_start_matches("tor: ").to_string() };
    }

    fn load(&mut self, name: &str) -> Option<Vec<u8>> {
        FILES.lock().get(name).cloned()
    }

    fn save(&mut self, name: &str, data: &[u8]) {
        FILES.lock().insert(name.into(), data.to_vec());
        DIRTY.lock().push(name.into());
    }
}

// ---------------------------------------------------------------- circuits

/// Something a page load is waiting for: a circuit for a site and port.
struct Want {
    id: u32,
    site: String,
    port: u16,
    tries: u8,
    /// Why it can't be had.
    error: Option<String>,
}

static WANTS: Mutex<Vec<Want>> = Mutex::new(Vec::new());
static NEXT_WANT: AtomicU32 = AtomicU32::new(1);
/// The service task is running.
static SERVING: AtomicBool = AtomicBool::new(false);
/// Circuits kept ready for the next site.
const SPARES: usize = 2;
/// Building a circuit takes a second or two; one that takes this long won't finish.
const BUILD_SECS: u64 = 12;
/// The service task goes to sleep this long after it was last needed.
const REST_MS: u64 = 20_000;

fn client<T>(f: impl FnOnce(&mut Client) -> T) -> T {
    f(CLIENT.lock().0.get_or_insert_with(Client::new))
}

/// The background task: keeps the directory, the link to the entry relay and the circuits.
fn serve() {
    let mut net = KernelNet;
    let mut guard = 0;
    let mut link_fails = 0u8;
    let mut busy_until = crate::time::uptime_ms() + REST_MS;
    loop {
        let now_ms = crate::time::uptime_ms();
        let waiting = !WANTS.lock().is_empty();
        if waiting {
            busy_until = now_ms + REST_MS;
        } else if now_ms >= busy_until {
            break;
        }
        let now = net.now();
        // the directory first
        let dir = DIR_NOW.lock().clone().filter(|d| !d.stale(now));
        let dir = match dir {
            Some(d) => d,
            None => match Directory::load(&mut net) {
                Ok(d) => {
                    let d = Arc::new(d);
                    *DIR_NOW.lock() = Some(d.clone());
                    d
                }
                Err(e) => {
                    net.log(&alloc::format!("tor: {e}"));
                    for w in WANTS.lock().iter_mut() {
                        w.error = Some(e.clone());
                    }
                    if !waiting {
                        break;
                    }
                    crate::task::yield_now();
                    continue;
                }
            },
        };
        client(|c| {
            c.poll(now_secs());
            c.give_up_before(now.saturating_sub(BUILD_SECS));
            c.tidy(now);
        });
        // what's asked for and not on its way yet
        let mut want: Option<(u16, Option<String>)> = None;
        for w in WANTS.lock().iter_mut().filter(|w| w.error.is_none()) {
            if matches!(client(|c| c.have(now, w.port, &w.site)), Have::Nothing) {
                if w.tries >= 4 {
                    w.error = Some("couldn't build a circuit through the Tor network".into());
                    continue;
                }
                w.tries += 1;
                want = Some((w.port, Some(w.site.clone())));
                break;
            }
        }
        // then one ahead of need, so the next site opens faster
        if want.is_none() && client(|c| c.spares()) < SPARES {
            want = Some((443, None));
        }
        if let Some((port, site)) = want {
            if let Err(e) = build(&mut net, &dir, port, site.as_deref(), guard) {
                net.log(&alloc::format!("tor: {e}"));
                link_fails += 1;
                // the next entry relay, if this one keeps failing
                if link_fails % 2 == 0 {
                    guard += 1;
                }
                if link_fails as usize >= 2 * dir.guard_count() {
                    link_fails = 0;
                    for w in WANTS.lock().iter_mut() {
                        w.error = Some(alloc::format!("couldn't connect to the Tor network: {e}"));
                    }
                }
                if site.is_none() {
                    busy_until = busy_until.min(now_ms + 3000);
                }
            } else {
                link_fails = 0;
            }
        }
        if waiting { crate::task::idle() } else { crate::task::yield_now() }
    }
    SERVING.store(false, Ordering::Release);
}

/// Launch a circuit, connecting to its entry relay first if needed.
fn build(net: &mut KernelNet, dir: &Directory, port: u16, site: Option<&str>, guard: usize) -> Result<(), String> {
    let path = dir.path(net, port, guard)?;
    let entry = path.hops[0].clone();
    if !client(|c| c.linked(&entry)) {
        net.log(&alloc::format!("tor: connecting to the entry relay {}", path.names[0]));
        let t = crate::time::uptime_ms();
        let link = net.connect(entry.ip, entry.port)?;
        let chan = Chan::open(link, &entry, net.now())?;
        crate::klog!("tor: entry relay connected after {} ms", crate::time::uptime_ms() - t);
        client(|c| c.add_link(&entry, chan, now_secs()));
    }
    net.log(&alloc::format!("tor: circuit {}{}", path.names.join(" -> "), if site.is_none() { " (ahead of need)" } else { "" }));
    let now = net.now();
    client(|c| c.launch(path, site, now, &mut crate::net::rng::fill)).map(|_| ())
}

/// Make sure the service task runs.
fn wake() {
    if !SERVING.swap(true, Ordering::AcqRel) {
        crate::task::spawn("tor", serve);
    }
}

/// Get ready for browsing: load the directory and build a circuit, so the first page is quick.
pub fn warm_up() {
    if crate::net::online() {
        wake();
    }
}

/// A Tor stream to a host:port through a 3-hop circuit.
pub struct Stream {
    id: u32,
}

/// How long the other end may stay silent.
const SILENCE_MS: u64 = 40_000;

impl Transport for Stream {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        match crate::net::wait_until(SILENCE_MS, || self.try_read_some(buf).transpose()) {
            Some(r) => r,
            None if crate::task::cancelled() => Err("stopped".into()),
            None => Err("the site didn't answer in time".into()),
        }
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        let mut data = data;
        crate::net::wait_until(SILENCE_MS, || {
            let r = client(|c| {
                c.poll(now_secs());
                c.write(self.id, data)
            });
            match r {
                Ok(n) => {
                    data = &data[n..];
                    data.is_empty().then_some(Ok(()))
                }
                Err(e) => Some(Err(alloc::format!("Tor: {e}"))),
            }
        })
        .unwrap_or(Err("sending through Tor took too long".into()))
    }
    fn try_read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, String> {
        client(|c| {
            c.poll(now_secs());
            c.read(self.id, buf)
        })
        .map_err(|e| alloc::format!("Tor: {e}"))
    }
    fn quiet(&mut self) -> bool {
        client(|c| {
            c.poll(now_secs());
            c.alive(self.id)
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        client(|c| c.close(self.id));
    }
}

/// Takes a want off the list again, however its page load ends.
struct Asking(u32);
impl Drop for Asking {
    fn drop(&mut self) {
        WANTS.lock().retain(|w| w.id != self.0);
    }
}

/// Wait for a circuit for `site` and `port`.
fn circuit(site: &str, port: u16) -> Result<u16, String> {
    if let Have::Ready(id) = client(|c| {
        c.poll(now_secs());
        c.have(now_secs(), port, site)
    }) {
        return Ok(id);
    }
    let me = Asking(NEXT_WANT.fetch_add(1, Ordering::Relaxed));
    WANTS.lock().push(Want { id: me.0, site: site.into(), port, tries: 0, error: None });
    let r = crate::net::wait_until(90_000, || {
        wake();
        if let Some(e) = WANTS.lock().iter().find(|w| w.id == me.0).and_then(|w| w.error.clone()) {
            return Some(Err(e));
        }
        match client(|c| {
            c.poll(now_secs());
            c.have(now_secs(), port, site)
        }) {
            Have::Ready(id) => Some(Ok(id)),
            _ => None,
        }
    });
    r.unwrap_or_else(|| Err("the Tor network took too long to answer".into()))
}

/// Open a stream to `host:port` through Tor (the exit relay resolves the name, so DNS never
/// leaves through the local network). Streams with different `isolation` keys (the site being
/// visited) use different circuits.
pub fn connect(host: &str, port: u16, isolation: &str) -> Result<Stream, String> {
    if !crate::net::wait_online(8000) {
        return Err("no network connection".into());
    }
    for attempt in 0..3 {
        let circ = circuit(isolation, port).map_err(|e| alloc::format!("Tor: {e}"))?;
        let quiet = client(|c| c.quiet_secs(circ, now_secs()));
        let s = match client(|c| c.begin(circ, host, port)) {
            Ok(id) => Stream { id },
            Err(_) => continue,
        };
        // a link nothing came through for a while may have died unnoticed (the network changed,
        // the PC slept): make sure of it before relying on it
        if quiet >= 60 && attempt < 2 && crate::net::wait_until(6000, || client(|c| {
            c.poll(now_secs());
            c.answered(s.id).then_some(())
        })).is_none() {
            crate::klog!("tor: the link to the entry relay stopped working; connecting again");
            client(|c| c.drop_link(s.id, now_secs()));
            continue;
        }
        return Ok(s);
    }
    Err("Tor: the circuit closed".into())
}

/// New connections for `isolation` (a site) go through a fresh circuit (another exit relay).
pub fn new_circuit(isolation: &str) {
    client(|c| c.new_circuit(isolation));
}

/// The same for every site `gone` picks.
pub fn retire(gone: impl Fn(&str) -> bool) {
    client(|c| c.retire(gone));
}

/// The exit relay `isolation`'s connections go through.
pub fn exit_name(isolation: &str) -> Option<String> {
    client(|c| c.exit_name(isolation).map(Into::into))
}

/// Use fresh circuits for every site from now on ("new identity"). Running requests stop.
pub fn new_identity() {
    client(|c| c.new_identity());
}
