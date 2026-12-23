//! COM1 serial output, used for boot logs and debugging (visible in QEMU with -serial stdio).

use crate::arch::{inb, outb};
use core::fmt::{self, Write};
use spin::Mutex;

const COM1: u16 = 0x3F8;

pub struct Serial {
    pub ready: bool,
}

pub static SERIAL: Mutex<Serial> = Mutex::new(Serial { ready: false });

pub fn init() {
    unsafe {
        outb(COM1 + 1, 0x00); // no interrupts
        outb(COM1 + 3, 0x80); // DLAB on
        outb(COM1, 0x01); // 115200 baud
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03); // 8N1
        outb(COM1 + 2, 0xC7); // FIFO
        outb(COM1 + 4, 0x03);
    }
    SERIAL.lock().ready = true;
}

impl Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if !self.ready {
            return Ok(());
        }
        for b in s.bytes() {
            let mut spins = 0u32;
            // Wait for the transmit buffer, but never hang if no UART is present.
            while unsafe { inb(COM1 + 5) } & 0x20 == 0 && spins < 100_000 {
                spins += 1;
            }
            unsafe { outb(COM1, b) };
        }
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments) {
    let _ = SERIAL.lock().write_fmt(args);
}

/// Like klog, but only to the serial port, never to the log kept on the drive: for things that
/// would say which sites someone visited.
#[macro_export]
macro_rules! private_log {
    ($($arg:tt)*) => {{
        $crate::serial::_print(format_args!("[ghost] "));
        $crate::serial::_print(format_args!($($arg)*));
        $crate::serial::_print(format_args!("\n"));
    }};
}

#[macro_export]
macro_rules! klog {
    ($($arg:tt)*) => {{
        $crate::serial::_print(format_args!("[ghost] "));
        $crate::serial::_print(format_args!($($arg)*));
        $crate::serial::_print(format_args!("\n"));
        $crate::syslog::push(alloc::format!($($arg)*));
    }};
}
