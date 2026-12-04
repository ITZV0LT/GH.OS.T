//! Tor client (in progress). The browser routes through [`connect`] when Tor is on.

use alloc::string::String;

/// A Tor stream to a host:port through a 3-hop circuit.
pub struct Stream {
    _private: (),
}

impl crate::net::tls::Transport for Stream {
    fn read_some(&mut self, _buf: &mut [u8]) -> Result<usize, String> {
        Err("Tor stream closed".into())
    }
    fn write_all(&mut self, _data: &[u8]) -> Result<(), String> {
        Err("Tor stream closed".into())
    }
}

/// Open a stream to `host:port` through Tor.
pub fn connect(_host: &str, _port: u16) -> Result<Stream, String> {
    Err("Tor isn't available yet".into())
}
