//! Networking: a network-card abstraction ([`Nic`]) that Ethernet drivers register with, and the
//! smoltcp TCP/IP stack on top of it (DHCP, DNS, TCP). Everything is polled from the main loop;
//! blocking helpers ([`resolve`], [`tcp::TcpStream`]) poll the stack themselves while they wait.

pub mod http;
pub mod rng;
pub mod tcp;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::{dhcpv4, dns};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr};
use spin::Mutex;

/// A network card, implemented by Ethernet drivers (e1000, rtl8168, ...).
pub trait Nic: Send {
    fn mac(&self) -> [u8; 6];
    fn link_up(&self) -> bool;
    /// Queue one Ethernet frame for transmission. Returns false if the ring is full.
    fn send(&mut self, frame: &[u8]) -> bool;
    /// Pass the next received frame (if any) to `f`. Returns false if nothing was waiting.
    fn recv(&mut self, f: &mut dyn FnMut(&[u8])) -> bool;
}

#[derive(Default, Clone)]
pub struct Counters {
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

pub(crate) struct Net {
    driver: &'static str,
    adapter: String,
    nic: Box<dyn Nic>,
    pub(crate) iface: Interface,
    pub(crate) sockets: SocketSet<'static>,
    dhcp: SocketHandle,
    dns: Option<SocketHandle>,
    ip: Option<Ipv4Cidr>,
    gateway: Option<Ipv4Address>,
    dns_servers: Vec<Ipv4Address>,
    counters: Counters,
}

pub(crate) static NET: Mutex<Option<Net>> = Mutex::new(None);

pub fn now() -> Instant {
    Instant::from_millis(crate::time::uptime_ms() as i64)
}

// ---------------------------------------------------------------- smoltcp device glue

struct Dev<'a> {
    nic: &'a mut dyn Nic,
    c: &'a mut Counters,
}

pub struct Rx(Vec<u8>);
pub struct Tx<'a> {
    nic: &'a mut dyn Nic,
    c: &'a mut Counters,
}

impl smoltcp::phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl smoltcp::phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = alloc::vec![0u8; len];
        let r = f(&mut buf);
        if self.nic.send(&buf) {
            self.c.tx_packets += 1;
            self.c.tx_bytes += len as u64;
        }
        r
    }
}

impl Device for Dev<'_> {
    type RxToken<'b> = Rx where Self: 'b;
    type TxToken<'b> = Tx<'b> where Self: 'b;

    fn receive(&mut self, _t: Instant) -> Option<(Rx, Tx<'_>)> {
        let mut got = None;
        self.nic.recv(&mut |f| got = Some(Vec::from(f)));
        let frame = got?;
        self.c.rx_packets += 1;
        self.c.rx_bytes += frame.len() as u64;
        Some((Rx(frame), Tx { nic: &mut *self.nic, c: &mut *self.c }))
    }

    fn transmit(&mut self, _t: Instant) -> Option<Tx<'_>> {
        Some(Tx { nic: &mut *self.nic, c: &mut *self.c })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(8);
        caps
    }
}

impl Net {
    /// Run the stack once. Returns true if anything happened.
    pub(crate) fn poll(&mut self) -> bool {
        let mut dev = Dev { nic: &mut *self.nic, c: &mut self.counters };
        let changed = self.iface.poll(now(), &mut dev, &mut self.sockets) != smoltcp::iface::PollResult::None;
        let event = self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).poll().map(|e| match e {
            dhcpv4::Event::Configured(c) => Some((c.address, c.router, c.dns_servers.iter().copied().collect::<Vec<_>>())),
            dhcpv4::Event::Deconfigured => None,
        });
        let had_event = event.is_some();
        match event {
            Some(Some((addr, router, servers))) => {
                crate::klog!("net: DHCP address {addr}, gateway {router:?}, dns {servers:?}");
                self.iface.update_ip_addrs(|a| {
                    a.clear();
                    let _ = a.push(IpCidr::Ipv4(addr));
                });
                match router {
                    Some(r) => {
                        let _ = self.iface.routes_mut().add_default_ipv4_route(r);
                    }
                    None => {
                        self.iface.routes_mut().remove_default_ipv4_route();
                    }
                }
                self.ip = Some(addr);
                self.gateway = router;
                self.dns_servers = servers;
                self.reset_dns();
                crate::ui::notify_later("Connected to the internet", &alloc::format!("{} - {}", self.adapter, addr.address()), crate::apps::Level::Success);
            }
            Some(None) => {
                if self.ip.is_some() {
                    crate::klog!("net: DHCP lease lost");
                }
                self.iface.update_ip_addrs(|a| a.clear());
                self.iface.routes_mut().remove_default_ipv4_route();
                self.ip = None;
                self.gateway = None;
                self.dns_servers.clear();
                self.reset_dns();
            }
            None => {}
        }
        changed || had_event
    }

    fn reset_dns(&mut self) {
        if let Some(h) = self.dns.take() {
            self.sockets.remove(h);
        }
        if !self.dns_servers.is_empty() {
            let servers: Vec<IpAddress> = self.dns_servers.iter().map(|&a| IpAddress::Ipv4(a)).collect();
            self.dns = Some(self.sockets.add(dns::Socket::new(&servers, (0..2).map(|_| None).collect::<Vec<_>>())));
        }
    }
}

