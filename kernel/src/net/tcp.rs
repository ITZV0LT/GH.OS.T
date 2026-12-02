//! Blocking TCP stream over smoltcp, implementing `embedded_io::{Read, Write}` so TLS can run
//! on top of it.

use super::{NETS, primary, wait_on};
use alloc::vec;
use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp;
use smoltcp::wire::{IpAddress, Ipv4Address};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    Timeout,
    Closed,
    NoNetwork,
    Refused,
}

impl core::fmt::Display for NetError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            NetError::Timeout => "connection timed out",
            NetError::Closed => "connection closed",
            NetError::NoNetwork => "no network connection",
            NetError::Refused => "connection refused",
        })
    }
}

impl core::error::Error for NetError {}

impl embedded_io::Error for NetError {
    fn kind(&self) -> embedded_io::ErrorKind {
        match self {
            NetError::Timeout => embedded_io::ErrorKind::TimedOut,
            NetError::Closed => embedded_io::ErrorKind::ConnectionReset,
            NetError::NoNetwork => embedded_io::ErrorKind::NotConnected,
            NetError::Refused => embedded_io::ErrorKind::ConnectionRefused,
        }
    }
}

pub struct TcpStream {
    handle: SocketHandle,
    /// Adapter (driver id) the connection lives on.
    iface: &'static str,
    /// Per-operation timeout.
    pub timeout_ms: u64,
}

impl TcpStream {
    pub fn connect(ip: Ipv4Address, port: u16, timeout_ms: u64) -> Result<Self, NetError> {
        let (handle, iface) = {
            let mut nets = NETS.lock();
            let i = primary(&nets).ok_or(NetError::NoNetwork)?;
            let n = &mut nets[i];
            let mut s = tcp::Socket::new(tcp::SocketBuffer::new(vec![0; 64 * 1024]), tcp::SocketBuffer::new(vec![0; 16 * 1024]));
            s.set_timeout(Some(smoltcp::time::Duration::from_millis(timeout_ms)));
            let local = 49152 + (super::rng::u64() % 16000) as u16;
            let cx = n.iface.context();
            if s.connect(cx, (IpAddress::Ipv4(ip), port), local).is_err() {
                return Err(NetError::NoNetwork);
            }
            (n.sockets.add(s), n.driver)
        };
        let st = TcpStream { handle, iface, timeout_ms };
        let ok = wait_on(Some(iface), timeout_ms, |n| {
            let s = n.sockets.get_mut::<tcp::Socket>(handle);
            match s.state() {
                tcp::State::Established => Some(Ok(())),
                tcp::State::Closed => Some(Err(NetError::Refused)),
                _ => None,
            }
        });
        match ok {
            Some(Ok(())) => Ok(st),
            Some(Err(e)) => Err(e),
            None => Err(NetError::Timeout),
        }
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        let mut nets = NETS.lock();
        if let Some(n) = nets.iter_mut().find(|n| n.driver == self.iface) {
            n.sockets.get_mut::<tcp::Socket>(self.handle).abort();
            n.poll();
            n.sockets.remove(self.handle);
        }
    }
}

impl embedded_io::ErrorType for TcpStream {
    type Error = NetError;
}

impl embedded_io::Read for TcpStream {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let h = self.handle;
        wait_on(Some(self.iface), self.timeout_ms, |n| {
            let s = n.sockets.get_mut::<tcp::Socket>(h);
            if s.can_recv() {
                Some(s.recv_slice(buf).map_err(|_| NetError::Closed))
            } else if !s.may_recv() {
                Some(Ok(0)) // remote closed: end of stream
            } else {
                None
            }
        })
        .unwrap_or(Err(NetError::Timeout))
    }
}

impl embedded_io::Write for TcpStream {
    fn write(&mut self, buf: &[u8]) -> Result<usize, NetError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let h = self.handle;
        wait_on(Some(self.iface), self.timeout_ms, |n| {
            let s = n.sockets.get_mut::<tcp::Socket>(h);
            if !s.may_send() {
                Some(Err(NetError::Closed))
            } else if s.can_send() {
                Some(s.send_slice(buf).map_err(|_| NetError::Closed))
            } else {
                None
            }
        })
        .unwrap_or(Err(NetError::Timeout))
    }

    fn flush(&mut self) -> Result<(), NetError> {
        let h = self.handle;
        wait_on(Some(self.iface), self.timeout_ms, |n| {
            n.poll();
            let s = n.sockets.get_mut::<tcp::Socket>(h);
            (s.send_queue() == 0 || !s.may_send()).then_some(())
        })
        .ok_or(NetError::Timeout)
    }
}

