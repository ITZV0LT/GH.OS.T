//! tortest: exercise ghost-tor on the host against the live Tor network.
//!   cargo run --release -- [host] [port] [path] [streams at once] [file for the answer]
use ghost_tor::circuit::Chan;
use ghost_tor::{Client, Directory, Have, Link, Net};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::Digest;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug)]
struct AnyCert(Arc<rustls::crypto::CryptoProvider>);
impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// TLS to the relay over a non-blocking socket.
struct TlsLink {
    conn: rustls::ClientConnection,
    sock: TcpStream,
    cert: Option<[u8; 32]>,
}
impl TlsLink {
    fn push(&mut self) -> Result<(), String> {
        while self.conn.wants_write() {
            match self.conn.write_tls(&mut self.sock) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
    }
}
impl Link for TlsLink {
    fn send(&mut self, d: &[u8]) -> Result<(), String> {
        self.conn.writer().write_all(d).map_err(|e| e.to_string())?;
        self.push()
    }
    fn recv(&mut self, b: &mut [u8], wait: bool) -> Result<Option<usize>, String> {
        let end = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            self.push()?;
            match self.conn.reader().read(b) {
                Ok(n) => return Ok(Some(n)),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.to_string()),
            }
            match self.conn.read_tls(&mut self.sock) {
                Ok(0) => return Ok(Some(0)),
                Ok(_) => {
                    self.conn.process_new_packets().map_err(|e| e.to_string())?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if !wait {
                        return Ok(None);
                    }
                    if std::time::Instant::now() > end {
                        return Err("timed out".into());
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    fn peer_cert_sha256(&self) -> Option<[u8; 32]> {
        self.cert
    }
}

struct HostNet;
impl Net for HostNet {
    fn http_get(&mut self, ip: [u8; 4], port: u16, path: &str) -> Result<Vec<u8>, String> {
        let addr = std::net::SocketAddr::from((ip, port));
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(30))).ok();
        write!(s, "GET {path} HTTP/1.0\r\nHost: {}.{}.{}.{}\r\n\r\n", ip[0], ip[1], ip[2], ip[3]).map_err(|e| e.to_string())?;
        let mut v = Vec::new();
        s.read_to_end(&mut v).map_err(|e| e.to_string())?;
        let i = v.windows(4).position(|w| w == b"\r\n\r\n").ok_or("bad http")?;
        let head = String::from_utf8_lossy(&v[..i]).to_string();
        if !head.starts_with("HTTP/1.0 200") && !head.starts_with("HTTP/1.1 200") {
            return Err(head.lines().next().unwrap_or("").to_string());
        }
        Ok(v[i + 4..].to_vec())
    }
    fn connect(&mut self, ip: [u8; 4], port: u16) -> Result<Box<dyn Link>, String> {
        let p = Arc::new(rustls_rustcrypto::provider());
        let cfg = rustls::ClientConfig::builder_with_provider(p.clone()).with_safe_default_protocol_versions().unwrap().dangerous().with_custom_certificate_verifier(Arc::new(AnyCert(p))).with_no_client_auth();
        let name = ServerName::try_from("www.example.com").unwrap();
        let conn = rustls::ClientConnection::new(Arc::new(cfg), name).map_err(|e| e.to_string())?;
        let addr = std::net::SocketAddr::from((ip, port));
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| e.to_string())?;
        tcp.set_read_timeout(Some(Duration::from_secs(30))).ok();
        let mut s = rustls::StreamOwned::new(conn, tcp);
        while s.conn.is_handshaking() {
            s.conn.complete_io(&mut s.sock).map_err(|e| e.to_string())?;
        }
        let cert = s.conn.peer_certificates().and_then(|c| c.first()).map(|c| sha2::Sha256::digest(c.as_ref()).into());
        s.sock.set_nonblocking(true).map_err(|e| e.to_string())?;
        s.sock.set_nodelay(true).ok();
        Ok(Box::new(TlsLink { conn: s.conn, sock: s.sock, cert }))
    }
    fn now(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
    }
    fn random(&mut self, b: &mut [u8]) {
        getrandom::fill(b).unwrap();
    }
    fn log(&mut self, m: &str) {
        eprintln!("{m}");
    }
    fn load(&mut self, name: &str) -> Option<Vec<u8>> {
        std::fs::read(format!("target/{name}")).ok()
    }
    fn save(&mut self, name: &str, d: &[u8]) {
        let _ = std::fs::write(format!("target/{name}"), d);
    }
}

/// Launch a circuit (opening the link to the entry relay first if needed) and wait for it.
fn circuit(net: &mut HostNet, dir: &Directory, c: &mut Client, port: u16, token: &str) -> u16 {
    let t = std::time::Instant::now();
    loop {
        match c.have(net.now(), port, token) {
            Have::Ready(id) => {
                eprintln!("  circuit for {token} ready after {:?}", t.elapsed());
                return id;
            }
            Have::Building => {}
            Have::Nothing => {
                let p = dir.path(net, port, 0).expect("path");
                if !c.linked(&p.hops[0]) {
                    let link = net.connect(p.hops[0].ip, p.hops[0].port).expect("entry relay");
                    c.add_link(&p.hops[0], Chan::open(link, &p.hops[0], net.now()).expect("link handshake"), net.now());
                    eprintln!("  link to {} up after {:?}", p.names[0], t.elapsed());
                }
                eprintln!("  path {}", p.names.join(" -> "));
                let now = net.now();
                c.launch(p, Some(token), now, &mut |b| getrandom::fill(b).unwrap()).expect("launch");
            }
        }
        if !c.poll(net.now()) {
            std::thread::sleep(Duration::from_micros(200));
        }
        assert!(t.elapsed() < Duration::from_secs(40), "no circuit in 40 s");
    }
}

/// TLS (or plain HTTP) request over one Tor stream, advanced a step at a time.
struct Fetch {
    id: u32,
    tls: Option<rustls::ClientConnection>,
    out: Vec<u8>,
    got: Vec<u8>,
    done: Option<Duration>,
}

impl Fetch {
    fn new(c: &mut Client, circ: u16, host: &str, port: u16, path: &str, roots: &rustls::RootCertStore) -> Fetch {
        let id = c.begin(circ, host, port).expect("begin");
        let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: ghost-tor-test\r\nConnection: close\r\n\r\n");
        if port != 443 {
            return Fetch { id, tls: None, out: req.into_bytes(), got: Vec::new(), done: None };
        }
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider())).with_safe_default_protocol_versions().unwrap().with_root_certificates(roots.clone()).with_no_client_auth();
        let mut conn = rustls::ClientConnection::new(Arc::new(cfg), ServerName::try_from(host.to_string()).unwrap()).unwrap();
        conn.writer().write_all(req.as_bytes()).unwrap();
        Fetch { id, tls: Some(conn), out: Vec::new(), got: Vec::new(), done: None }
    }

    fn step(&mut self, c: &mut Client, t: std::time::Instant) -> bool {
        if self.done.is_some() {
            return false;
        }
        if let Some(tls) = self.tls.as_mut() {
            while tls.wants_write() {
                tls.write_tls(&mut self.out).unwrap();
            }
        }
        if !self.out.is_empty() {
            let n = c.write(self.id, &self.out).expect("write");
            self.out.drain(..n);
        }
        let mut b = [0u8; 16384];
        match c.read(self.id, &mut b) {
            Ok(None) => false,
            Ok(Some(0)) => {
                self.done = Some(t.elapsed());
                true
            }
            Ok(Some(n)) => {
                match self.tls.as_mut() {
                    Some(tls) => {
                        let mut r = &b[..n];
                        while !r.is_empty() {
                            tls.read_tls(&mut r).unwrap();
                            tls.process_new_packets().expect("tls");
                            let _ = tls.reader().read_to_end(&mut self.got);
                        }
                    }
                    None => self.got.extend_from_slice(&b[..n]),
                }
                true
            }
            Err(e) => {
                eprintln!("read error: {e}");
                self.done = Some(t.elapsed());
                true
            }
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let host = a.get(1).cloned().unwrap_or("check.torproject.org".into());
    let port: u16 = a.get(2).and_then(|p| p.parse().ok()).unwrap_or(443);
    let path = a.get(3).cloned().unwrap_or("/api/ip".into());
    let streams: usize = a.get(4).and_then(|p| p.parse().ok()).unwrap_or(1);
    let mut net = HostNet;
    let mut c = Client::new();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let t = std::time::Instant::now();
    let dir = match Directory::load(&mut net) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("FAILED: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("directory ({} relays) after {:?}", dir.relay_count(), t.elapsed());
    // two sites: the second only needs a circuit, over the same link
    for token in ["one", "two"] {
        let circ = circuit(&mut net, &dir, &mut c, port, token);
        let t = std::time::Instant::now();
        let mut f: Vec<Fetch> = (0..streams).map(|_| Fetch::new(&mut c, circ, &host, port, &path, &roots)).collect();
        let mut first = None;
        while f.iter().any(|x| x.done.is_none()) {
            let mut any = c.poll(net.now());
            for x in f.iter_mut() {
                any |= x.step(&mut c, t);
                if first.is_none() && !x.got.is_empty() {
                    first = Some(t.elapsed());
                }
            }
            if !any {
                std::thread::sleep(Duration::from_micros(200));
            }
            if t.elapsed() > Duration::from_secs(90) {
                eprintln!("gave up after 90 s");
                break;
            }
        }
        let total: usize = f.iter().map(|x| x.got.len()).sum();
        eprintln!("{token}: exit {:?}, first byte after {first:?}, {streams} streams, {total} bytes in {:?}; each done at {:?}", c.exit_name(token), t.elapsed(), f.iter().map(|x| x.done.map(|d| d.as_millis())).collect::<Vec<_>>());
        if token == "one" {
            println!("{}", String::from_utf8_lossy(&f[0].got[..f[0].got.len().min(900)]));
            if let Some(p) = a.get(5) {
                std::fs::write(p, &f[0].got).expect("write the answer");
            }
        }
        for x in &f {
            c.close(x.id);
        }
        c.tidy(net.now());
    }
}
