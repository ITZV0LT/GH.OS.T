//! TLS 1.2 / 1.3 client on top of [`TcpStream`], using rustls with pure-Rust cryptography.
//!
//! Website certificates are checked against Mozilla's root store (webpki-roots) using the
//! real-time clock, exactly like a desktop browser. [`Verify::InProtocol`] skips the X.509 check
//! for protocols that authenticate the peer themselves (Tor relays prove their identity inside
//! the Tor link handshake); handshake signatures are still verified.

use super::tcp::TcpStream;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use rustls::client::UnbufferedClientConnection;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::unbuffered::{AppDataRecord, ConnectionState, EncodeError, EncryptError};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    /// Normal web PKI validation (names, chains, dates).
    WebPki,
    /// The application protocol authenticates the peer (Tor).
    InProtocol,
}

#[derive(Debug)]
struct Clock;

impl rustls::time_provider::TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        let t = crate::drivers::rtc::epoch_now();
        (t > 1_600_000_000).then(|| UnixTime::since_unix_epoch(core::time::Duration::from_secs(t as u64)))
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    static P: spin::Once<Arc<rustls::crypto::CryptoProvider>> = spin::Once::new();
    P.call_once(|| Arc::new(rustls_rustcrypto::provider())).clone()
}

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

fn config(verify: Verify) -> Result<Arc<ClientConfig>, String> {
    static WEB: spin::Once<Arc<ClientConfig>> = spin::Once::new();
    static RAW: spin::Once<Arc<ClientConfig>> = spin::Once::new();
    let build = |v: Verify| -> Arc<ClientConfig> {
        let b = ClientConfig::builder_with_details(provider(), Arc::new(Clock)).with_safe_default_protocol_versions().expect("TLS versions");
        let mut cfg = match v {
            Verify::WebPki => {
                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                b.with_root_certificates(roots).with_no_client_auth()
            }
            Verify::InProtocol => b.dangerous().with_custom_certificate_verifier(Arc::new(AnyCert(provider()))).with_no_client_auth(),
        };
        cfg.alpn_protocols = Vec::new();
        // relays aren't addressed by name: send no server name (as Tor clients do)
        cfg.enable_sni = v == Verify::WebPki;
        Arc::new(cfg)
    };
    if verify == Verify::WebPki && rustls::time_provider::TimeProvider::current_time(&Clock).is_none() {
        return Err("the system clock isn't set, so website certificates can't be checked".into());
    }
    Ok(match verify {
        Verify::WebPki => WEB.call_once(|| build(Verify::WebPki)).clone(),
        Verify::InProtocol => RAW.call_once(|| build(Verify::InProtocol)).clone(),
    })
}

/// Explain a TLS failure in words people understand.
pub fn describe(e: &rustls::Error) -> String {
    use rustls::CertificateError as C;
    match e {
        rustls::Error::InvalidCertificate(c) => match c {
            C::Expired | C::ExpiredContext { .. } => "the site's security certificate has expired".into(),
            C::NotValidYet | C::NotValidYetContext { .. } => "the site's security certificate isn't valid yet (is the clock right?)".into(),
            C::UnknownIssuer => "the site's security certificate isn't issued by a trusted authority".into(),
            C::NotValidForName | C::NotValidForNameContext { .. } => "the security certificate belongs to a different site".into(),
            C::Revoked => "the site's security certificate was revoked".into(),
            other => alloc::format!("the site's security certificate is invalid ({other:?})"),
        },
        rustls::Error::AlertReceived(a) => alloc::format!("the server refused the secure connection ({a:?})"),
        rustls::Error::PeerIncompatible(p) => alloc::format!("the server's security settings aren't supported ({p:?})"),
        other => alloc::format!("secure connection failed: {other:?}"),
    }
}

/// A byte stream TLS can run over (a TCP connection or a Tor stream).
pub trait Transport {
    /// Read some bytes; 0 = end of stream.
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String>;
    fn write_all(&mut self, data: &[u8]) -> Result<(), String>;
    /// Read what has arrived, without waiting: None = nothing yet.
    fn try_read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, String> {
        self.read_some(buf).map(Some)
    }
    /// Still open, with nothing left to read (so another request can go over it)?
    fn quiet(&mut self) -> bool {
        false
    }
}

