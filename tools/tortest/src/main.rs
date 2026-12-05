//! tortest: exercise ghost-tor on the host against the live Tor network.
//!   cargo run --release -- [host] [port] [path]
use ghost_tor::{Client, Link, Net};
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

struct TlsLink {
    s: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    cert: Option<[u8; 32]>,
}
impl Link for TlsLink {
    fn send(&mut self, d: &[u8]) -> Result<(), String> {
        self.s.write_all(d).map_err(|e| e.to_string())?;
        self.s.flush().map_err(|e| e.to_string())
    }
    fn recv(&mut self, b: &mut [u8]) -> Result<usize, String> {
        self.s.read(b).map_err(|e| e.to_string())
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
        let mut conn = rustls::ClientConnection::new(Arc::new(cfg), name).map_err(|e| e.to_string())?;
        let addr = std::net::SocketAddr::from((ip, port));
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| e.to_string())?;
        tcp.set_read_timeout(Some(Duration::from_secs(30))).ok();
        let mut s = rustls::StreamOwned::new(conn, tcp);
        while s.conn.is_handshaking() {
            s.conn.complete_io(&mut s.sock).map_err(|e| e.to_string())?;
        }
        let cert = s.conn.peer_certificates().and_then(|c| c.first()).map(|c| sha2::Sha256::digest(c.as_ref()).into());
        Ok(Box::new(TlsLink { s, cert }))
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

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let host = a.get(1).cloned().unwrap_or("check.torproject.org".into());
    let port: u16 = a.get(2).and_then(|p| p.parse().ok()).unwrap_or(80);
    let path = a.get(3).cloned().unwrap_or("/api/ip".into());
    let mut net = HostNet;
    let mut c = Client::new();
    let t = std::time::Instant::now();
    let id = match c.open(&mut net, &host, port) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("FAILED: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("stream open after {:?}", t.elapsed());
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: ghost-tor-test\r\nConnection: close\r\n\r\n");
    let mut out = Vec::new();
    if port == 443 {
        // TLS inside the Tor stream, like the browser does
        struct TorIo<'a> { c: &'a mut Client, id: u16 }
        impl Read for TorIo<'_> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> { self.c.read(self.id, b).map_err(std::io::Error::other) }
        }
        impl Write for TorIo<'_> {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> { self.c.write(self.id, b).map_err(std::io::Error::other)?; Ok(b.len()) }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider())).with_safe_default_protocol_versions().unwrap().with_root_certificates(roots).with_no_client_auth();
        let mut conn = rustls::ClientConnection::new(Arc::new(cfg), ServerName::try_from(host.clone()).unwrap()).unwrap();
        let mut io = TorIo { c: &mut c, id };
        let mut tls = rustls::Stream::new(&mut conn, &mut io);
        tls.write_all(req.as_bytes()).unwrap();
        let _ = tls.read_to_end(&mut out);
    } else {
        c.write(id, req.as_bytes()).unwrap();
        let mut buf = [0u8; 4096];
        loop {
            match c.read(id, &mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) => {
                    eprintln!("read error: {e}");
                    break;
                }
            }
        }
    }
    eprintln!("received {} bytes in {:?}", out.len(), t.elapsed());
    println!("{}", String::from_utf8_lossy(&out[..out.len().min(1500)]));
}
