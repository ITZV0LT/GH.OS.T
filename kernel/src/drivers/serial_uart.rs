//! 16550 UART on COM1, used for the debug log.

use super::{Driver, Kind, Manifest};
use alloc::string::String;

static MANIFEST: Manifest = Manifest {
    id: "uart16550",
    name: "Serial port (COM1)",
    version: "0.1.0",
    kind: Kind::Serial,
    description: "Mirrors the system log to COM1 at 115200 baud for debugging.",
    essential: false,
};

pub struct SerialUart;

impl Driver for SerialUart {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn start(&mut self) -> Result<(), String> {
        crate::serial::init();
        Ok(())
    }
    fn stop(&mut self) {
        crate::serial::SERIAL.lock().ready = false;
    }
    fn details(&self) -> String {
        "0x3F8, 115200 8N1".into()
    }
}
