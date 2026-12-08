//! CMOS real-time clock. Read once at start; the wall clock then advances with the TSC.
//!
//! GH.OS.T keeps time in UTC, like Windows. The hardware clock holds either local time (the
//! default, "Hardware clock uses local time", which is what Windows does on the same PC) or UTC;
//! the time zone converts between the two and decides what's displayed. Setting the time by hand
//! or syncing it from the internet rewrites the hardware clock. The wall clock is re-read from the
//! hardware clock every minute, so it can't drift even if the CPU clock was measured badly.

use super::{Driver, Kind, Manifest};
use crate::arch::{inb, outb};
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicI64, Ordering};

/// The hardware clock's reading (seconds since 1970, in the clock's own zone) at uptime 0.
static BOOT_RAW: AtomicI64 = AtomicI64::new(0);
/// Set once the time came from the internet or was typed in this session: until then the
/// hardware clock is the only source, and only its local reading is meaningful.
static TRUSTED: AtomicBool = AtomicBool::new(false);

fn cmos(reg: u8) -> u8 {
    unsafe {
        outb(0x70, reg);
        inb(0x71)
    }
}

fn cmos_write(reg: u8, v: u8) {
    unsafe {
        outb(0x70, reg);
        outb(0x71, v);
    }
}

/// The hardware clock's reading at an uptime timestamp (ms).
fn raw_at(uptime_ms: u64) -> i64 {
    BOOT_RAW.load(Ordering::Relaxed) + (uptime_ms / 1000) as i64
}

/// How many seconds the hardware clock is ahead of UTC (its zone offset when it keeps local time).
fn rtc_ahead(raw: i64) -> i64 {
    if !crate::settings::on("rtc_local") {
        return 0;
    }
    let z = crate::tz::zone();
    let guess = raw - z.offset as i64 * 60;
    crate::tz::offset_at(z, guess) as i64 * 60
}

/// UTC (seconds since 1970) at an uptime timestamp (ms).
pub fn utc_at(uptime_ms: u64) -> i64 {
    let raw = raw_at(uptime_ms);
    raw - rtc_ahead(raw)
}

/// Write a reading into the hardware clock (keeping its BCD / 12-hour format).
fn write_raw(t: i64) {
    let d = at_epoch(t);
    let b = cmos(0x0B);
    let binary = b & 0x04 != 0;
    let enc = |v: u32| -> u8 { if binary { v as u8 } else { (((v / 10) << 4) | (v % 10)) as u8 } };
    let hour = if b & 0x02 != 0 {
        enc(d.hour)
    } else {
        let h12 = if d.hour % 12 == 0 { 12 } else { d.hour % 12 };
        enc(h12) | if d.hour >= 12 { 0x80 } else { 0 }
    };
    // only touch the century byte if it really holds the century
    let cent_raw = cmos(0x32);
    let cent_val = if binary { cent_raw } else { (cent_raw & 0x0F) + (cent_raw >> 4) * 10 };
    let has_century = (19..=21).contains(&cent_val);
    for _ in 0..10_000 {
        if cmos(0x0A) & 0x80 == 0 {
            break;
        }
    }
    cmos_write(0x0B, b | 0x80); // hold updates while writing
    cmos_write(0x00, enc(d.second));
    cmos_write(0x02, enc(d.minute));
    cmos_write(0x04, hour);
    cmos_write(0x06, enc(d.weekday + 1));
    cmos_write(0x07, enc(d.day));
    cmos_write(0x08, enc(d.month));
    cmos_write(0x09, enc((d.year % 100) as u32));
    if has_century {
        cmos_write(0x32, enc((d.year / 100) as u32));
    }
    cmos_write(0x0B, b & !0x80);
}

/// Set the clock to `utc` (seconds since 1970). Writes the hardware clock in its own zone.
pub fn set_utc(utc: i64) {
    let raw = if crate::settings::on("rtc_local") { utc + crate::tz::offset_at(crate::tz::zone(), utc) as i64 * 60 } else { utc };
    write_raw(raw);
    BOOT_RAW.store(raw - (crate::time::uptime_ms() / 1000) as i64, Ordering::Relaxed);
    TRUSTED.store(true, Ordering::Relaxed);
    crate::klog!("rtc: clock set to {} UTC", fmt_utc(utc));
}

/// Whether the current UTC is known to be right (synced or set by hand this session).
pub fn trusted() -> bool {
    TRUSTED.load(Ordering::Relaxed)
}

/// Re-read the hardware clock and follow it if the wall clock has drifted (a badly measured CPU
/// clock makes uptime run fast or slow). Called once a minute.
pub fn resync() {
    let raw = read_epoch() - (crate::time::uptime_ms() / 1000) as i64;
    let old = BOOT_RAW.load(Ordering::Relaxed);
    if (raw - old).abs() >= 2 {
        BOOT_RAW.store(raw, Ordering::Relaxed);
        crate::klog!("rtc: wall clock drifted {} s from the hardware clock; corrected", old - raw);
    }
}

/// "2026-12-07 23:41:05" for logs.
pub fn fmt_utc(t: i64) -> String {
    let d = at_epoch(t);
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", d.year, d.month, d.day, d.hour, d.minute, d.second)
}

/// Seconds since 1970 for a local calendar date and time (in the current time zone).
pub fn local_to_utc(year: i64, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> i64 {
    let local = days_from_civil(year, month as i64, day as i64) * 86400 + hour as i64 * 3600 + minute as i64 * 60 + second as i64;
    let z = crate::tz::zone();
    let guess = local - z.offset as i64 * 60;
    local - crate::tz::offset_at(z, guess) as i64 * 60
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

/// Seconds since 1970, UTC.
pub fn epoch_now() -> i64 {
    utc_at(crate::time::uptime_ms())
}

/// Calendar time of an epoch timestamp, shifted by `offset_min` minutes.
pub fn from_epoch(t: i64, offset_min: i64) -> DateTime {
    at_epoch(t + offset_min * 60)
}

/// Current UTC time, shifted by `offset_min` minutes (pass tz::display_offset() for local time).
pub fn now(offset_min: i64) -> DateTime {
    at(crate::time::uptime_ms(), offset_min)
}

/// Time at an uptime timestamp (ms): UTC shifted by `offset_min` minutes.
pub fn at(uptime_ms: u64, offset_min: i64) -> DateTime {
    at_epoch(utc_at(uptime_ms) + offset_min * 60)
}

pub fn at_epoch(t: i64) -> DateTime {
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
        let raw = read_epoch() - (crate::time::uptime_ms() / 1000) as i64;
        BOOT_RAW.store(raw, Ordering::Relaxed);
        Ok(())
    }
    fn details(&self) -> String {
        let t = at_epoch(raw_at(crate::time::uptime_ms()));
        format!("{:04}-{:02}-{:02} {:02}:{:02} (hardware clock)", t.year, t.month, t.day, t.hour, t.minute)
    }
}
