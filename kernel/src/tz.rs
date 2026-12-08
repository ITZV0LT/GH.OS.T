//! Time zones: a built-in table (works offline) with daylight-saving rules for the common
//! regions. The hardware clock is read as UTC unless "Hardware clock uses local time" is on.

use crate::drivers::rtc;
use crate::settings;
use alloc::format;
use alloc::string::String;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dst {
    None,
    /// US & Canada: 2nd Sunday of March 02:00 local -> 1st Sunday of November 02:00 local.
    Us,
    /// Europe: last Sunday of March 01:00 UTC -> last Sunday of October 01:00 UTC.
    Eu,
    /// Australia (south-east): 1st Sunday of October 02:00 -> 1st Sunday of April 03:00 local.
    Au,
    /// New Zealand: last Sunday of September 02:00 -> 1st Sunday of April 03:00 local.
    Nz,
}

pub struct Zone {
    pub name: &'static str,
    /// Standard offset from UTC in minutes.
    pub offset: i32,
    pub dst: Dst,
    /// Search terms (cities / countries).
    pub keywords: &'static str,
}

const fn z(name: &'static str, offset: i32, dst: Dst, keywords: &'static str) -> Zone {
    Zone { name, offset, dst, keywords }
}

pub static ZONES: &[Zone] = &[
    z("(UTC-12:00) International Date Line West", -720, Dst::None, "baker island"),
    z("(UTC-11:00) Samoa, Midway", -660, Dst::None, "pago pago american samoa"),
    z("(UTC-10:00) Hawaii", -600, Dst::None, "honolulu"),
    z("(UTC-09:00) Alaska", -540, Dst::Us, "anchorage juneau"),
    z("(UTC-08:00) Pacific Time (US & Canada)", -480, Dst::Us, "los angeles san francisco seattle vancouver las vegas"),
    z("(UTC-07:00) Arizona", -420, Dst::None, "phoenix tucson"),
    z("(UTC-07:00) Mountain Time (US & Canada)", -420, Dst::Us, "denver salt lake city calgary edmonton boise"),
    z("(UTC-06:00) Central Time (US & Canada)", -360, Dst::Us, "chicago dallas houston winnipeg minneapolis new orleans"),
    z("(UTC-06:00) Central America, Mexico City", -360, Dst::None, "guatemala costa rica mexico"),
    z("(UTC-05:00) Eastern Time (US & Canada)", -300, Dst::Us, "new york toronto miami atlanta boston washington detroit montreal"),
    z("(UTC-05:00) Bogota, Lima, Quito", -300, Dst::None, "colombia peru ecuador panama"),
    z("(UTC-04:00) Atlantic Time (Canada)", -240, Dst::Us, "halifax bermuda"),
    z("(UTC-04:00) Caracas, La Paz, Santo Domingo", -240, Dst::None, "venezuela bolivia puerto rico"),
    z("(UTC-03:30) Newfoundland", -210, Dst::Us, "st johns"),
    z("(UTC-03:00) Brasilia, Sao Paulo", -180, Dst::None, "brazil rio de janeiro"),
    z("(UTC-03:00) Buenos Aires, Montevideo", -180, Dst::None, "argentina uruguay"),
    z("(UTC-02:00) South Georgia", -120, Dst::None, "mid-atlantic"),
    z("(UTC-01:00) Azores, Cape Verde", -60, Dst::None, "praia"),
    z("(UTC) Coordinated Universal Time", 0, Dst::None, "utc gmt zulu"),
    z("(UTC+00:00) London, Dublin, Lisbon", 0, Dst::Eu, "united kingdom england ireland portugal edinburgh"),
    z("(UTC+00:00) Reykjavik, Accra, Dakar", 0, Dst::None, "iceland ghana senegal"),
    z("(UTC+01:00) Berlin, Paris, Rome, Madrid, Amsterdam", 60, Dst::Eu, "germany france italy spain netherlands vienna stockholm oslo copenhagen brussels zurich warsaw prague budapest"),
    z("(UTC+01:00) Lagos, West Central Africa", 60, Dst::None, "nigeria algeria tunis"),
    z("(UTC+02:00) Athens, Bucharest, Helsinki, Kyiv", 120, Dst::Eu, "greece romania finland ukraine sofia vilnius riga tallinn"),
    z("(UTC+02:00) Cairo, Johannesburg", 120, Dst::None, "egypt south africa harare"),
    z("(UTC+02:00) Jerusalem", 120, Dst::None, "israel tel aviv"),
    z("(UTC+03:00) Moscow, Istanbul, Minsk", 180, Dst::None, "russia turkey belarus"),
    z("(UTC+03:00) Riyadh, Kuwait, Nairobi", 180, Dst::None, "saudi arabia qatar kenya baghdad"),
    z("(UTC+03:30) Tehran", 210, Dst::None, "iran"),
    z("(UTC+04:00) Dubai, Abu Dhabi, Baku", 240, Dst::None, "uae oman azerbaijan tbilisi yerevan"),
    z("(UTC+04:30) Kabul", 270, Dst::None, "afghanistan"),
    z("(UTC+05:00) Karachi, Tashkent", 300, Dst::None, "pakistan uzbekistan"),
    z("(UTC+05:30) India (Mumbai, New Delhi, Kolkata)", 330, Dst::None, "india chennai bangalore sri lanka colombo"),
    z("(UTC+05:45) Kathmandu", 345, Dst::None, "nepal"),
    z("(UTC+06:00) Dhaka, Almaty", 360, Dst::None, "bangladesh kazakhstan"),
    z("(UTC+06:30) Yangon", 390, Dst::None, "myanmar rangoon"),
    z("(UTC+07:00) Bangkok, Hanoi, Jakarta", 420, Dst::None, "thailand vietnam indonesia"),
    z("(UTC+08:00) Beijing, Hong Kong, Singapore, Taipei", 480, Dst::None, "china shanghai malaysia kuala lumpur philippines manila"),
    z("(UTC+08:00) Perth", 480, Dst::None, "western australia"),
    z("(UTC+09:00) Tokyo, Seoul", 540, Dst::None, "japan korea osaka"),
    z("(UTC+09:30) Adelaide", 570, Dst::Au, "south australia"),
    z("(UTC+09:30) Darwin", 570, Dst::None, "northern territory"),
    z("(UTC+10:00) Sydney, Melbourne, Canberra", 600, Dst::Au, "australia new south wales victoria hobart"),
    z("(UTC+10:00) Brisbane", 600, Dst::None, "queensland"),
    z("(UTC+10:00) Guam, Port Moresby", 600, Dst::None, "papua new guinea"),
    z("(UTC+11:00) Solomon Islands, New Caledonia", 660, Dst::None, "noumea"),
    z("(UTC+12:00) Auckland, Wellington", 720, Dst::Nz, "new zealand"),
    z("(UTC+12:00) Fiji", 720, Dst::None, "suva"),
    z("(UTC+13:00) Tonga, Samoa", 780, Dst::None, "nuku'alofa apia"),
    z("(UTC+14:00) Kiritimati", 840, Dst::None, "line islands"),
];