// ---------------------------------------------------------------- public API

/// Called by an Ethernet driver once its card is running.
pub fn attach(driver: &'static str, adapter: String, mut nic: Box<dyn Nic>) {
    let mac = nic.mac();
    let mut counters = Counters::default();
    let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    config.random_seed = rng::u64();
    let iface = {
        let mut dev = Dev { nic: &mut *nic, c: &mut counters };
        Interface::new(config, &mut dev, now())
    };
    let mut sockets = SocketSet::new(Vec::new());
    let dhcp = sockets.add(dhcpv4::Socket::new());
    crate::klog!("net: {adapter} attached ({})", fmt_mac(mac));
    *NET.lock() = Some(Net {
        driver,
        adapter,
        nic,
        iface,
        sockets,
        dhcp,
        dns: None,
        ip: None,
        gateway: None,
        dns_servers: Vec::new(),
        counters,
    });
}

/// Called by a driver when it stops.
pub fn detach(driver: &str) {
    let mut n = NET.lock();
    if n.as_ref().is_some_and(|n| n.driver == driver) {
        *n = None;
        crate::klog!("net: {driver} detached");
    }
}

/// Run the stack (main loop). Returns true if packets moved.
pub fn poll() -> bool {
    match NET.try_lock() {
        Some(mut g) => g.as_mut().map(|n| n.poll()).unwrap_or(false),
        None => false,
    }
}

pub fn fmt_mac(m: [u8; 6]) -> String {
    alloc::format!("{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", m[0], m[1], m[2], m[3], m[4], m[5])
}

#[derive(Clone, Default)]
pub struct Status {
    pub adapter: Option<String>,
    pub mac: String,
    pub link: bool,
    pub ip: Option<String>,
    pub gateway: Option<String>,
    pub dns: Vec<String>,
    pub counters: Counters,
}

impl Status {
    pub fn online(&self) -> bool {
        self.link && self.ip.is_some()
    }
}

pub fn status() -> Status {
    let g = NET.lock();
    let Some(n) = g.as_ref() else { return Status::default() };
    Status {
        adapter: Some(n.adapter.clone()),
        mac: fmt_mac(n.nic.mac()),
        link: n.nic.link_up(),
        ip: n.ip.map(|a| alloc::format!("{a}")),
        gateway: n.gateway.map(|a| alloc::format!("{a}")),
        dns: n.dns_servers.iter().map(|a| alloc::format!("{a}")).collect(),
        counters: n.counters.clone(),
    }
}

pub fn online() -> bool {
    status().online()
}

/// Wait (polling the stack) until `f` returns Some or `timeout_ms` passes.
pub(crate) fn wait<T>(timeout_ms: u64, mut f: impl FnMut(&mut Net) -> Option<T>) -> Option<T> {
    let end = crate::time::uptime_ms() + timeout_ms;
    loop {
        {
            let mut g = NET.lock();
            let n = g.as_mut()?;
            n.poll();
            if let Some(v) = f(n) {
                return Some(v);
            }
        }
        if crate::time::uptime_ms() >= end {
            return None;
        }
        core::hint::spin_loop();
    }
}

/// Wait for DHCP to finish (up to `timeout_ms`).
pub fn wait_online(timeout_ms: u64) -> bool {
    wait(timeout_ms, |n| (n.ip.is_some() && n.nic.link_up()).then_some(())).is_some()
}

/// Resolve a host name (or dotted IPv4 literal) to an IPv4 address.
pub fn resolve(host: &str, timeout_ms: u64) -> Result<Ipv4Address, String> {
    if let Ok(a) = host.parse::<Ipv4Address>() {
        return Ok(a);
    }
    if !wait_online(timeout_ms) {
        return Err("no network connection".into());
    }
    let q = {
        let mut g = NET.lock();
        let n = g.as_mut().ok_or("no network adapter")?;
        let h = n.dns.ok_or("no DNS server")?;
        let cx = n.iface.context();
        n.sockets
            .get_mut::<dns::Socket>(h)
            .start_query(cx, host, smoltcp::wire::DnsQueryType::A)
            .map_err(|e| alloc::format!("DNS: {e:?}"))?
    };
    let r = wait(timeout_ms, |n| {
        let h = n.dns?;
        match n.sockets.get_mut::<dns::Socket>(h).get_query_result(q) {
            Ok(addrs) => Some(addrs.iter().find_map(|a| match a {
                IpAddress::Ipv4(v) => Some(*v),
                #[allow(unreachable_patterns)]
                _ => None,
            }).ok_or_else(|| String::from("no IPv4 address"))),
            Err(dns::GetQueryResultError::Pending) => None,
            Err(e) => Some(Err(alloc::format!("DNS lookup failed: {e:?}"))),
        }
    });
    r.unwrap_or_else(|| Err("DNS lookup timed out".into()))
}
