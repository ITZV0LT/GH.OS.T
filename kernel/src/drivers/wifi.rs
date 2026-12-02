//! Wi-Fi adapter detection (groundwork). Finds the wireless card, identifies it and checks for
//! the firmware file a full driver will load from `/system/firmware`. Connecting to networks
//! needs the per-chip driver (Intel iwlwifi-class first), which is a later phase.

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
    description: "Detects Intel, Realtek, MediaTek, Qualcomm and Broadcom Wi-Fi cards and their firmware. Connecting is not supported yet.",
    essential: false,
};

/// (vendor, device, name, firmware file)
const KNOWN: &[(u16, u16, &str, &str)] = &[
    (0x8086, 0x2723, "Intel Wi-Fi 6 AX200", "iwlwifi-cc-a0-77.ucode"),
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

pub const FIRMWARE_DIR: &str = "/system/firmware";

pub struct Adapter {
    pub dev: Device,
    pub name: String,
    pub firmware: Option<&'static str>,
}

impl Adapter {
    pub fn firmware_present(&self, vfs: &crate::fs::Vfs) -> bool {
        self.firmware.is_some_and(|f| vfs.exists(&format!("{FIRMWARE_DIR}/{f}")))
    }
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
            crate::klog!("wifi: {} at {} - firmware {}", a.name, a.dev.location(), a.firmware.unwrap_or("unknown"));
            self.found.push(a.name);
        }
        Ok(())
    }
    fn details(&self) -> String {
        if self.found.is_empty() {
            "No adapters".into()
        } else {
            format!("{} (detected; connecting not supported yet)", self.found.join(", "))
        }
    }
}