/// Names for the settings table (same order as ZONES).
pub const NAMES: &[&str] = &[
    "(UTC-12:00) International Date Line West", "(UTC-11:00) Samoa, Midway", "(UTC-10:00) Hawaii", "(UTC-09:00) Alaska",
    "(UTC-08:00) Pacific Time (US & Canada)", "(UTC-07:00) Arizona", "(UTC-07:00) Mountain Time (US & Canada)",
    "(UTC-06:00) Central Time (US & Canada)", "(UTC-06:00) Central America, Mexico City", "(UTC-05:00) Eastern Time (US & Canada)",
    "(UTC-05:00) Bogota, Lima, Quito", "(UTC-04:00) Atlantic Time (Canada)", "(UTC-04:00) Caracas, La Paz, Santo Domingo",
    "(UTC-03:30) Newfoundland", "(UTC-03:00) Brasilia, Sao Paulo", "(UTC-03:00) Buenos Aires, Montevideo", "(UTC-02:00) South Georgia",
    "(UTC-01:00) Azores, Cape Verde", "(UTC) Coordinated Universal Time", "(UTC+00:00) London, Dublin, Lisbon",
    "(UTC+00:00) Reykjavik, Accra, Dakar", "(UTC+01:00) Berlin, Paris, Rome, Madrid, Amsterdam", "(UTC+01:00) Lagos, West Central Africa",
    "(UTC+02:00) Athens, Bucharest, Helsinki, Kyiv", "(UTC+02:00) Cairo, Johannesburg", "(UTC+02:00) Jerusalem",
    "(UTC+03:00) Moscow, Istanbul, Minsk", "(UTC+03:00) Riyadh, Kuwait, Nairobi", "(UTC+03:30) Tehran", "(UTC+04:00) Dubai, Abu Dhabi, Baku",
    "(UTC+04:30) Kabul", "(UTC+05:00) Karachi, Tashkent", "(UTC+05:30) India (Mumbai, New Delhi, Kolkata)", "(UTC+05:45) Kathmandu",
    "(UTC+06:00) Dhaka, Almaty", "(UTC+06:30) Yangon", "(UTC+07:00) Bangkok, Hanoi, Jakarta", "(UTC+08:00) Beijing, Hong Kong, Singapore, Taipei",
    "(UTC+08:00) Perth", "(UTC+09:00) Tokyo, Seoul", "(UTC+09:30) Adelaide", "(UTC+09:30) Darwin", "(UTC+10:00) Sydney, Melbourne, Canberra",
    "(UTC+10:00) Brisbane", "(UTC+10:00) Guam, Port Moresby", "(UTC+11:00) Solomon Islands, New Caledonia", "(UTC+12:00) Auckland, Wellington",
    "(UTC+12:00) Fiji", "(UTC+13:00) Tonga, Samoa", "(UTC+14:00) Kiritimati",
];

