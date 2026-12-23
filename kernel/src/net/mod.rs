//! Networking: a network-card abstraction ([`Nic`]) that Ethernet and Wi-Fi drivers register
//! with, and the smoltcp TCP/IP stack on top of it (DHCP, DNS, TCP). Every adapter gets its own
//! stack; connections go through the primary one (the first that's online). Everything is polled
//! from the main loop; blocking helpers ([`resolve`], [`tcp::TcpStream`]) poll while they wait.

pub mod http;
pub mod rng;
pub mod tcp;
pub mod tls;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::{dhcpv4, dns};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr};
use spin::Mutex;

/// A network card as seen by the IP stack: Ethernet frames in and out. Wi-Fi adapters translate
/// to and from 802.11 and report link-up only while associated.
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
    pub(crate) driver: &'static str,
    wireless: bool,
    link: bool,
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

/// Every attached adapter, in attach order (Ethernet drivers start before Wi-Fi).
pub(crate) static NETS: Mutex<Vec<Net>> = Mutex::new(Vec::new());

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
        // Link came up (cable plugged in / Wi-Fi associated): ask for an address right away.
        let link = self.nic.link_up();
        if link != self.link {
            self.link = link;
            crate::klog!("net: {} link {}", self.adapter, if link { "up" } else { "down" });
            self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).reset();
            if !link {
                self.deconfigure();
            }
        }
        let mut dev = Dev { nic: &mut *self.nic, c: &mut self.counters };
        let changed = self.iface.poll(now(), &mut dev, &mut self.sockets) != smoltcp::iface::PollResult::None;
        let event = self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).poll().map(|e| match e {
            dhcpv4::Event::Configured(c) => Some((c.address, c.router, c.dns_servers.iter().copied().collect::<Vec<_>>())),
            dhcpv4::Event::Deconfigured => None,
        });
        let had_event = event.is_some();
        match event {
            Some(Some((addr, router, servers))) => {
                crate::klog!("net: {} DHCP address {addr}, gateway {router:?}, dns {servers:?}", self.adapter);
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
                    crate::klog!("net: {} DHCP lease lost", self.adapter);
                }
                self.deconfigure();
            }
            None => {}
        }
        changed || had_event
    }

    fn deconfigure(&mut self) {
        self.iface.update_ip_addrs(|a| a.clear());
        self.iface.routes_mut().remove_default_ipv4_route();
        self.ip = None;
        self.gateway = None;
        self.dns_servers.clear();
        self.reset_dns();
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

    fn online(&self) -> bool {
        self.link && self.ip.is_some()
    }

    fn status(&self) -> Status {
        Status {
            adapter: Some(self.adapter.clone()),
            wireless: self.wireless,
            mac: fmt_mac(self.nic.mac()),
            link: self.link,
            ip: self.ip.map(|a| alloc::format!("{a}")),
            gateway: self.gateway.map(|a| alloc::format!("{a}")),
            dns: self.dns_servers.iter().map(|a| alloc::format!("{a}")).collect(),
            counters: self.counters.clone(),
        }
    }
}

// ---------------------------------------------------------------- public API

/// Called by a network driver once its card is running.
pub fn attach(driver: &'static str, adapter: String, wireless: bool, mut nic: Box<dyn Nic>) {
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
    let mut nets = NETS.lock();
    nets.retain(|n| n.driver != driver);
    nets.push(Net { driver, wireless, link: false, adapter, nic, iface, sockets, dhcp, dns: None, ip: None, gateway: None, dns_servers: Vec::new(), counters });
}

/// Called by a driver when it stops.
pub fn detach(driver: &str) {
    let mut nets = NETS.lock();
    let before = nets.len();
    nets.retain(|n| n.driver != driver);
    if nets.len() != before {
        crate::klog!("net: {driver} detached");
    }
}

/// Run every adapter's stack (main loop). Returns true if packets moved.
pub fn poll() -> bool {
    match NETS.try_lock() {
        Some(mut g) => g.iter_mut().fold(false, |acc, n| n.poll() | acc),
        None => false,
    }
}

pub fn fmt_mac(m: [u8; 6]) -> String {
    alloc::format!("{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", m[0], m[1], m[2], m[3], m[4], m[5])
}