impl Transport for TcpStream {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        match embedded_io::Read::read(self, buf) {
            Ok(n) => Ok(n),
            Err(super::tcp::NetError::Closed) => Ok(0),
            Err(e) => Err(alloc::format!("{e}")),
        }
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        embedded_io::Write::write_all(self, data).map_err(|e| alloc::format!("{e}"))
    }
    fn try_read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, String> {
        match self.try_read(buf) {
            Err(super::tcp::NetError::Closed) => Ok(Some(0)),
            r => r.map_err(|e| alloc::format!("{e}")),
        }
    }
    fn quiet(&mut self) -> bool {
        TcpStream::quiet(self)
    }
}

/// A TLS client stream. Reads return 0 at the end of the stream.
pub struct TlsStream {
    tcp: alloc::boxed::Box<dyn Transport>,
    conn: UnbufferedClientConnection,
    inbuf: Vec<u8>,
    inlen: usize,
    outbuf: Vec<u8>,
    plain: Vec<u8>,
    plain_pos: usize,
    eof: bool,
    /// The peer's certificate chain (leaf first), once the handshake is done.
    pub peer_certs: Vec<Vec<u8>>,
}

impl TlsStream {
    /// Handshake over any transport (e.g. a Tor stream).
    pub fn connect_over<T: Transport + 'static>(io: T, server_name: &str, verify: Verify) -> Result<TlsStream, String> {
        let tcp: alloc::boxed::Box<dyn Transport> = alloc::boxed::Box::new(io);
        let name = ServerName::try_from(server_name.to_string()).map_err(|_| String::from("invalid server name"))?;
        let conn = UnbufferedClientConnection::new(config(verify)?, name).map_err(|e| describe(&e))?;
        let mut s = TlsStream { tcp, conn, inbuf: vec![0; 18 * 1024], inlen: 0, outbuf: vec![0; 18 * 1024], plain: Vec::new(), plain_pos: 0, eof: false, peer_certs: Vec::new() };
        s.pump(None, true, true)?;
        if let Some(certs) = s.conn.peer_certificates() {
            s.peer_certs = certs.iter().map(|c| c.as_ref().to_vec()).collect();
        }
        Ok(s)
    }

    /// Take in more bytes (`wait`: until there are some). Returns how many (0: the other side
    /// is done), None if nothing has arrived.
    fn fill(&mut self, wait: bool) -> Result<Option<usize>, String> {
        if self.inlen == self.inbuf.len() {
            self.inbuf.resize(self.inbuf.len() * 2, 0);
        }
        let to = &mut self.inbuf[self.inlen..];
        let n = if wait { Some(self.tcp.read_some(to)?) } else { self.tcp.try_read_some(to)? };
        self.inlen += n.unwrap_or(0);
        Ok(n)
    }

    fn send_out(&mut self, n: usize) -> Result<(), String> {
        let out = self.outbuf[..n].to_vec();
        self.tcp.write_all(&out)
    }

    /// Drive the state machine. With `data`, encrypt and send it once possible (returns after
    /// sending). Without, run until the handshake is done (`handshake`) or plaintext arrived.
    /// False: stopped because nothing more has arrived (only without `wait`).
    fn pump(&mut self, mut data: Option<&[u8]>, handshake: bool, wait: bool) -> Result<bool, String> {
        loop {
            let mut got_plain = false;
            let (discard, action) = {
                let status = self.conn.process_tls_records(&mut self.inbuf[..self.inlen]);
                let mut discard = status.discard;
                let state = status.state.map_err(|e| describe(&e))?;
                let action = match state {
                    ConnectionState::ReadTraffic(mut r) => {
                        while let Some(rec) = r.next_record() {
                            let AppDataRecord { discard: d, payload } = rec.map_err(|e| describe(&e))?;
                            discard += d;
                            self.plain.extend_from_slice(payload);
                            got_plain = true;
                        }
                        Action::Continue
                    }
                    ConnectionState::EncodeTlsData(mut e) => loop {
                        match e.encode(&mut self.outbuf) {
                            Ok(n) => break Action::Send(n),
                            Err(EncodeError::InsufficientSize(s)) => self.outbuf.resize(s.required_size, 0),
                            Err(err) => return Err(alloc::format!("TLS encode: {err:?}")),
                        }
                    },
                    ConnectionState::TransmitTlsData(t) => {
                        t.done();
                        Action::Continue
                    }
                    ConnectionState::BlockedHandshake => Action::Read,
                    ConnectionState::WriteTraffic(mut w) => {
                        if let Some(d) = data.take() {
                            let n = loop {
                                match w.encrypt(d, &mut self.outbuf) {
                                    Ok(n) => break n,
                                    Err(EncryptError::InsufficientSize(s)) => self.outbuf.resize(s.required_size, 0),
                                    Err(err) => return Err(alloc::format!("TLS encrypt: {err:?}")),
                                }
                            };
                            Action::SendThenDone(n)
                        } else if handshake || got_plain || !self.plain_left_empty() {
                            Action::Done
                        } else {
                            Action::Read
                        }
                    }
                    ConnectionState::PeerClosed | ConnectionState::Closed => {
                        self.eof = true;
                        Action::Done
                    }
                    _ => Action::Read,
                };
                (discard, action)
            };
            if discard > 0 {
                self.inbuf.copy_within(discard..self.inlen, 0);
                self.inlen -= discard;
            }
            match action {
                Action::Continue => {
                    if got_plain && data.is_none() && !handshake {
                        return Ok(true);
                    }
                }
                Action::Send(n) => self.send_out(n)?,
                Action::SendThenDone(n) => return self.send_out(n).map(|_| true),
                Action::Read => {
                    match self.fill(wait)? {
                        None => return Ok(false),
                        Some(0) => {
                            self.eof = true;
                            if handshake {
                                return Err("the server closed the connection during the handshake".into());
                            }
                            return Ok(true);
                        }
                        Some(_) => {}
                    }
                }
                Action::Done => {
                    if data.is_some() && self.eof {
                        return Err("connection closed".into());
                    }
                    return Ok(true);
                }
            }
        }
    }

    fn plain_left_empty(&self) -> bool {
        self.plain_pos >= self.plain.len()
    }

    pub fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        for chunk in data.chunks(16 * 1024) {
            self.pump(Some(chunk), false, true)?;
        }
        Ok(())
    }

    /// Read decrypted bytes; 0 means the stream ended.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        Ok(self.read_or(buf, true)?.unwrap_or(0))
    }

    fn read_or(&mut self, buf: &mut [u8], wait: bool) -> Result<Option<usize>, String> {
        if self.plain_left_empty() {
            self.plain.clear();
            self.plain_pos = 0;
            if self.eof {
                return Ok(Some(0));
            }
            let more = self.pump(None, false, wait)?;
            if self.plain_left_empty() {
                return Ok(if more { Some(0) } else { None });
            }
        }
        let n = buf.len().min(self.plain.len() - self.plain_pos);
        buf[..n].copy_from_slice(&self.plain[self.plain_pos..self.plain_pos + n]);
        self.plain_pos += n;
        Ok(Some(n))
    }
}

impl Transport for TlsStream {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        self.read(buf)
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        TlsStream::write_all(self, data)
    }
    fn try_read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, String> {
        self.read_or(buf, false)
    }
    fn quiet(&mut self) -> bool {
        !self.eof && self.plain_left_empty() && self.inlen == 0 && self.tcp.quiet()
    }
}

enum Action {
    Continue,
    Send(usize),
    SendThenDone(usize),
    Read,
    Done,
}

/// rustls-rustcrypto draws randomness through `getrandom`; feed it from the kernel RNG.
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
    let buf = unsafe { core::slice::from_raw_parts_mut(dest, len) };
    super::rng::fill(buf);
    Ok(())
}
