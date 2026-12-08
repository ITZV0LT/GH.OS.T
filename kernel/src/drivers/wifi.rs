//! Wi-Fi adapter detection. Finds every wireless card, names it and says which built-in driver
//! (if any) runs it, so Settings and the network flyout can tell "working", "driver failed"
//! and "no driver for this chip yet" apart.

use super::pci::Device;
use super::{Driver, Kind, Manifest};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

static MANIFEST: Manifest = Manifest {
    id: "wifi",
    name: "Wi-Fi adapters",
    version: "0.1.0",
    kind: Kind::Network,
    description: "Detects Intel, Realtek, MediaTek, Qualcomm and Broadcom Wi-Fi cards. Intel AX200, Realtek RTL8821CE and RTL8188EE connect through their built-in drivers, and RTL8188EU USB dongles through USB.",
    essential: false,
};

/// (vendor, device, name, firmware file)
const KNOWN: &[(u16, u16, &str, &str)] = &[
    (0x8086, 0x2723, "Intel Wi-Fi 6 AX200", "iwlwifi-cc-a0-77.ucode"),
    (0x10EC, 0xB821, "Realtek RTL8821CE", "rtw8821c_fw.bin"),
    (0x10EC, 0x8179, "Realtek RTL8188EE", "rtl8188efw.bin"),
    (0x10EC, 0xD723, "Realtek RTL8723DE", "rtw8723d_fw.bin"),
    (0x10EC, 0x8852, "Realtek RTL8852AE", "rtw8852a_fw.bin"),
    (0x10EC, 0xA85A, "Realtek RTL8852AE", "rtw8852a_fw.bin"),
    (0x10EC, 0xB852, "Realtek RTL8852BE", "rtw8852b_fw.bin"),
    (0x10EC, 0xB85B, "Realtek RTL8852BE", "rtw8852b_fw.bin"),
    (0x10EC, 0xC852, "Realtek RTL8852CE", "rtw8852c_fw.bin"),
    (0x10EC, 0xB851, "Realtek RTL8851BE", "rtw8851b_fw.bin"),
    (0x8086, 0x2725, "Intel Wi-Fi 6E AX210", "iwlwifi-ty-a0-gf-a0-89.ucode"),
    (0x8086, 0x02F0, "Intel Wi-Fi 6 AX201", "iwlwifi-QuZ-a0-hr-b0-77.ucode"),
    (0x8086, 0x06F0, "Intel Wi-Fi 6 AX201", "iwlwifi-QuZ-a0-hr-b0-77.ucode"),
    (0x8086, 0x34F0, "Intel Wi-Fi 6 AX201", "iwlwifi-Qu-b0-hr-b0-77.ucode"),
    (0x8086, 0xA0F0, "Intel Wi-Fi 6 AX201", "iwlwifi-QuZ-a0-hr-b0-77.ucode"),
    (0x8086, 0x51F0, "Intel Wi-Fi 6E AX211", "iwlwifi-so-a0-gf-a0-89.ucode"),
    (0x8086, 0x7A70, "Intel Wi-Fi 6E AX211", "iwlwifi-so-a0-gf-a0-89.ucode"),
    (0x8086, 0x2526, "Intel Wireless-AC 9260", "iwlwifi-9260-th-b0-jf-b0-46.ucode"),
    (0x8086, 0x9DF0, "Intel Wireless-AC 9560", "iwlwifi-9000-pu-b0-jf-b0-46.ucode"),
    (0x8086, 0x24FD, "Intel Wireless 8265", "iwlwifi-8265-36.ucode"),
    (0x10EC, 0xC822, "Realtek RTL8822CE", "rtw8822c_fw.bin"),
    (0x10EC, 0xB822, "Realtek RTL8822BE", "rtw8822b_fw.bin"),
    (0x10EC, 0xC821, "Realtek RTL8821CE", "rtw8821c_fw.bin"),
    (0x14C3, 0x7961, "MediaTek MT7921", "WIFI_RAM_CODE_MT7961_1.bin"),
    (0x14C3, 0x0616, "MediaTek MT7922", "WIFI_RAM_CODE_MT7922_1.bin"),
    (0x168C, 0x003E, "Qualcomm Atheros QCA6174", "ath10k-qca6174.bin"),
    (0x17CB, 0x1103, "Qualcomm QCNFA765", "ath11k-wcn6855.bin"),
];

pub struct Adapter {
    pub dev: Device,
    pub name: String,
    #[allow(dead_code)]
    pub firmware: Option<&'static str>,
    /// The built-in driver for this chip, if GH.OS.T has one.
    pub driver: Option<&'static str>,
}

/// Built-in Wi-Fi drivers: (driver id, vendor, device IDs).
const DRIVERS: &[(&str, u16, &[u16])] = &[
    ("iwlwifi", 0x8086, &[0x2723]),
    ("rtw88", 0x10EC, &[0xC821, 0xB821, 0xC820, 0xC82A, 0xC82B]),
    ("rtl8188ee", 0x10EC, &[0x8179]),
];

impl Adapter {
    /// What the adapter is doing, for Settings.
    pub fn status(&self) -> String {
        match self.driver {
            Some(d) => running_status(d).unwrap_or_else(|| format!("Driver \"{d}\" didn't start: see Settings > Drivers")),
            None => "No driver for this chip yet".into(),
        }
    }
}

/// "Working" or "Standing by" for a driver whose adapter runs; None if it doesn't.
pub fn running_status(driver: &str) -> Option<String> {
    crate::wifi::driver_state(driver).map(|active| {
        if active {
            match crate::wifi::status().adapter {
                Some(name) => format!("Working ({name})"),
                None => "Working".into(),
            }
        } else {
            "Standing by: another Wi-Fi adapter is in use".into()
        }
    })
}

/// Wireless network controllers on the PCI bus.
pub fn adapters() -> Vec<Adapter> {
    super::pci::find(|d| d.class == 0x02 && d.subclass == 0x80 || KNOWN.iter().any(|k| k.0 == d.vendor && k.1 == d.device))
        .into_iter()
        .map(|dev| {
            let k = KNOWN.iter().find(|k| k.0 == dev.vendor && k.1 == dev.device);
            Adapter {
                name: k.map(|k| String::from(k.2)).unwrap_or_else(|| format!("{} wireless adapter ({:04X})", dev.vendor_name(), dev.device)),
                firmware: k.map(|k| k.3),
                driver: DRIVERS.iter().find(|d| d.1 == dev.vendor && d.2.contains(&dev.device)).map(|d| d.0),
                dev,
            }
        })
        .collect()
}

#[derive(Default)]
pub struct Wifi {
    found: Vec<String>,
}

impl Driver for Wifi {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        !adapters().is_empty()
    }
    fn start(&mut self) -> Result<(), String> {
        self.found.clear();
        for a in adapters() {
            crate::klog!("wifi: {} ({:04X}:{:04X}) at {} - driver {}", a.name, a.dev.vendor, a.dev.device, a.dev.location(), a.driver.unwrap_or("none yet"));
            self.found.push(match a.driver {
                Some(d) => format!("{} (driver {d})", a.name),
                None => format!("{} (no driver yet)", a.name),
            });
        }
        Ok(())
    }
    fn details(&self) -> String {
        if self.found.is_empty() {
            "No adapters".into()
        } else {
            self.found.join(", ")
        }
    }
}