#[derive(Clone, Default)]
pub struct Status {
    pub adapter: Option<String>,
    pub wireless: bool,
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

/// The adapter connections go through: the first online one, else the first with a link,
/// else the first.
pub(crate) fn primary(nets: &[Net]) -> Option<usize> {
    nets.iter().position(|n| n.online()).or_else(|| nets.iter().position(|n| n.link)).or(if nets.is_empty() { None } else { Some(0) })
}

/// Status of the primary adapter.
pub fn status() -> Status {
    let nets = NETS.lock();
    primary(&nets).map(|i| nets[i].status()).unwrap_or_default()
}

/// Status of every adapter.
pub fn adapters() -> Vec<Status> {
    NETS.lock().iter().map(|n| n.status()).collect()
}

pub fn online() -> bool {
    NETS.lock().iter().any(|n| n.online())
}

/// Wait (polling every adapter) until `f` returns Some, or `timeout_ms` passes, or the running
/// task is cancelled. No network lock is held while `f` runs.
pub(crate) fn wait_until<T>(timeout_ms: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = crate::time::uptime_ms() + timeout_ms;
    loop {
        crate::wifi::poll();
        poll();
        if let Some(v) = f() {
            return Some(v);
        }
        // a cancelled background task gives up (as a timeout)
        if crate::time::uptime_ms() >= end || crate::task::cancelled() {
            return None;
        }
        crate::task::idle();
    }
}

/// [`wait_until`], with `f` run on adapter `which` (None = primary); None if it's gone.
pub(crate) fn wait_on<T>(which: Option<&str>, timeout_ms: u64, mut f: impl FnMut(&mut Net) -> Option<T>) -> Option<T> {
    wait_until(timeout_ms, || {
        let mut nets = NETS.lock();
        let i = match which {
            Some(id) => nets.iter().position(|n| n.driver == id),
            None => primary(&nets),
        };
        let Some(i) = i else { return Some(None) };
        f(&mut nets[i]).map(Some)
    })
    .flatten()
}

/// Wait until some adapter is online (up to `timeout_ms`).
pub fn wait_online(timeout_ms: u64) -> bool {
    wait_on(None, timeout_ms, |n| n.online().then_some(())).is_some()
}

/// Names looked up in the last few minutes.
static NAMES: Mutex<Vec<(String, Ipv4Address, u64)>> = Mutex::new(Vec::new());
const NAME_MS: u64 = 5 * 60_000;

/// Forget the names looked up so far.
pub fn clear_names() {
    NAMES.lock().clear();
}

/// Resolve a host name (or dotted IPv4 literal) to an IPv4 address.
pub fn resolve(host: &str, timeout_ms: u64) -> Result<Ipv4Address, String> {
    if let Ok(a) = host.parse::<Ipv4Address>() {
        return Ok(a);
    }
    let now = crate::time::uptime_ms();
    {
        let mut n = NAMES.lock();
        n.retain(|x| now < x.2 + NAME_MS);
        if let Some(x) = n.iter().find(|x| x.0 == host) {
            return Ok(x.1);
        }
    }
    let ip = lookup(host, timeout_ms)?;
    let mut n = NAMES.lock();
    if n.len() >= 256 {
        n.remove(0);
    }
    n.push((host.into(), ip, now));
    Ok(ip)
}

fn lookup(host: &str, timeout_ms: u64) -> Result<Ipv4Address, String> {
    if !wait_online(timeout_ms) {
        return Err("no network connection".into());
    }
    let (q, id) = {
        let mut nets = NETS.lock();
        let i = primary(&nets).ok_or("no network adapter")?;
        let n = &mut nets[i];
        let h = n.dns.ok_or("no DNS server")?;
        let cx = n.iface.context();
        let q = n
            .sockets
            .get_mut::<dns::Socket>(h)
            .start_query(cx, host, smoltcp::wire::DnsQueryType::A)
            .map_err(|e| alloc::format!("DNS: {e:?}"))?;
        (q, n.driver)
    };
    let r = wait_on(Some(id), timeout_ms, |n| {
        let h = n.dns?;
        match n.sockets.get_mut::<dns::Socket>(h).get_query_result(q) {
            Ok(addrs) => Some(
                addrs
                    .iter()
                    .find_map(|a| match a {
                        IpAddress::Ipv4(v) => Some(*v),
                        #[allow(unreachable_patterns)]
                        _ => None,
                    })
                    .ok_or_else(|| String::from("no IPv4 address")),
            ),
            Err(dns::GetQueryResultError::Pending) => None,
            Err(e) => Some(Err(alloc::format!("DNS lookup failed: {e:?}"))),
        }
    });
    r.unwrap_or_else(|| Err("DNS lookup timed out".into()))
}

/// Send one UDP datagram to `addr:port` and wait (up to `timeout_ms`) for the first reply.
pub fn udp_exchange(addr: Ipv4Address, port: u16, payload: &[u8], timeout_ms: u64) -> Result<Vec<u8>, String> {
    use smoltcp::socket::udp;
    let (h, id) = {
        let mut nets = NETS.lock();
        let i = primary(&nets).ok_or("no network adapter")?;
        let n = &mut nets[i];
        let rx = udp::PacketBuffer::new(alloc::vec![udp::PacketMetadata::EMPTY; 4], alloc::vec![0u8; 2048]);
        let tx = udp::PacketBuffer::new(alloc::vec![udp::PacketMetadata::EMPTY; 4], alloc::vec![0u8; 2048]);
        let mut s = udp::Socket::new(rx, tx);
        let mut b = [0u8; 2];
        rng::fill(&mut b);
        let local = 49152 + (u16::from_le_bytes(b) % 16000);
        s.bind(local).map_err(|e| alloc::format!("UDP bind: {e:?}"))?;
        s.send_slice(payload, (IpAddress::Ipv4(addr), port)).map_err(|e| alloc::format!("UDP send: {e:?}"))?;
        (n.sockets.add(s), n.driver)
    };
    let r = wait_on(Some(id), timeout_ms, |n| {
        let mut buf = [0u8; 2048];
        match n.sockets.get_mut::<udp::Socket>(h).recv_slice(&mut buf) {
            Ok((len, _)) => Some(buf[..len].to_vec()),
            Err(_) => None,
        }
    });
    let mut nets = NETS.lock();
    if let Some(n) = nets.iter_mut().find(|n| n.driver == id) {
        n.sockets.remove(h);
    }
    r.ok_or_else(|| String::from("no reply"))
}