/// Index of "(UTC) Coordinated Universal Time".
pub const UTC_INDEX: i32 = 18;

/// Day of month of the n-th (1-based) Sunday, or the last one if n == 0.
fn sunday(year: i64, month: u32, n: u32) -> i64 {
    let first = rtc::days_from_civil(year, month as i64, 1);
    let wd = (first + 4).rem_euclid(7); // 0 = Sunday
    let first_sun = 1 + (7 - wd) % 7;
    if n > 0 {
        return first_sun + 7 * (n as i64 - 1);
    }
    let next = if month == 12 { rtc::days_from_civil(year + 1, 1, 1) } else { rtc::days_from_civil(year, month as i64 + 1, 1) };
    let days = next - first;
    let mut d = first_sun;
    while d + 7 <= days {
        d += 7;
    }
    d
}

fn at(year: i64, month: u32, day: i64, hour: i64) -> i64 {
    rtc::days_from_civil(year, month as i64, day) * 86400 + hour * 3600
}

/// Offset in minutes (including daylight saving) for a UTC timestamp.
pub fn offset_at(zone: &Zone, utc: i64) -> i32 {
    let std = zone.offset as i64 * 60;
    let year = rtc::civil_from_days((utc + std).div_euclid(86400)).0;
    let in_dst = match zone.dst {
        Dst::None => false,
        Dst::Us => {
            let start = at(year, 3, sunday(year, 3, 2), 2) - std;
            let end = at(year, 11, sunday(year, 11, 1), 2) - std - 3600;
            utc >= start && utc < end
        }
        Dst::Eu => {
            let start = at(year, 3, sunday(year, 3, 0), 1);
            let end = at(year, 10, sunday(year, 10, 0), 1);
            utc >= start && utc < end
        }
        Dst::Au => {
            let end = at(year, 4, sunday(year, 4, 1), 3) - std - 3600;
            let start = at(year, 10, sunday(year, 10, 1), 2) - std;
            utc < end || utc >= start
        }
        Dst::Nz => {
            let end = at(year, 4, sunday(year, 4, 1), 3) - std - 3600;
            let start = at(year, 9, sunday(year, 9, 0), 2) - std;
            utc < end || utc >= start
        }
    };
    zone.offset + if in_dst { 60 } else { 0 }
}

pub fn zone() -> &'static Zone {
    &ZONES[(settings::get("timezone").max(0) as usize).min(ZONES.len() - 1)]
}

/// Minutes to add to UTC to get local time (the time zone, with daylight saving).
pub fn display_offset() -> i64 {
    offset_at(zone(), rtc::epoch_now()) as i64
}

/// Change a setting from the UI. Changing the time zone (or how the hardware clock keeps time)
/// keeps the real time the same and rewrites the hardware clock, like Windows.
pub fn set_setting(key: &str, v: i32) {
    if key == "timezone" || key == "rtc_local" {
        let utc = rtc::epoch_now();
        settings::set(key, v);
        rtc::set_utc(utc);
    } else {
        settings::set(key, v);
    }
}

/// "UTC-04:00, daylight saving" style description of the current offset.
pub fn current_label() -> String {
    let z = zone();
    let off = offset_at(z, rtc::epoch_now());
    let sign = if off < 0 { '-' } else { '+' };
    let dst = if off != z.offset { ", daylight saving" } else { "" };
    format!("UTC{sign}{:02}:{:02}{dst}", off.abs() / 60, off.abs() % 60)
}

/// Zone name without the "(UTC+xx:xx) " prefix.
pub fn short(name: &str) -> &str {
    name.split_once(") ").map(|(_, n)| n).unwrap_or(name)
}

/// Case-insensitive search over names and keywords.
pub fn matches(i: usize, q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    let q = q.to_lowercase();
    let z = &ZONES[i];
    z.name.to_lowercase().contains(&q) || z.keywords.contains(&q)
}
