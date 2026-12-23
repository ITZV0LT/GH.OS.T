//! TCP stream over smoltcp, implementing `embedded_io::{Read, Write}` so TLS can run on top of
//! it. Reads wait for data; writes only wait for room, never for the other side to confirm.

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
        Self::connect_with(ip, port, timeout_ms, 128 * 1024)
    }

    /// Connect with room for `window` bytes on their way to us (more suits a long, fast path).
    pub fn connect_with(ip: Ipv4Address, port: u16, timeout_ms: u64, window: usize) -> Result<Self, NetError> {
        let (handle, iface) = {
            let mut nets = NETS.lock();
            let i = primary(&nets).ok_or(NetError::NoNetwork)?;
            let n = &mut nets[i];
            let mut s = tcp::Socket::new(tcp::SocketBuffer::new(vec![0; window]), tcp::SocketBuffer::new(vec![0; 16 * 1024]));
            s.set_timeout(Some(smoltcp::time::Duration::from_millis(timeout_ms)));
            // small requests go out at once instead of waiting for earlier ones to be confirmed
            s.set_nagle_enabled(false);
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

    fn with<T>(&self, f: impl FnOnce(&mut super::Net, SocketHandle) -> T) -> Option<T> {
        let mut nets = NETS.lock();
        nets.iter_mut().find(|n| n.driver == self.iface).map(|n| f(n, self.handle))
    }

    /// Read what has arrived: None = nothing yet, 0 = the other side is done.
    pub fn try_read(&mut self, buf: &mut [u8]) -> Result<Option<usize>, NetError> {
        self.with(|n, h| {
            let s = n.sockets.get_mut::<tcp::Socket>(h);
            if s.can_recv() {
                s.recv_slice(buf).map(Some).map_err(|_| NetError::Closed)
            } else if !s.may_recv() {
                Ok(Some(0))
            } else {
                Ok(None)
            }
        })
        .unwrap_or(Err(NetError::Closed))
    }

    /// Send what there's room for; returns how much that was.
    pub fn try_write(&mut self, buf: &[u8]) -> Result<usize, NetError> {
        self.with(|n, h| {
            let s = n.sockets.get_mut::<tcp::Socket>(h);
            if !s.may_send() {
                return Err(NetError::Closed);
            }
            let k = if s.can_send() { s.send_slice(buf).map_err(|_| NetError::Closed)? } else { 0 };
            if k > 0 {
                n.poll();
            }
            Ok(k)
        })
        .unwrap_or(Err(NetError::Closed))
    }

    /// Still open both ways, with nothing waiting to be read?
    pub fn quiet(&self) -> bool {
        self.with(|n, h| {
            let s = n.sockets.get_mut::<tcp::Socket>(h);
            s.state() == tcp::State::Established && !s.can_recv()
        })
        .unwrap_or(false)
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
                let k = s.send_slice(buf).map_err(|_| NetError::Closed);
                n.poll();
                Some(k)
            } else {
                None
            }
        })
        .unwrap_or(Err(NetError::Timeout))
    }

    /// Wait until the other side has confirmed everything (nothing needs this to make progress).
    fn flush(&mut self) -> Result<(), NetError> {
        let h = self.handle;
        wait_on(Some(self.iface), self.timeout_ms, |n| {
            let s = n.sockets.get_mut::<tcp::Socket>(h);
            (s.send_queue() == 0 || !s.may_send()).then_some(())
        })
        .ok_or(NetError::Timeout)
    }
}

