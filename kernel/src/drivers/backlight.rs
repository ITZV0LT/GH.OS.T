//! Screen brightness on laptops with Intel graphics, through the PCH backlight PWM registers
//! (the way Linux's i915 driver sets it). On newer laptops the firmware's ACPI brightness method
//! only signals the graphics driver, so writing the PWM duty cycle ourselves is what works.
//!
//! Two register layouts: LPT/SPT (Haswell to Kaby Lake chipsets) keep the maximum and the duty
//! cycle in one register, CNP and newer (Coffee Lake onwards) have separate frequency and duty
//! registers. Nothing is written unless the values read back look like an enabled backlight.

use spin::Once;

const BLC_PWM_PCH_CTL1: usize = 0xC8250;
const BLC_PWM_PCH_CTL2: usize = 0xC8254;
const BXT_BLC_PWM_DUTY1: usize = 0xC8258;

#[derive(Clone, Copy)]
enum Mode {
    None,
    /// CTL2 = max << 16 | duty
    Lpt { base: usize, max: u32 },
    /// FREQ1 = max, DUTY1 = duty
    Cnp { base: usize, max: u32 },
}

static MODE: Once<Mode> = Once::new();

fn r32(a: usize) -> u32 {
    unsafe { (a as *const u32).read_volatile() }
}
fn w32(a: usize, v: u32) {
    unsafe { (a as *mut u32).write_volatile(v) }
}

fn detect() -> Mode {
    let Some(gpu) = super::pci::find(|d| d.vendor == 0x8086 && d.class == 0x03).into_iter().next() else { return Mode::None };
    let Some(base) = gpu.bar(0) else { return Mode::None };
    let base = base as usize;
    if r32(base + BLC_PWM_PCH_CTL1) & (1 << 31) == 0 {
        return Mode::None; // the panel's PWM isn't on (an older chipset, or an external screen)
    }
    let ctl2 = r32(base + BLC_PWM_PCH_CTL2);
    let duty = r32(base + BXT_BLC_PWM_DUTY1);
    let mode = if duty != 0 && ctl2 != 0 && duty <= ctl2 {
        Mode::Cnp { base, max: ctl2 }
    } else if ctl2 >> 16 != 0 && ctl2 & 0xFFFF <= ctl2 >> 16 {
        Mode::Lpt { base, max: ctl2 >> 16 }
    } else {
        Mode::None
    };
    match mode {
        Mode::Cnp { max, .. } => crate::klog!("backlight: Intel PWM (frequency/duty registers), maximum {max}"),
        Mode::Lpt { max, .. } => crate::klog!("backlight: Intel PWM (combined register), maximum {max}"),
        Mode::None => {}
    }
    mode
}

pub fn available() -> bool {
    !matches!(MODE.call_once(detect), Mode::None)
}

/// Set the backlight to `percent` (5..=100). False if this computer isn't driven here.
pub fn set(percent: i32) -> bool {
    let p = percent.clamp(5, 100) as u64;
    match *MODE.call_once(detect) {
        Mode::None => false,
        Mode::Lpt { base, max } => {
            let duty = (max as u64 * p / 100) as u32;
            let v = r32(base + BLC_PWM_PCH_CTL2);
            w32(base + BLC_PWM_PCH_CTL2, (v & 0xFFFF_0000) | (duty & 0xFFFF));
            true
        }
        Mode::Cnp { base, max } => {
            w32(base + BXT_BLC_PWM_DUTY1, (max as u64 * p / 100) as u32);
            true
        }
    }
}
