//! fakewin: a stand-in for Windows Boot Manager in VM tests. Like Windows, it makes sure the
//! firmware boot menu has a "Windows Boot Manager" entry pointing at
//! \EFI\Microsoft\Boot\bootmgfw.efi on its own partition and that the entry starts first, then
//! it says "Windows" started and waits. Copy it to \EFI\Microsoft\Boot\bootmgfw.efi (and
//! \EFI\Boot\bootx64.efi) of a test disk's EFI system partition.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use uefi::prelude::*;
use uefi::proto::device_path::DevicePath;
use uefi::proto::loaded_image::LoadedImage;
use uefi::runtime::{self, VariableAttributes, VariableVendor};

const ENTRY: u16 = 0x2001;

fn say(s: &str) {
    let mut buf = [0u16; 128];
    for line in s.split('\n') {
        let mut n = 0;
        for c in line.encode_utf16().chain("\r\n".encode_utf16()) {
            if n + 1 < buf.len() {
                buf[n] = c;
                n += 1;
            }
        }
        buf[n] = 0;
        if let Ok(cs) = uefi::CStr16::from_u16_with_nul(&buf[..=n]) {
            uefi::system::with_stdout(|out| {
                let _ = out.output_string(cs);
            });
        }
    }
}

/// The full device path of our partition, then \EFI\Microsoft\Boot\bootmgfw.efi.
fn our_path() -> Option<Vec<u8>> {
    let dev = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle()).ok()?.device()?;
    let dp = boot::open_protocol_exclusive::<DevicePath>(dev).ok()?;
    let mut out = dp.as_bytes().to_vec();
    out.truncate(out.len().checked_sub(4)?); // the end node goes after the file
    let path: Vec<u16> = "\\EFI\\Microsoft\\Boot\\bootmgfw.efi".encode_utf16().chain(core::iter::once(0)).collect();
    out.extend_from_slice(&[0x04, 0x04]);
    out.extend_from_slice(&((4 + path.len() * 2) as u16).to_le_bytes());
    for u in &path {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&[0x7F, 0xFF, 4, 0]);
    Some(out)
}

fn register() -> Result<&'static str, &'static str> {
    let dp = our_path().ok_or("no device path")?;
    let mut opt = Vec::new();
    opt.extend_from_slice(&1u32.to_le_bytes());
    opt.extend_from_slice(&(dp.len() as u16).to_le_bytes());
    for u in "Windows Boot Manager".encode_utf16().chain(core::iter::once(0)) {
        opt.extend_from_slice(&u.to_le_bytes());
    }
    opt.extend_from_slice(&dp);
    let attrs = VariableAttributes::NON_VOLATILE | VariableAttributes::BOOTSERVICE_ACCESS | VariableAttributes::RUNTIME_ACCESS;
    runtime::set_variable(cstr16!("Boot2001"), &VariableVendor::GLOBAL_VARIABLE, attrs, &opt).map_err(|_| "Boot2001 refused")?;
    let mut order: Vec<u16> = runtime::get_variable_boxed(cstr16!("BootOrder"), &VariableVendor::GLOBAL_VARIABLE)
        .map(|(d, _)| d.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect())
        .unwrap_or_default();
    if order.first() == Some(&ENTRY) {
        return Ok("Windows Boot Manager was already first in the boot order");
    }
    order.retain(|&n| n != ENTRY);
    order.insert(0, ENTRY);
    let bytes: Vec<u8> = order.iter().flat_map(|n| n.to_le_bytes()).collect();
    runtime::set_variable(cstr16!("BootOrder"), &VariableVendor::GLOBAL_VARIABLE, attrs, &bytes).map_err(|_| "BootOrder refused")?;
    Ok("Windows Boot Manager put first in the boot order")
}

#[entry]
fn main() -> Status {
    say("PRETEND WINDOWS: Windows Boot Manager started (a GH.OS.T test stand-in)");
    match register() {
        Ok(m) | Err(m) => say(m),
    }
    loop {
        boot::stall(core::time::Duration::from_secs(1));
    }
}
