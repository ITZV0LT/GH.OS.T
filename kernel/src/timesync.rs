//! "Set time automatically": syncs the clock from an internet time server (SNTP) when online.

use alloc::format;
use alloc::string::String;
use spin::Mutex;

const SERVERS: &[&str] = &["time.cloudflare.com", "pool.ntp.org", "time.google.com"];
/// Seconds between 1900 (NTP's epoch) and 1970.
const NTP_UNIX: i64 = 2_208_988_800;

struct State {
    /// Uptime (ms) of the last attempt, and whether it worked.
    last: Option<(u64, bool)>,
    status: String,
}

static STATE: Mutex<State> = Mutex::new(State { last: None, status: String::new() });

/// One SNTP query: UTC seconds since 1970.
fn query(server: &str) -> Result<i64, String> {
    let ip = crate::net::resolve(server, 1500)?;
    let mut req = [0u8; 48];
    req[0] = 0x23; // version 4, client
    let r = crate::net::udp_exchange(ip, 123, &req, 1500)?;
    if r.len() < 48 || r[0] & 0x07 != 4 || r[1] == 0 {
        return Err("bad reply".into());
    }
    let secs = u32::from_be_bytes([r[40], r[41], r[42], r[43]]) as i64;
    // NTP era 0 ends in 2036: later timestamps wrap around
    let secs = if secs < 0x8000_0000 { secs + (1 << 32) } else { secs };
    Ok(secs - NTP_UNIX)
}

/// Sync now. Returns how far off the clock was (seconds).
pub fn sync() -> Result<i64, String> {
    let mut err = String::from("no time server answered");
    for s in SERVERS {
        match query(s) {
            Ok(utc) => {
                let before = crate::drivers::rtc::epoch_now();
                let diff = utc - before;
                if diff.abs() > 1 {
                    crate::drivers::rtc::set_utc(utc);
                }
                crate::klog!("time: synced from {s} (clock was off by {diff} s)");
                let mut st = STATE.lock();
                st.last = Some((crate::time::uptime_ms(), true));
                st.status = format!("Synced from {s}");
                return Ok(diff);
            }
            Err(e) => err = format!("{s}: {e}"),
        }
    }
    crate::klog!("time: sync failed ({err})");
    let mut st = STATE.lock();
    st.last = Some((crate::time::uptime_ms(), false));
    st.status = format!("Couldn't sync: {err}");
    Err(err)
}

/// Called about once a second: sync after coming online, then every 6 hours.
pub fn tick() {
    if !crate::settings::on("ntp") || !crate::net::online() {
        return;
    }
    let now = crate::time::uptime_ms();
    let due = match STATE.lock().last {
        None => true,
        Some((t, true)) => now - t > 6 * 3600 * 1000,
        Some((t, false)) => now - t > 10 * 60 * 1000,
    };
    if due {
        let _ = sync();
    }
}

/// Status line for Settings.
pub fn status() -> String {
    let st = STATE.lock();
    if !crate::settings::on("ntp") {
        "Off (set by hand)".into()
    } else if st.status.is_empty() {
        "Waiting for an internet connection".into()
    } else {
        st.status.clone()
    }
}
