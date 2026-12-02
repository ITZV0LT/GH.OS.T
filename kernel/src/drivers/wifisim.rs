//! Simulated Wi-Fi card for testing in a VM. QEMU can't emulate a wireless chip, so the
//! developer tools run real access points (hostapd) on Linux's mac80211_hwsim virtual radios
//! and `tools/wifisim/bridge.py` makes GH.OS.T one more radio on that simulated air, reached
//! through a second emulated network card (MAC 02:57:49:xx). Everything above the chip -
//! scanning, WPA2/WPA3 handshakes, encryption, DHCP - runs exactly as on real hardware.
//!
//! Pipe protocol (Ethernet frames, ethertype 0x88B5): [type][freq u16 BE][signal i8][len u16 BE][802.11]
//! type 1 = transmit, 2 = receive, 3 = tune.

use super::{Driver, Kind, Manifest};
use crate::net::Nic;
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

static MANIFEST: Manifest = Manifest {
    id: "wifisim",
    name: "Simulated Wi-Fi (developer)",
    version: "0.1.0",
    kind: Kind::Network,
    description: "A virtual Wi-Fi card for testing in a VM against real access points (tools/wifisim).",
    essential: false,
};

const ETHERTYPE: u16 = 0x88B5;
const MAC: [u8; 6] = [0x02, 0x47, 0x48, 0x4F, 0x53, 0x54]; // "GHOST"

struct SimRadio {
    pipe: Box<dyn Nic>,
    freq: u16,
}

impl SimRadio {
    fn send(&mut self, typ: u8, frame: &[u8]) -> bool {
        let mut e = Vec::with_capacity(20 + frame.len());
        e.extend_from_slice(&[0xFF; 6]);
        e.extend_from_slice(&self.pipe.mac());
        e.extend_from_slice(&ETHERTYPE.to_be_bytes());
        e.push(typ);
        e.extend_from_slice(&self.freq.to_be_bytes());
        e.push(0);
        e.extend_from_slice(&(frame.len() as u16).to_be_bytes());
        e.extend_from_slice(frame);
        while e.len() < 60 {
            e.push(0);
        }
        self.pipe.send(&e)
    }
}

impl WifiHw for SimRadio {
    fn mac(&self) -> [u8; 6] {
        MAC
    }
    fn bands(&self) -> Bands {
        Bands { ghz2: true, ghz5: true }
    }
    fn set_channel(&mut self, freq: u16) {
        if freq != self.freq {
            self.freq = freq;
            self.send(3, &[]);
        }
    }
    fn tx(&mut self, frame: &[u8]) -> bool {
        self.send(1, frame)
    }
    fn rx(&mut self, f: &mut dyn FnMut(&[u8], i8, u16)) -> bool {
        let mut got = false;
        self.pipe.recv(&mut |e| {
            got = true;
            if e.len() < 20 || u16::from_be_bytes([e[12], e[13]]) != ETHERTYPE || e[14] != 2 {
                return;
            }
            let freq = u16::from_be_bytes([e[15], e[16]]);
            let signal = e[17] as i8;
            let len = u16::from_be_bytes([e[18], e[19]]) as usize;
            if e.len() >= 20 + len {
                f(&e[20..20 + len], signal, freq);
            }
        });
        got
    }
}

#[derive(Default)]
pub struct WifiSim {
    running: bool,
}

impl Driver for WifiSim {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        super::e1000::has_sim_pipe()
    }
    fn start(&mut self) -> Result<(), String> {
        let pipe = super::e1000::take_sim_pipe().ok_or("simulator pipe not found")?;
        let mut r = SimRadio { pipe, freq: 0 };
        r.set_channel(2412);
        crate::wifi::attach(MANIFEST.id, "Simulated Wi-Fi".into(), Box::new(r));
        self.running = true;
        Ok(())
    }
    fn stop(&mut self) {
        crate::wifi::detach(MANIFEST.id);
        self.running = false;
    }
    fn details(&self) -> String {
        if self.running { "connected to the hwsim bridge".into() } else { String::new() }
    }
}
