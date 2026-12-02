//! UEFI GOP linear framebuffer display.

use super::{Driver, Kind, Manifest};
use alloc::format;
use alloc::string::String;

static MANIFEST: Manifest = Manifest {
    id: "gop-fb",
    name: "UEFI framebuffer display",
    version: "0.1.0",
    kind: Kind::Display,
    description: "Universal display output using the firmware-provided framebuffer (any GPU).",
    essential: true,
};

pub struct GopDisplay;

impl Driver for GopDisplay {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn start(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn details(&self) -> String {
        let i = crate::boot_info();
        format!("{}x{} {}", i.fb.width, i.fb.height, if i.fb.bgr { "BGRX" } else { "RGBX" })
    }
}
