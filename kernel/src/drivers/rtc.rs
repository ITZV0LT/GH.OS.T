//! CMOS real-time clock. Read once at start; the wall clock then advances with the TSC.

use super::{Driver, Kind, Manifest};
use crate::arch::{inb, outb};
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicI64, Ordering};

/// Seconds since 1970-01-01 (as read from the RTC) at uptime 0.
static BOOT_EPOCH: AtomicI64 = AtomicI64::new(0);

fn cmos(reg: u8) -> u8 {
    unsafe {
        outb(0x70, reg);
        inb(0x71)
    }
}

fn read_raw() -> [u8; 7] {
    [cmos(0x00), cmos(0x02), cmos(0x04), cmos(0x07), cmos(0x08), cmos(0x09), cmos(0x32)]
}

fn bcd(v: u8) -> u8 {
    (v & 0x0F) + (v >> 4) * 10
}

pub fn read_epoch() -> i64 {
    for _ in 0..10_000 {
        if cmos(0x0A) & 0x80 == 0 {
            break;
        }
    }
    let mut a = read_raw();
    loop {
        let b = read_raw();
        if a == b {
            break;
        }
        a = b;
    }
    let status_b = cmos(0x0B);
    let [mut s, mut m, mut h, mut d, mut mo, mut y, mut cent] = a;
    let pm = h & 0x80 != 0;
    h &= 0x7F;
    if status_b & 0x04 == 0 {
        s = bcd(s);
        m = bcd(m);
        h = bcd(h);
        d = bcd(d);
        mo = bcd(mo);
        y = bcd(y);
        cent = bcd(cent);
    }
    if status_b & 0x02 == 0 && pm {
        h = (h + 12) % 24;
    }
    let year = if (19..=21).contains(&cent) { cent as i64 * 100 + y as i64 } else { 2000 + y as i64 };
    days_from_civil(year, mo as i64, d as i64) * 86400 + h as i64 * 3600 + m as i64 * 60 + s as i64
}

/// Howard Hinnant's days-from-civil algorithm.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub struct DateTime {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub weekday: u32,
}

/// Seconds since 1970 per the hardware clock.
pub fn epoch_now() -> i64 {
    BOOT_EPOCH.load(Ordering::Relaxed) + (crate::time::uptime_ms() / 1000) as i64
}

/// Calendar time of an epoch timestamp, shifted by `offset_min` minutes.
pub fn from_epoch(t: i64, offset_min: i64) -> DateTime {
    at_epoch(t + offset_min * 60)
}

/// Current wall-clock time, shifted by `offset_min` minutes.
pub fn now(offset_min: i64) -> DateTime {
    at(crate::time::uptime_ms(), offset_min)
}

/// Wall-clock time corresponding to an uptime timestamp (ms).
pub fn at(uptime_ms: u64, offset_min: i64) -> DateTime {
    at_epoch(BOOT_EPOCH.load(Ordering::Relaxed) + (uptime_ms / 1000) as i64 + offset_min * 60)
}

fn at_epoch(t: i64) -> DateTime {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let (year, month, day) = civil_from_days(days);
    DateTime {
        year,
        month,
        day,
        hour: (secs / 3600) as u32,
        minute: (secs / 60 % 60) as u32,
        second: (secs % 60) as u32,
        weekday: ((days + 4).rem_euclid(7)) as u32,
    }
}

pub const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
pub const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

static MANIFEST: Manifest = Manifest {
    id: "cmos-rtc",
    name: "CMOS real-time clock",
    version: "0.1.0",
    kind: Kind::Clock,
    description: "Reads the battery-backed hardware clock for the date and time.",
    essential: false,
};

pub struct CmosRtc;

impl Driver for CmosRtc {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn start(&mut self) -> Result<(), String> {
        let epoch = read_epoch() - (crate::time::uptime_ms() / 1000) as i64;
        BOOT_EPOCH.store(epoch, Ordering::Relaxed);
        Ok(())
    }
    fn details(&self) -> String {
        let t = now(0);
        format!("{:04}-{:02}-{:02} {:02}:{:02} (hardware)", t.year, t.month, t.day, t.hour, t.minute)
    }
}
