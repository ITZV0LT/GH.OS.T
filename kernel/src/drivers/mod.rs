//! GH.OS.T driver framework.
//!
//! Every driver is a self-contained module implementing [`Driver`] and describing itself with a
//! static [`Manifest`]. Drivers are registered in [`builtin_drivers`] (one line each) and can be
//! enabled, disabled, started or stopped at runtime from Settings > Drivers, Task Manager, or the
//! `driver` terminal command. Disabled drivers are remembered in `/system/config/drivers.conf`.
//!
//! To add a driver: create `drivers/<name>.rs`, implement `Driver`, add it to `builtin_drivers()`.

pub mod ahci;
pub mod ar9271;
pub mod backlight;
pub mod display;
pub mod e1000;
pub mod hda;
pub mod hid;
pub mod i2c_hid;
pub mod iwlwifi;
pub mod mt7601u;
pub mod mt7612u;
pub mod mt7921u;
pub mod mtusb;
pub mod nvme;
pub mod pci;
pub mod ps2;
pub mod rtc;
pub mod rtl8168;
pub mod rt2800;
pub mod rtl8188e;
pub mod rtl8192;
pub mod rtlusb;
pub mod rtsx;
pub mod rtw88;
pub mod sd;
pub mod sdhci;
pub mod serial_uart;
pub mod touchpad;
pub mod usblegacy;
pub mod usbwifi;
pub mod virtio;
pub mod vmmouse;
pub mod wifi;
pub mod xhci;
pub mod wifisim;

use crate::input::InputEvent;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(dead_code)] // Storage/Network/... are used by the Phase 2+ drivers
pub enum Kind {
    Bus,
    Input,
    Display,
    Storage,
    Network,
    Clock,
    Serial,
    Filesystem,
    Format,
    Security,
    /// ACPI, battery, power.
    Power,
    Audio,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Bus => "Bus",
            Kind::Input => "Input",
            Kind::Display => "Display",
            Kind::Storage => "Storage",
            Kind::Network => "Network",
            Kind::Clock => "Clock",
            Kind::Serial => "Serial",
            Kind::Filesystem => "Filesystem",
            Kind::Format => "Format",
            Kind::Security => "Security",
            Kind::Power => "Power",
            Kind::Audio => "Audio",
        }
    }
}

/// Static description of a driver. Mirrors what a loadable module's manifest will contain.
pub struct Manifest {
    pub id: &'static str,
    pub name: &'static str,
    pub version: &'static str,
    pub kind: Kind,
    pub description: &'static str,
    /// Essential drivers ask for confirmation before being disabled.
    pub essential: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum State {
    Running,
    Stopped,
    Disabled,
    NoDevice,
    Failed(String),
}

impl State {
    pub fn label(&self) -> String {
        match self {
            State::Running => "Running".into(),
            State::Stopped => "Stopped".into(),
            State::Disabled => "Disabled".into(),
            State::NoDevice => "No device".into(),
            State::Failed(e) => alloc::format!("Failed: {e}"),
        }
    }
}

pub trait Driver: Send {
    fn manifest(&self) -> &'static Manifest;
    /// Is the hardware this driver handles present?
    fn probe(&mut self) -> bool {
        true
    }
    fn start(&mut self) -> Result<(), String>;
    fn stop(&mut self) {}
    /// Called every iteration of the main loop while running (for polled devices).
    fn poll(&mut self, _out: &mut Vec<InputEvent>) {}
    /// Extra human-readable details (device found, resolution, ...).
    fn details(&self) -> String {
        String::new()
    }    /// Is this the driver for PCI device `d`? (Device Manager shows who runs what.)
    fn handles(&self, _d: &pci::Device) -> bool {
        false
    }
}

pub struct Entry {
    pub driver: Box<dyn Driver>,
    pub state: State,
}

pub struct Registry {
    pub entries: Vec<Entry>,
}

fn builtin_drivers() -> Vec<Box<dyn Driver>> {
    alloc::vec![
        Box::new(serial_uart::SerialUart),
        Box::new(pci::PciBus::default()),
        Box::new(crate::acpi::AcpiDriver::default()),
        Box::new(display::GopDisplay),
        Box::new(rtc::CmosRtc),
        Box::new(ps2::Ps2Keyboard::default()),
        Box::new(ps2::Ps2Mouse::default()),
        Box::new(i2c_hid::I2cHid::default()),
        Box::new(vmmouse::VmMouse::default()),
        Box::new(ahci::Ahci::default()),
        Box::new(nvme::Nvme::default()),
        Box::new(virtio::VirtioBlk::default()),
        Box::new(xhci::Xhci::default()),
        Box::new(sdhci::SdhciDriver::default()),
        Box::new(rtsx::RtsxDriver::default()),
        Box::new(hda::HdAudio::default()),
        Box::new(e1000::E1000::default()),
        Box::new(virtio::VirtioNet::default()),
        Box::new(wifisim::WifiSim::default()),
        Box::new(iwlwifi::IwlWifi::default()),
        Box::new(rtw88::Rtw88::default()),
        Box::new(rtl8188e::Rtl8188ee::default()),
        Box::new(rtl8168::Rtl8168::default()),
        Box::new(wifi::Wifi::default()),
    ]
}

impl Registry {
    pub fn new() -> Self {
        let entries = builtin_drivers()
            .into_iter()
            .map(|driver| Entry { driver, state: State::Stopped })
            .collect();
        Registry { entries }
    }

    /// Probe and start every driver that is not disabled in `disabled`.
    pub fn start_all(&mut self, disabled: &[String]) {
        for i in 0..self.entries.len() {
            let id = self.entries[i].driver.manifest().id;
            if disabled.iter().any(|d| d == id) {
                self.entries[i].state = State::Disabled;
                crate::klog!("driver {id}: disabled by configuration");
                continue;
            }
            self.start(i);
        }
    }

    pub fn start(&mut self, i: usize) {
        let e = &mut self.entries[i];
        let id = e.driver.manifest().id;
        if !e.driver.probe() {
            e.state = State::NoDevice;
            crate::klog!("driver {id}: no device");
            return;
        }
        e.state = match e.driver.start() {
            Ok(()) => {
                crate::klog!("driver {id}: running");
                State::Running
            }
            Err(err) => {
                crate::klog!("driver {id}: failed: {err}");
                State::Failed(err)
            }
        };
    }

    pub fn stop(&mut self, i: usize, disable: bool) {
        let e = &mut self.entries[i];
        if e.state == State::Running {
            e.driver.stop();
        }
        e.state = if disable { State::Disabled } else { State::Stopped };
        crate::klog!("driver {}: {}", e.driver.manifest().id, if disable { "disabled" } else { "stopped" });
    }

    pub fn find(&self, id: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.driver.manifest().id == id)
    }

    #[allow(dead_code)]
    pub fn is_running(&self, id: &str) -> bool {
        self.find(id).map(|i| self.entries[i].state == State::Running).unwrap_or(false)
    }

    pub fn poll(&mut self, out: &mut Vec<InputEvent>) {
        for e in &mut self.entries {
            if e.state == State::Running {
                e.driver.poll(out);
            }
        }
    }

    pub fn disabled_ids(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| e.state == State::Disabled)
            .map(|e| String::from(e.driver.manifest().id))
            .collect()
    }
}
