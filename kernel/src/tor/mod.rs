//! Tor for GH.OS.T: the ghost-tor client (libs/ghost-tor) wired to the kernel's networking,
//! clock, random numbers and storage. The Browser routes through [`connect`] when Tor is on.
//!
//! The directory cache (authority certificates, consensus) and the entry guard are kept in
//! /system/config/tor/ so later starts are fast and keep the same guard, like Tor Browser.

use crate::net::tcp::TcpStream;
use crate::net::tls::{TlsStream, Transport, Verify};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use embedded_io::{Read, Write};
use ghost_tor::{Client, Link, Net};
use sha2::{Digest, Sha256};
use spin::Mutex;

/// The kernel runs on one CPU: the client (and the TLS links inside it) never cross threads.
struct Shared(Client);
unsafe impl Send for Shared {}
static CLIENT: Mutex<Option<Shared>> = Mutex::new(None);
/// Files the Tor client keeps (name -> contents) and the ones changed since the last save.
static FILES: Mutex<BTreeMap<String, Vec<u8>>> = Mutex::new(BTreeMap::new());
static DIRTY: Mutex<Vec<String>> = Mutex::new(Vec::new());
static STATUS: Mutex<String> = Mutex::new(String::new());

pub const DIR: &str = "/system/config/tor";
const FILE_NAMES: &[&str] = &["tor-certs", "tor-consensus", "tor-guard"];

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

struct RelayLink {
    tls: TlsStream,
    cert: Option<[u8; 32]>,
}

impl Link for RelayLink {
    fn send(&mut self, data: &[u8]) -> Result<(), String> {
        self.tls.write_all(data)
    }
    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        self.tls.read(buf)
    }
    fn peer_cert_sha256(&self) -> Option<[u8; 32]> {
        self.cert
    }
}

struct KernelNet;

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
        let mut tcp = TcpStream::connect(addr, port, 10_000).map_err(|e| alloc::format!("{e}"))?;
        tcp.timeout_ms = 60_000;
        // Relays use self-signed certificates; Tor checks their identity in its own handshake.
        let tls = TlsStream::connect_over(tcp, "www.example.com", Verify::InProtocol)?;
        let cert = tls.peer_certs.first().map(|c| Sha256::digest(c).into());
        Ok(Box::new(RelayLink { tls, cert }))
    }

    fn now(&self) -> u64 {
        let t = crate::drivers::rtc::epoch_now();
        if t > 1_600_000_000 { t as u64 } else { 0 }
    }

    fn random(&mut self, buf: &mut [u8]) {
        crate::net::rng::fill(buf);
    }

    fn log(&mut self, msg: &str) {
        crate::klog!("{msg}");
        *STATUS.lock() = msg.trim_start_matches("tor: ").to_string();
    }

    fn load(&mut self, name: &str) -> Option<Vec<u8>> {
        FILES.lock().get(name).cloned()
    }

    fn save(&mut self, name: &str, data: &[u8]) {
        FILES.lock().insert(name.into(), data.to_vec());
        DIRTY.lock().push(name.into());
    }
}

/// A Tor stream to a host:port through a 3-hop circuit.
pub struct Stream {
    id: u32,
}

impl Transport for Stream {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        crate::task::lock(&CLIENT).as_mut().ok_or("Tor stopped")?.0.read(self.id, buf)
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        crate::task::lock(&CLIENT).as_mut().ok_or("Tor stopped")?.0.write(self.id, data)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(c) = crate::task::lock(&CLIENT).as_mut() {
            c.0.close(self.id);
        }
    }
}

/// Open a stream to `host:port` through Tor (the exit relay resolves the name, so DNS never
/// leaves through the local network). Streams with different `isolation` keys (the site being
/// visited) use different circuits.
pub fn connect(host: &str, port: u16, isolation: &str) -> Result<Stream, String> {
    if !crate::net::wait_online(8000) {
        return Err("no network connection".into());
    }
    let mut g = crate::task::lock(&CLIENT);
    let c = &mut g.get_or_insert_with(|| Shared(Client::new())).0;
    let id = c.open(&mut KernelNet, host, port, isolation).map_err(|e| alloc::format!("Tor: {e}"))?;
    Ok(Stream { id })
}

/// New connections for `isolation` (a site) go through a fresh circuit (another exit relay).
pub fn new_circuit(isolation: &str) {
    if let Some(c) = crate::task::lock(&CLIENT).as_mut() {
        c.0.new_circuit(isolation);
    }
}

/// Use fresh circuits for every site from now on ("new identity").
pub fn new_identity() {
    if let Some(c) = crate::task::lock(&CLIENT).as_mut() {
        c.0.new_identity();
    }
}
