//! Intel Wi-Fi 6 (AX200 / Killer AX1650x, "22000" family) driver.
//!
//! Written for GH.OS.T against Intel's documented firmware interface (as implemented by Linux's
//! iwlwifi/mvm, which served as the reference for register and command layouts). The card runs
//! Intel's firmware (`iwlwifi-cc-a0-77.ucode`, redistributable, built into this driver); the host
//! talks to it through DMA rings:
//!
//! * boot: the firmware sections are placed in DMA memory and described by a "context info"
//!   block whose address is written to the card; the card loads itself and reports ALIVE.
//! * host commands go through TX queue 0; responses and notifications arrive on RX queue 0.
//! * frames: received frames arrive as RX_MPDU notifications; frames are sent with TX_CMD on a
//!   queue the firmware allocates for the access point's station.
//! * scanning is done by the firmware (UMAC scan); results arrive as ordinary beacon frames.
//!
//! Encryption is done in software by the shared Wi-Fi layer, so no keys are programmed into the
//! card. Everything is polled; interrupts stay masked.

use super::pci::Device;
use super::{Driver, Kind, Manifest};
use crate::wifi::ieee80211::{Bss, Mac};
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

static MANIFEST: Manifest = Manifest {
    id: "iwlwifi",
    name: "Intel Wi-Fi 6 (AX200)",
    version: "0.1.0",
    kind: Kind::Network,
    description: "Intel Wi-Fi 6 AX200 and Killer AX1650x. Includes Intel's firmware.",
    essential: false,
};

/// Firmware built into the driver (fetched by tools/firmware, Intel redistribution licence).
static FW_CC_A0: &[u8] = include_bytes!("../../firmware/iwlwifi-cc-a0-77.ucode");

const IDS: &[u16] = &[0x2723];

// ---------------------------------------------------------------- registers
const CSR_HW_IF_CONFIG: usize = 0x000;
const CSR_INT_COALESCING: usize = 0x004;
const CSR_INT: usize = 0x008;
const CSR_INT_MASK: usize = 0x00C;
const CSR_RESET: usize = 0x020;
const CSR_GP_CNTRL: usize = 0x024;
const CSR_HW_REV: usize = 0x028;
const CSR_GIO: usize = 0x03C;
const CSR_CTXT_INFO_BA: usize = 0x040;
const CSR_UCODE_DRV_GP1_CLR: usize = 0x05C;
const CSR_MBOX_SET: usize = 0x088;
const CSR_MAC_SHADOW_REG_CTRL: usize = 0x0A8;
const CSR_GIO_CHICKEN_BITS: usize = 0x100;
const CSR_DBG_HPET_MEM: usize = 0x240;
const CSR_DBG_LINK_PWR_MGMT: usize = 0x250;
const CSR_MAC_ADDR_BASE: usize = 0x380;
const HBUS_TARG_MEM_RADDR: usize = 0x40C;
const HBUS_TARG_MEM_RDAT: usize = 0x41C;
const HBUS_TARG_PRPH_WADDR: usize = 0x444;
const HBUS_TARG_PRPH_RADDR: usize = 0x448;
const HBUS_TARG_PRPH_WDAT: usize = 0x44C;
const HBUS_TARG_PRPH_RDAT: usize = 0x450;
const HBUS_TARG_WRPTR: usize = 0x460;
const RFH_Q0_FRBDCB_WIDX_TRG: usize = 0x1C80;

const UREG_CPU_INIT_RUN: u32 = 0xA05C44;

const GP_MAC_CLOCK_READY: u32 = 1 << 0;
const GP_INIT_DONE: u32 = 1 << 2;
const GP_MAC_ACCESS_REQ: u32 = 1 << 3;
const GP_GOING_TO_SLEEP: u32 = 1 << 4;
const GP_HW_RF_KILL_SW: u32 = 1 << 27;
const HW_IF_PCI_OWN_SET: u32 = 0x0040_0000;
const HW_IF_HAP_WAKE: u32 = 0x0008_0000;
const HW_IF_WAKE_ME: u32 = 0x0800_0000;
const INT_SW_ERR: u32 = 1 << 25;
const INT_HW_ERR: u32 = 1 << 29;

// ---------------------------------------------------------------- firmware commands
const LONG: u8 = 1;
const SYSTEM: u8 = 2;
const MAC_CONF: u8 = 3;
const DATA_PATH: u8 = 5;
const NVM: u8 = 0xC;

const ALIVE: u8 = 0x01;
const INIT_COMPLETE: u8 = 0x04;
const PHY_CONTEXT: u8 = 0x08;
const RLC_CONFIG: u8 = 0x08;
const SCAN_CFG: u8 = 0x0C;
const SCAN_REQ_UMAC: u8 = 0x0D;
const SCAN_ABORT_UMAC: u8 = 0x0E;
const SCAN_COMPLETE_UMAC: u8 = 0x0F;
const INIT_EXTENDED_CFG: u8 = 0x03;
const SESSION_PROTECTION: u8 = 0x05;
const NVM_ACCESS_COMPLETE: u8 = 0x00;
const NVM_GET_INFO: u8 = 0x02;
const SCD_QUEUE_CONFIG: u8 = 0x17;
const ADD_STA: u8 = 0x18;
const REMOVE_STA: u8 = 0x19;
const TX_CMD: u8 = 0x1C;
const MAC_CONTEXT: u8 = 0x28;
const BINDING_CONTEXT: u8 = 0x2B;
const POWER_TABLE: u8 = 0x77;
const TX_ANT_CONFIGURATION: u8 = 0x98;
const BT_CONFIG: u8 = 0x9B;
const MAC_PM_POWER_TABLE: u8 = 0xA9;
const RX_MPDU: u8 = 0xC1;
const MCC_UPDATE: u8 = 0xC8;

const ACTION_ADD: u32 = 1;
const ACTION_MODIFY: u32 = 2;
const ACTION_REMOVE: u32 = 3;
const FW_CTXT_INVALID: u32 = 0xFFFF_FFFF;
const MAC_TYPE_BSS_STA: u32 = 5;
const FILTER_ACCEPT_GRP: u32 = 1 << 2;
const FILTER_IN_BEACON: u32 = 1 << 6;
const MGMT_TID: u8 = 8;

// ---------------------------------------------------------------- rings
const CMD_QUEUE_SIZE: usize = 32;
const DATA_QUEUE_SIZE: usize = 256;
const TFD_SIZE: usize = 256;
const FIRST_TB: usize = 20;
const RX_BUFS: usize = 256;
const RB_SIZE: usize = 4096;
const CMD_BUF: usize = 2048;

fn dma(size: usize, align: usize) -> Result<usize, String> {
    crate::dma::alloc(size, align).map(|p| p as usize).ok_or_else(|| String::from("out of DMA memory"))
}

unsafe fn w8(a: usize, v: u8) {
    unsafe { (a as *mut u8).write_volatile(v) }
}
unsafe fn w16(a: usize, v: u16) {
    unsafe { (a as *mut u16).write_unaligned(v) }
}
unsafe fn w32m(a: usize, v: u32) {
    unsafe { (a as *mut u32).write_unaligned(v) }
}
unsafe fn w64(a: usize, v: u64) {
    unsafe { (a as *mut u64).write_unaligned(v) }
}
unsafe fn r32m(a: usize) -> u32 {
    unsafe { (a as *const u32).read_volatile() }
}

/// Append little-endian values to a command buffer.
struct Cmd(Vec<u8>);
impl Cmd {
    fn new() -> Self {
        Cmd(Vec::with_capacity(64))
    }
    fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }
    fn u16(mut self, v: u16) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(mut self, v: u64) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn bytes(mut self, b: &[u8]) -> Self {
        self.0.extend_from_slice(b);
        self
    }
    fn zeros(mut self, n: usize) -> Self {
        self.0.resize(self.0.len() + n, 0);
        self
    }
}

// ---------------------------------------------------------------- firmware image

struct Image {
    lmac: Vec<(u32, &'static [u8])>,
    umac: Vec<(u32, &'static [u8])>,
    paging: Vec<(u32, &'static [u8])>,
    phy_sku: u32,
    version: String,
}

fn parse_firmware(d: &'static [u8]) -> Result<Image, String> {
    let rd = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
    if d.len() < 88 || rd(0) != 0 || rd(4) != 0x0A4C_5749 {
        return Err("firmware file is not an Intel TLV image".into());
    }
    let name: Vec<u8> = d[8..72].iter().copied().take_while(|&c| c != 0).collect();
    let mut img = Image { lmac: Vec::new(), umac: Vec::new(), paging: Vec::new(), phy_sku: 0, version: String::from_utf8_lossy(&name).into_owned() };
    let mut stage = 0; // 0 lmac, 1 umac, 2 paging
    let mut i = 88;
    while i + 8 <= d.len() {
        let (t, l) = (rd(i), rd(i + 4) as usize);
        let data = &d[i + 8..(i + 8 + l).min(d.len())];
        match t {
            19 if data.len() >= 4 => {
                let off = rd(i + 8);
                match off {
                    0xFFFF_CCCC => stage = 1,
                    0xAAAA_BBBB => stage = 2,
                    _ => {
                        let sec = (off, &data[4..]);
                        match stage {
                            0 => img.lmac.push(sec),
                            1 => img.umac.push(sec),
                            _ => img.paging.push(sec),
                        }
                    }
                }
            }
            23 if data.len() >= 4 => img.phy_sku = rd(i + 8),
            _ => {}
        }
        i += 8 + ((l + 3) & !3);
    }
    if img.lmac.is_empty() || img.umac.is_empty() {
        return Err("firmware has no runtime image".into());
    }
    Ok(img)
}

// ---------------------------------------------------------------- the card

struct TxQueue {
    id: u16,
    tfds: usize,
    bc: usize,
    first_tb: usize,
    bufs: usize,
    size: usize,
    write: usize,
    /// Slots in flight (written, not yet reported done).
    pending: usize,
}

struct Packet {
    cmd: u8,
    group: u8,
    seq: u16,
    data: Vec<u8>,
}

struct Card {
    regs: usize,
    mac: Mac,
    tx_chains: u32,
    rx_chains: u32,
    cmdq: TxQueue,
    dataq: Option<TxQueue>,
    rx_free: usize,
    rx_used: usize,
    rx_status: usize,
    rx_bufs: usize,
    rx_read: usize,
    /// Notifications received while waiting for a command response.
    backlog: VecDeque<Packet>,
    /// Received 802.11 frames for the Wi-Fi layer: (frame, signal, freq).
    frames: VecDeque<(Vec<u8>, i8, u16)>,
    error_table: u32,
    umac_error_table: u32,
    dead: bool,
    scanning: bool,
    scan_uid: u32,
    channel: (u16, u8),
    associated: bool,
    sta_added: bool,
    bound: bool,
    rate: usize,
    fail_streak: u32,
    ok_streak: u32,
}

unsafe impl Send for Card {}

const OFDM_RATES: [u32; 6] = [0, 2, 3, 4, 5, 6]; // 6, 12, 18, 24, 36, 48 Mbit/s (index into the OFDM table)

impl Card {
    fn rd(&self, r: usize) -> u32 {
        unsafe { ((self.regs + r) as *const u32).read_volatile() }
    }
    fn wr(&self, r: usize, v: u32) {
        unsafe { ((self.regs + r) as *mut u32).write_volatile(v) }
    }
    fn set(&self, r: usize, bits: u32) {
        self.wr(r, self.rd(r) | bits);
    }
    fn clear(&self, r: usize, bits: u32) {
        self.wr(r, self.rd(r) & !bits);
    }
    fn poll(&self, r: usize, mask: u32, want: u32, timeout_us: u64) -> bool {
        let end = crate::time::uptime_ms() * 1000 + timeout_us;
        loop {
            if self.rd(r) & mask == want {
                return true;
            }
            if crate::time::uptime_ms() * 1000 > end {
                return false;
            }
            crate::time::busy_wait_us(10);
        }
    }

    fn grab_nic(&self) -> bool {
        self.set(CSR_GP_CNTRL, GP_MAC_ACCESS_REQ);
        self.poll(CSR_GP_CNTRL, GP_MAC_CLOCK_READY | GP_GOING_TO_SLEEP, GP_MAC_CLOCK_READY, 15_000)
    }
    fn release_nic(&self) {
        self.clear(CSR_GP_CNTRL, GP_MAC_ACCESS_REQ);
    }
    fn write_prph(&self, addr: u32, v: u32) {
        if self.grab_nic() {
            self.wr(HBUS_TARG_PRPH_WADDR, (addr & 0x00FF_FFFF) | (3 << 24));
            self.wr(HBUS_TARG_PRPH_WDAT, v);
            self.release_nic();
        }
    }
    #[allow(dead_code)]
    fn read_prph(&self, addr: u32) -> u32 {
        if !self.grab_nic() {
            return 0xA5A5_A5A5;
        }
        self.wr(HBUS_TARG_PRPH_RADDR, (addr & 0x00FF_FFFF) | (3 << 24));
        let v = self.rd(HBUS_TARG_PRPH_RDAT);
        self.release_nic();
        v
    }
    fn read_mem(&self, addr: u32, n: usize) -> Vec<u32> {
        let mut v = Vec::with_capacity(n);
        if self.grab_nic() {
            self.wr(HBUS_TARG_MEM_RADDR, addr);
            for _ in 0..n {
                v.push(self.rd(HBUS_TARG_MEM_RDAT));
            }
            self.release_nic();
        }
        v
    }

    // ------------------------------------------------------------ bring-up

    fn prepare_hw(&self) -> Result<(), String> {
        let ready = |c: &Card| {
            c.set(CSR_HW_IF_CONFIG, HW_IF_PCI_OWN_SET);
            c.poll(CSR_HW_IF_CONFIG, HW_IF_PCI_OWN_SET, HW_IF_PCI_OWN_SET, 50)
        };
        if !ready(self) {
            self.set(CSR_DBG_LINK_PWR_MGMT, 0x8000_0000);
            crate::time::busy_wait_us(1000);
            let mut ok = false;
            'outer: for _ in 0..10 {
                self.set(CSR_HW_IF_CONFIG, HW_IF_WAKE_ME);
                for _ in 0..750 {
                    if ready(self) {
                        ok = true;
                        break 'outer;
                    }
                    crate::time::busy_wait_us(200);
                }
                crate::time::busy_wait_us(25_000);
            }
            if !ok {
                return Err("the card didn't become ready (is it owned by the firmware's management engine?)".into());
            }
        }
        self.set(CSR_MBOX_SET, 1 << 5); // OS alive
        Ok(())
    }

    fn sw_reset(&self) {
        self.set(CSR_RESET, 0x80);
        crate::time::busy_wait_us(6000);
    }

    fn apm_init(&self, phy_sku: u32) -> Result<(), String> {
        self.set(CSR_GIO_CHICKEN_BITS, 0x0080_0000); // L1A: no L0S on RX
        self.set(CSR_DBG_HPET_MEM, 0xFFFF_0000);
        self.set(CSR_HW_IF_CONFIG, HW_IF_HAP_WAKE);
        self.set(CSR_GIO, 0x2); // L0S disabled
        self.set(CSR_GP_CNTRL, GP_INIT_DONE);
        if !self.poll(CSR_GP_CNTRL, GP_MAC_CLOCK_READY, GP_MAC_CLOCK_READY, 25_000) {
            return Err("the card's clock didn't start".into());
        }
        // radio configuration from the firmware's PHY SKU + the MAC step from the HW revision
        let hw_rev = self.rd(CSR_HW_REV);
        let val = (hw_rev & 0xF) | ((phy_sku & 3) << 10) | (((phy_sku >> 2) & 3) << 14) | (((phy_sku >> 4) & 3) << 12);
        let mask = 0xF | 0xC00 | 0xC000 | 0x3000 | 0x200 | 0x100 | 0x0020_0000;
        let cur = self.rd(CSR_HW_IF_CONFIG);
        self.wr(CSR_HW_IF_CONFIG, (cur & !mask) | val);
        Ok(())
    }

    fn init_rx(&mut self) -> Result<(), String> {
        unsafe { w8(self.regs + CSR_INT_COALESCING, 0x40) };
        self.rx_free = dma(RX_BUFS * 8, 4096)?;
        self.rx_used = dma(RX_BUFS * 4, 4096)?;
        self.rx_status = dma(64, 64)?;
        self.rx_bufs = dma(RX_BUFS * RB_SIZE, 4096)?;
        for i in 0..RX_BUFS {
            // buffers are 4 KiB aligned; the low 12 bits carry the buffer id (vid, 1-based)
            let addr = (self.rx_bufs + i * RB_SIZE) as u64 | (i as u64 + 1);
            unsafe { w64(self.rx_free + i * 8, addr) };
        }
        self.rx_read = 0;
        // hand all but a few buffers to the card (the write index is a multiple of 8)
        self.wr(RFH_Q0_FRBDCB_WIDX_TRG, ((RX_BUFS - 8) & !7) as u32);
        Ok(())
    }

    fn new_queue(size: usize) -> Result<TxQueue, String> {
        Ok(TxQueue {
            id: 0,
            tfds: dma(size * TFD_SIZE, 4096)?,
            bc: dma(1024, 1024)?,
            first_tb: dma(size * 64, 64)?,
            bufs: dma(size * CMD_BUF, 4096)?,
            size,
            write: 0,
            pending: 0,
        })
    }

    fn context_info(&self, fw: &Image) -> Result<usize, String> {
        let ci = dma(1792, 4096)?;
        let rb_size_code = 0x4u32; // 4K
        let cb = (RX_BUFS.trailing_zeros()) & 0xF;
        let flags = 0x0100 | (cb << 4) | (rb_size_code << 9);
        unsafe {
            w16(ci, self.rd(CSR_HW_REV) as u16); // mac_id
            w16(ci + 2, 0); // version
            w16(ci + 4, (1792 / 4) as u16);
            w32m(ci + 8, flags);
            w64(ci + 24, self.rx_free as u64);
            w64(ci + 32, self.rx_used as u64);
            w64(ci + 40, self.rx_status as u64);
            w64(ci + 48, self.cmdq.tfds as u64);
            w8(ci + 56, (CMD_QUEUE_SIZE.trailing_zeros() - 3) as u8);
        }
        let place = |secs: &[(u32, &[u8])], base: usize| -> Result<(), String> {
            for (k, (_, data)) in secs.iter().enumerate().take(64) {
                let p = dma(data.len().max(16), 4096)?;
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), p as *mut u8, data.len()) };
                unsafe { w64(ci + base + k * 8, p as u64) };
            }
            Ok(())
        };
        place(&fw.umac, 192)?;
        place(&fw.lmac, 192 + 512)?;
        place(&fw.paging, 192 + 1024)?;
        Ok(ci)
    }

    // ------------------------------------------------------------ host commands

    fn push_tfd(&mut self, q_is_cmd: bool, tbs: &[(usize, usize)]) -> usize {
        let q = if q_is_cmd { &mut self.cmdq } else { self.dataq.as_mut().unwrap() };
        let idx = q.write;
        let tfd = q.tfds + idx * TFD_SIZE;
        unsafe {
            core::ptr::write_bytes(tfd as *mut u8, 0, TFD_SIZE);
            w16(tfd, tbs.len() as u16);
            for (k, &(addr, len)) in tbs.iter().enumerate() {
                let tb = tfd + 2 + k * 10;
                w16(tb, len as u16);
                w64(tb + 2, addr as u64);
            }
        }
        idx
    }

    fn kick(&mut self, q_is_cmd: bool) {
        let q = if q_is_cmd { &mut self.cmdq } else { self.dataq.as_mut().unwrap() };
        q.write = (q.write + 1) % q.size;
        q.pending += 1;
        let v = q.write as u32 | ((q.id as u32) << 16);
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        self.wr(HBUS_TARG_WRPTR, v);
    }

    /// Send a host command and wait for its response payload.
    fn command(&mut self, group: u8, id: u8, payload: &[u8]) -> Result<Vec<u8>, String> {
        if self.dead {
            return Err("firmware stopped".into());
        }
        let idx = self.cmdq.write;
        let seq = idx as u16; // queue 0
        let buf = self.cmdq.bufs + idx * CMD_BUF;
        let total = (8 + payload.len()).max(FIRST_TB);
        if total > CMD_BUF {
            return Err("command too large".into());
        }
        unsafe {
            core::ptr::write_bytes(buf as *mut u8, 0, total);
            w8(buf, id);
            w8(buf + 1, group);
            w16(buf + 2, seq);
            w16(buf + 4, payload.len() as u16);
            core::ptr::copy_nonoverlapping(payload.as_ptr(), (buf + 8) as *mut u8, payload.len());
            core::ptr::copy_nonoverlapping(buf as *const u8, (self.cmdq.first_tb + idx * 64) as *mut u8, FIRST_TB);
        }
        let first = self.cmdq.first_tb + idx * 64;
        let tbs: Vec<(usize, usize)> = if total > FIRST_TB { vec![(first, FIRST_TB), (buf + FIRST_TB, total - FIRST_TB)] } else { vec![(first, FIRST_TB)] };
        self.push_tfd(true, &tbs);
        self.kick(true);
        let end = crate::time::uptime_ms() + 2000;
        loop {
            if let Some(p) = self.rx_one(Some(seq)) {
                return Ok(p.data);
            }
            if self.dead {
                return Err(format!("firmware crashed handling command {group:02x}:{id:02x}"));
            }
            if crate::time::uptime_ms() > end {
                return Err(format!("no response to command {group:02x}:{id:02x}"));
            }
        }
    }

    fn cmd_ok(&mut self, group: u8, id: u8, payload: &[u8], what: &str) -> Result<Vec<u8>, String> {
        self.command(group, id, payload).map_err(|e| format!("{what}: {e}"))
    }

    // ------------------------------------------------------------ receive

    /// Process one received packet. If `want` is a command sequence and its response arrives,
    /// return it; everything else is dispatched (frames queued, notifications handled).
    fn rx_one(&mut self, want: Option<u16>) -> Option<Packet> {
        self.check_errors();
        let closed = unsafe { (self.rx_status as *const u16).read_volatile() } as usize & 0xFFF;
        if closed % RX_BUFS == self.rx_read {
            return self.backlog_take(want);
        }
        let i = self.rx_read;
        let vid = unsafe { r32m(self.rx_used + i * 4) } as usize & 0xFFF;
        self.rx_read = (self.rx_read + 1) % RX_BUFS;
        let mut found = None;
        if vid >= 1 && vid <= RX_BUFS {
            let buf = self.rx_bufs + (vid - 1) * RB_SIZE;
            let mut off = 0;
            while off + 8 <= RB_SIZE {
                let len_flags = unsafe { r32m(buf + off) };
                if len_flags == 0x5555_0000 || len_flags == 0 {
                    break;
                }
                let len = (len_flags & 0x3FFF) as usize;
                if len < 4 || off + 4 + len > RB_SIZE {
                    break;
                }
                let hdr = buf + off + 4;
                let (cmd, group, seq) = unsafe { ((hdr as *const u8).read_volatile(), ((hdr + 1) as *const u8).read_volatile(), ((hdr + 2) as *const u16).read_unaligned()) };
                let data = unsafe { core::slice::from_raw_parts((hdr + 4) as *const u8, len - 4) }.to_vec();
                let p = Packet { cmd, group, seq, data };
                if want == Some(seq) && seq & 0x8000 == 0 && found.is_none() {
                    found = Some(p);
                } else {
                    self.dispatch(p);
                }
                off += (4 + len + 0x3F) & !0x3F;
            }
            // Give the buffer back. The card owns free slots up to the published write index,
            // which runs RX_BUFS - 8 slots ahead of the slot just consumed (`i`).
            let w = (i + RX_BUFS - 8) % RX_BUFS;
            unsafe { w64(self.rx_free + w * 8, buf as u64 | vid as u64) };
            self.wr(RFH_Q0_FRBDCB_WIDX_TRG, (((w + 1) % RX_BUFS) & !7) as u32);
        }
        found.or_else(|| self.backlog_take(want))
    }

    fn backlog_take(&mut self, want: Option<u16>) -> Option<Packet> {
        let s = want?;
        let i = self.backlog.iter().position(|p| p.seq == s && p.seq & 0x8000 == 0)?;
        self.backlog.remove(i)
    }

    fn dispatch(&mut self, p: Packet) {
        match p.cmd {
            RX_MPDU => self.on_mpdu(&p.data),
            TX_CMD => self.on_tx_resp(&p.data),
            SCAN_COMPLETE_UMAC => {
                self.scanning = false;
                crate::klog!("iwlwifi: scan complete");
            }
            ALIVE | INIT_COMPLETE => self.backlog.push_back(p),
            _ => {
                if p.seq & 0x8000 == 0 {
                    // a command response we weren't waiting for (yet)
                    self.backlog.push_back(p);
                    while self.backlog.len() > 32 {
                        self.backlog.pop_front();
                    }
                }
            }
        }
    }

    fn on_mpdu(&mut self, d: &[u8]) {
        const DESC: usize = 48;
        if d.len() < DESC {
            return;
        }
        let len = u16::from_le_bytes([d[0], d[1]]) as usize;
        let flags2 = d[3];
        let status = u32::from_le_bytes([d[12], d[13], d[14], d[15]]);
        if status & 3 != 3 || DESC + len > d.len() {
            return; // CRC or overrun error
        }
        let energy = if d[32] != 0 { d[32] } else { d[33] };
        let chan = d[34] as u16;
        let freq = if chan <= 14 { if chan == 14 { 2484 } else { 2407 + chan * 5 } } else { 5000 + chan * 5 };
        let mut f = d[DESC..DESC + len].to_vec();
        if flags2 & 0x20 != 0 {
            // the firmware inserted 2 bytes of padding after the 802.11 header
            let hl = ((flags2 & 0x1F) as usize) * 2;
            if hl + 2 <= f.len() {
                f.drain(hl..hl + 2);
            }
        }
        if self.frames.len() < 512 {
            self.frames.push_back((f, -(energy.min(127) as i8), freq));
        }
    }

    fn on_tx_resp(&mut self, d: &[u8]) {
        if d.len() < 44 {
            return;
        }
        let count = d[0].max(1) as usize;
        let status = u16::from_le_bytes([d[40], d[41]]) & 0xFF;
        if let Some(q) = self.dataq.as_mut() {
            q.pending = q.pending.saturating_sub(count);
        }
        if status == 1 {
            self.fail_streak = 0;
            self.ok_streak += 1;
            if self.ok_streak >= 30 && self.rate + 1 < OFDM_RATES.len() {
                self.rate += 1;
                self.ok_streak = 0;
            }
        } else {
            self.ok_streak = 0;
            self.fail_streak += 1;
            if self.fail_streak >= 3 && self.rate > 0 {
                self.rate -= 1;
                self.fail_streak = 0;
            }
        }
    }

    fn check_errors(&mut self) {
        if self.dead {
            return;
        }
        let int = self.rd(CSR_INT);
        if int & (INT_SW_ERR | INT_HW_ERR) != 0 && int != 0xFFFF_FFFF {
            self.dead = true;
            self.wr(CSR_INT, int);
            let lmac = if self.error_table != 0 { self.read_mem(self.error_table, 12) } else { Vec::new() };
            let umac = if self.umac_error_table != 0 { self.read_mem(self.umac_error_table, 8) } else { Vec::new() };
            crate::klog!("iwlwifi: FIRMWARE ERROR (CSR_INT {int:08x})");
            crate::klog!("iwlwifi:   lmac error table {:x?}", lmac);
            crate::klog!("iwlwifi:   umac error table {:x?}", umac);
            crate::ui::notify_later("Wi-Fi card stopped", "The Intel Wi-Fi firmware reported an error. Details are in the system log.", crate::apps::Level::Warning);
        }
    }

    /// Wait for a notification (cmd id) with a timeout.
    fn wait_notif(&mut self, cmd: u8, timeout_ms: u64) -> Option<Vec<u8>> {
        let end = crate::time::uptime_ms() + timeout_ms;
        loop {
            if let Some(i) = self.backlog.iter().position(|p| p.cmd == cmd && (cmd != ALIVE || p.group == 0)) {
                return self.backlog.remove(i).map(|p| p.data);
            }
            self.rx_one(None);
            if self.dead || crate::time::uptime_ms() > end {
                return None;
            }
        }
    }

    // ------------------------------------------------------------ firmware operation

    fn boot(&mut self, fw: &Image) -> Result<(), String> {
        self.prepare_hw()?;
        self.sw_reset();
        self.prepare_hw()?;
        self.wr(CSR_INT_MASK, 0);
        self.wr(CSR_INT, 0xFFFF_FFFF);
        if self.rd(CSR_GP_CNTRL) & GP_HW_RF_KILL_SW == 0 {
            crate::klog!("iwlwifi: radio is switched off (airplane mode / hardware switch)");
        }
        self.wr(CSR_UCODE_DRV_GP1_CLR, 0x2); // software rfkill off
        self.wr(CSR_UCODE_DRV_GP1_CLR, 0x4); // commands unblocked
        self.apm_init(fw.phy_sku)?;
        self.init_rx()?;
        self.set(CSR_MAC_SHADOW_REG_CTRL, 0x800F_FFFF);
        let ci = self.context_info(fw)?;
        self.wr(CSR_CTXT_INFO_BA, ci as u32);
        self.wr(CSR_CTXT_INFO_BA + 4, (ci as u64 >> 32) as u32);
        self.write_prph(UREG_CPU_INIT_RUN, 1);
        let alive = self.wait_notif(ALIVE, 2000).ok_or_else(|| {
            let int = self.rd(CSR_INT);
            format!("the firmware didn't start (CSR_INT {int:08x})")
        })?;
        let status = u16::from_le_bytes([alive[0], alive[1]]);
        if status != 0xCAFE {
            return Err(format!("firmware reported a bad ALIVE status {status:04x}"));
        }
        // lmac[0].dbg_ptrs.error_event_table_ptr, umac.dbg_ptrs.error_info_addr
        if alive.len() >= 4 + 2 * 48 + 16 {
            self.error_table = u32::from_le_bytes(alive[20..24].try_into().unwrap());
            let um = 4 + 2 * 48;
            self.umac_error_table = u32::from_le_bytes(alive[um + 8..um + 12].try_into().unwrap());
        }
        crate::klog!("iwlwifi: firmware {} alive", fw.version);

        self.cmd_ok(SYSTEM, INIT_EXTENDED_CFG, &Cmd::new().u32(1 << 1).0, "init config")?;
        self.cmd_ok(NVM, NVM_ACCESS_COMPLETE, &Cmd::new().u32(0).0, "NVM access")?;
        self.wait_notif(INIT_COMPLETE, 2000).ok_or("the firmware didn't finish initializing")?;
        let nvm = self.cmd_ok(NVM, NVM_GET_INFO, &Cmd::new().u32(0).0, "NVM info")?;
        if nvm.len() >= 20 {
            self.tx_chains = u32::from_le_bytes(nvm[12..16].try_into().unwrap()) & 0xF;
            self.rx_chains = u32::from_le_bytes(nvm[16..20].try_into().unwrap()) & 0xF;
        }
        if self.tx_chains == 0 {
            self.tx_chains = (fw.phy_sku >> 16) & 0xF;
            self.rx_chains = (fw.phy_sku >> 20) & 0xF;
        }
        self.mac = self.read_mac();
        crate::klog!("iwlwifi: MAC {}, antennas tx {:x} rx {:x}", crate::net::fmt_mac(self.mac), self.tx_chains, self.rx_chains);

        self.cmd_ok(LONG, TX_ANT_CONFIGURATION, &Cmd::new().u32(self.tx_chains).0, "antenna config")?;
        self.cmd_ok(LONG, BT_CONFIG, &Cmd::new().u32(1).u32(0).0, "BT coexistence")?;
        self.cmd_ok(LONG, POWER_TABLE, &Cmd::new().u16(0).u16(0).0, "device power")?;
        self.cmd_ok(LONG, MCC_UPDATE, &Cmd::new().u16(0x5A5A).u8(0).u8(0).u32(0).zeros(20).0, "regulatory domain")?;
        self.cmd_ok(LONG, SCAN_CFG, &Cmd::new().u8(0).u8(0).u8(0).u8(0).u32(self.tx_chains).u32(self.rx_chains).0, "scan config")?;
        self.phy_context(ACTION_ADD, 1)?;
        self.mac_context(ACTION_ADD, &[0xFF; 6], false, 0, 100)?;
        let pm = Cmd::new().u32(0).u16(0).u16(25).u32(0).u32(0).u8(0).u8(0).u8(0).u8(0).0;
        self.cmd_ok(LONG, MAC_PM_POWER_TABLE, &pm, "power save")?;
        Ok(())
    }

    fn read_mac(&self) -> Mac {
        let flip = |a: u32, b: u32| -> Mac {
            let x = a.to_le_bytes();
            let y = b.to_le_bytes();
            [x[3], x[2], x[1], x[0], y[1], y[0]]
        };
        let strap = flip(self.rd(CSR_MAC_ADDR_BASE + 8), self.rd(CSR_MAC_ADDR_BASE + 12));
        if strap != [0; 6] && strap != [0xFF; 6] && strap[0] & 1 == 0 {
            return strap;
        }
        flip(self.rd(CSR_MAC_ADDR_BASE), self.rd(CSR_MAC_ADDR_BASE + 4))
    }

    fn phy_context(&mut self, action: u32, channel: u8) -> Result<(), String> {
        let band = if channel <= 14 { 1u8 } else { 0u8 };
        let cmd = Cmd::new()
            .u32(0) // id 0, color 0
            .u32(action)
            .u32(channel as u32)
            .u8(band)
            .u8(0) // 20 MHz
            .u8(0) // control channel position
            .u8(0)
            .u32(0) // lmac
            .u32(0) // rx chains: configured with RLC below
            .u32(0)
            .u8(0)
            .zeros(3)
            .0;
        self.cmd_ok(LONG, PHY_CONTEXT, &cmd, "PHY context")?;
        let chains = (self.rx_chains & 7) << 1 | (2 << 10) | (2 << 12);
        let rlc = Cmd::new().u32(0).u32(chains).u32(0).zeros(16).u8(0).zeros(3).0;
        self.cmd_ok(DATA_PATH, RLC_CONFIG, &rlc, "RX chains")?;
        self.channel = (if band == 1 { 2407 + channel as u16 * 5 } else { 5000 + channel as u16 * 5 }, channel);
        Ok(())
    }

    fn mac_context(&mut self, action: u32, bssid: &Mac, assoc: bool, aid: u16, beacon_int: u16) -> Result<(), String> {
        let ghz5 = self.channel.1 > 14;
        let filter = FILTER_ACCEPT_GRP | if assoc { 0 } else { FILTER_IN_BEACON };
        let mut c = Cmd::new()
            .u32(0) // mac 0 color 0
            .u32(action)
            .u32(MAC_TYPE_BSS_STA)
            .u32(0) // tsf id
            .bytes(&self.mac)
            .u16(0)
            .bytes(bssid)
            .u16(0)
            .u32(if ghz5 { 0 } else { 0x3 }) // basic CCK: 1, 2 Mbit/s
            .u32(0x15) // basic OFDM: 6, 12, 24 Mbit/s
            .u32(0) // protection
            .u32(0) // short preamble
            .u32(0) // short slot
            .u32(filter)
            .u32(0); // qos flags
        // EDCA parameters for BK, BE, VI, VO and multicast (cw_min, cw_max, aifsn, fifos, txop)
        for (cwmin, cwmax, aifsn, fifo, txop) in [(15u16, 1023u16, 7u8, 0u8, 0u16), (15, 1023, 3, 1, 0), (7, 15, 2, 2, 94 * 32), (3, 7, 2, 3, 47 * 32), (15, 1023, 3, 5, 0)] {
            c = c.u16(cwmin).u16(cwmax).u8(aifsn).u8(1 << fifo).u16(txop);
        }
        // station data (48 bytes: the largest member of the union)
        let bi = beacon_int.max(1) as u32;
        c = c.u32(assoc as u32).u32(0).u64(0).u32(bi).u32(0).u32(bi).u32(0).u32(10).u32(aid as u32).u32(0).u32(0);
        self.cmd_ok(LONG, MAC_CONTEXT, &c.0, "MAC context").map(|_| ())
    }

    fn binding(&mut self, action: u32) -> Result<(), String> {
        let c = Cmd::new().u32(0).u32(action).u32(0).u32(FW_CTXT_INVALID).u32(FW_CTXT_INVALID).u32(0).u32(0).0;
        self.cmd_ok(LONG, BINDING_CONTEXT, &c, "binding").map(|_| ())
    }

    fn add_station(&mut self, bssid: &Mac, modify: bool, aid: u16) -> Result<(), String> {
        let c = Cmd::new()
            .u8(modify as u8)
            .u8(0)
            .u16(0xFFFF) // no aggregation
            .u32(0) // mac 0
            .bytes(bssid)
            .u16(0)
            .u8(0) // station 0
            .u8(0)
            .u16(0)
            .u32(0)
            .u32(0)
            .u8(0)
            .u8(0)
            .u16(0)
            .u16(0)
            .u8(0)
            .u8(0) // link station
            .u16(aid)
            .u16(0)
            .u32(0)
            .u16(0)
            .u8(0)
            .u8(0)
            .0;
        let r = self.cmd_ok(LONG, ADD_STA, &c, "add station")?;
        if r.len() >= 4 && u32::from_le_bytes(r[..4].try_into().unwrap()) & 0xFF != 1 {
            return Err(format!("station refused (status {:x})", r[0]));
        }
        Ok(())
    }

    fn alloc_queue(&mut self) -> Result<(), String> {
        let mut q = Self::new_queue(DATA_QUEUE_SIZE)?;
        let cb = (DATA_QUEUE_SIZE.trailing_zeros() - 3) as u32;
        let c = Cmd::new().u32(0).u32(1).u8(MGMT_TID).zeros(3).u32(0).u32(cb).u64(q.bc as u64).u64(q.tfds as u64).0;
        let r = self.cmd_ok(DATA_PATH, SCD_QUEUE_CONFIG, &c, "TX queue")?;
        if r.len() < 8 {
            return Err("bad TX queue response".into());
        }
        q.id = u16::from_le_bytes([r[0], r[1]]);
        q.write = u16::from_le_bytes([r[4], r[5]]) as usize % DATA_QUEUE_SIZE;
        crate::klog!("iwlwifi: TX queue {} ready", q.id);
        self.dataq = Some(q);
        Ok(())
    }

    fn free_queue(&mut self) {
        if self.dataq.take().is_some() {
            let c = Cmd::new().u32(1).u32(1).u32(MGMT_TID as u32).zeros(24).0;
            let _ = self.command(DATA_PATH, SCD_QUEUE_CONFIG, &c);
        }
    }

    fn session_protection(&mut self, on: bool) {
        let c = Cmd::new().u32(0).u32(if on { ACTION_ADD } else { ACTION_REMOVE }).u32(0).u32(900).u32(1).u32(0).0;
        let _ = self.command(MAC_CONF, SESSION_PROTECTION, &c);
    }

    fn send_frame(&mut self, frame: &[u8]) -> bool {
        if self.dead || frame.len() < 24 {
            return false;
        }
        let Some(q) = self.dataq.as_ref() else { return false };
        if q.pending >= q.size - 4 {
            return false;
        }
        let is_data = frame[0] & 0x0C == 0x08;
        let hdr_len = crate::wifi::ieee80211::data_header_len(frame).min(frame.len());
        let hdr_len = if is_data { hdr_len } else { 24 };
        let ghz5 = self.channel.1 > 14;
        let ant = 1u32 << 14;
        let rate = if is_data && frame[0] & 0x40 == 0 {
            0x100 | OFDM_RATES[self.rate] | ant // OFDM data rate
        } else if ghz5 {
            0x100 | ant // 6 Mbit/s OFDM
        } else {
            ant // 1 Mbit/s CCK
        };
        let pad = hdr_len % 4 != 0;
        let offload = ((hdr_len as u16 / 2) << 8) | if pad { 1 << 13 } else { 0 };
        let flags = 1u32 | (1 << 1) | if is_data { 0 } else { 1 << 2 }; // fixed rate, no encryption, mgmt high priority
        let q = self.dataq.as_mut().unwrap();
        let idx = q.write;
        let qid = q.id;
        let buf = q.bufs + idx * CMD_BUF;
        let first = q.first_tb + idx * 64;
        // [cmd header 4][tx cmd 20][802.11 header (+pad)] | payload
        let mut dev = Vec::with_capacity(48 + hdr_len);
        dev.extend_from_slice(&[TX_CMD, 0]);
        dev.extend_from_slice(&(((qid as u16) << 8) | idx as u16).to_le_bytes());
        dev.extend_from_slice(&(frame.len() as u16).to_le_bytes());
        dev.extend_from_slice(&offload.to_le_bytes());
        dev.extend_from_slice(&flags.to_le_bytes());
        dev.extend_from_slice(&[0; 8]); // dram sec info
        dev.extend_from_slice(&rate.to_le_bytes());
        dev.extend_from_slice(&frame[..hdr_len]);
        while pad && dev.len() % 4 != 0 {
            dev.push(0);
        }
        let payload = &frame[hdr_len..];
        if dev.len() + payload.len() > CMD_BUF {
            return false;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(dev.as_ptr(), buf as *mut u8, dev.len());
            core::ptr::copy_nonoverlapping(payload.as_ptr(), (buf + dev.len()) as *mut u8, payload.len());
            core::ptr::copy_nonoverlapping(dev.as_ptr(), first as *mut u8, FIRST_TB);
        }
        let mut tbs = vec![(first, FIRST_TB), (buf + FIRST_TB, dev.len() - FIRST_TB)];
        if !payload.is_empty() {
            tbs.push((buf + dev.len(), payload.len()));
        }
        // byte-count table entry: length in dwords | fetch chunks
        let filled = 2 + tbs.len() * 10;
        let chunks = filled.div_ceil(64) - 1;
        let bc = (frame.len().div_ceil(4) as u16) | ((chunks as u16) << 12);
        unsafe { w16(q.bc + idx * 2, bc) };
        self.push_tfd(false, &tbs);
        self.kick(false);
        true
    }

    fn start_scan(&mut self, ssid: &str) -> bool {
        if self.dead {
            return false;
        }
        if self.scanning {
            let _ = self.command(LONG, SCAN_ABORT_UMAC, &Cmd::new().u32(self.scan_uid).u32(0).0);
        }
        self.scan_uid = (self.scan_uid + 1) & 0xF;
        let directed = !ssid.is_empty();
        let mut b = Cmd::new().u32(self.scan_uid).u32(6); // uid, priority
        // general parameters (36 bytes)
        let gen_flags: u16 = (1 << 1) | (1 << 7) | if directed { 1 << 6 } else { 0 }; // pass-all, adaptive dwell
        b = b.u16(gen_flags).u8(0).u8(0).u8(10).u8(10).u8(2).u8(8).u8(10).u8(0).u16(if directed { 100 } else { 300 }).u32(0).u32(0).u32(0).u32(0).u32(6).u8(110).u8(110).u8(0).u8(0);
        // channel parameters: flags, count, n_aps override, 67 channel configs
        let mut chans: Vec<u8> = (1..=13).collect();
        chans.extend_from_slice(&[36, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108, 112, 116, 120, 124, 128, 132, 136, 140, 144, 149, 153, 157, 161, 165]);
        b = b.u8(1 << 5).u8(chans.len() as u8).u8(10).u8(2);
        for k in 0..67 {
            match chans.get(k) {
                Some(&ch) => b = b.u32(if directed { 1 } else { 0 }).u8(ch).u8(if ch <= 14 { 1 } else { 0 }).u8(1).u8(0),
                None => b = b.zeros(8),
            }
        }
        // periodic parameters: one iteration
        b = b.u16(0).u8(1).u8(0).zeros(4).u16(0).u16(0);
        // probe request template: header + empty SSID | 2.4 GHz rates + DS | 5 GHz rates | (none)
        let mut t = Vec::with_capacity(96);
        t.extend_from_slice(&[0x40, 0, 0, 0]);
        t.extend_from_slice(&[0xFF; 6]);
        t.extend_from_slice(&self.mac);
        t.extend_from_slice(&[0xFF; 6]);
        t.extend_from_slice(&[0, 0, 0, 0]);
        let band2 = t.len();
        t.extend_from_slice(&[1, 8, 0x82, 0x84, 0x8B, 0x96, 0x0C, 0x12, 0x18, 0x24, 50, 4, 0x30, 0x48, 0x60, 0x6C, 3, 1, 0]);
        let band5 = t.len();
        t.extend_from_slice(&[1, 8, 0x8C, 0x12, 0x98, 0x24, 0xB0, 0x48, 0x60, 0x6C]);
        let end = t.len();
        b = b.u16(0).u16(26).u16(band2 as u16).u16((band5 - band2) as u16).u16(band5 as u16).u16((end - band5) as u16).u16(end as u16).u16(0).u16(end as u16).u16(0);
        let mut tb = t.clone();
        tb.resize(512, 0);
        b = b.bytes(&tb);
        b = b.u8(0).u8(0).u16(0);
        // direct SSIDs (20 x 34 bytes)
        for k in 0..20 {
            if k == 0 && directed {
                let s = ssid.as_bytes();
                let n = s.len().min(32);
                b = b.u8(0).u8(n as u8).bytes(&s[..n]).zeros(32 - n);
            } else {
                b = b.zeros(34);
            }
        }
        b = b.zeros(8 * 4 + 16 * 6); // short SSIDs, BSSIDs
        match self.command(LONG, SCAN_REQ_UMAC, &b.0) {
            Ok(_) => {
                self.scanning = true;
                true
            }
            Err(e) => {
                crate::klog!("iwlwifi: scan request failed: {e}");
                false
            }
        }
    }
}

// ---------------------------------------------------------------- the Wi-Fi layer's view

struct IntelRadio {
    card: Card,
}

impl WifiHw for IntelRadio {
    fn mac(&self) -> [u8; 6] {
        self.card.mac
    }
    fn bands(&self) -> Bands {
        Bands { ghz2: true, ghz5: true }
    }
    fn set_channel(&mut self, _freq: u16) {
        // The firmware chooses channels itself (scans, session protection).
    }
    fn tx(&mut self, frame: &[u8]) -> bool {
        // Probe requests come from the firmware scan; everything else needs the AP's queue.
        if frame.first() == Some(&0x40) {
            return true;
        }
        self.card.send_frame(frame)
    }
    fn rx(&mut self, f: &mut dyn FnMut(&[u8], i8, u16)) -> bool {
        if self.card.frames.is_empty() {
            for _ in 0..16 {
                self.card.rx_one(None);
                if !self.card.frames.is_empty() {
                    break;
                }
                let closed = unsafe { (self.card.rx_status as *const u16).read_volatile() } as usize & 0xFFF;
                if closed % RX_BUFS == self.card.rx_read {
                    break;
                }
            }
        }
        match self.card.frames.pop_front() {
            Some((fr, s, freq)) => {
                f(&fr, s, freq);
                true
            }
            None => false,
        }
    }
    fn hw_scan(&mut self, ssid: &str) -> bool {
        self.card.start_scan(ssid)
    }
    fn scanning(&self) -> bool {
        self.card.scanning && !self.card.dead
    }
    fn prepare(&mut self, bss: &Bss) {
        let c = &mut self.card;
        let ch = crate::wifi::ieee80211::channel_of(bss.freq) as u8;
        let r = (|| -> Result<(), String> {
            if c.sta_added {
                c.free_queue();
                let _ = c.command(LONG, REMOVE_STA, &Cmd::new().u8(0).zeros(3).0);
                c.sta_added = false;
            }
            if c.bound {
                c.binding(ACTION_REMOVE)?;
                c.bound = false;
            }
            c.phy_context(ACTION_MODIFY, ch)?;
            c.binding(ACTION_ADD)?;
            c.bound = true;
            c.mac_context(ACTION_MODIFY, &bss.bssid, false, 0, bss.beacon_int)?;
            c.add_station(&bss.bssid, false, 0)?;
            c.sta_added = true;
            c.alloc_queue()?;
            c.session_protection(true);
            Ok(())
        })();
        if let Err(e) = r {
            crate::klog!("iwlwifi: couldn't prepare the connection: {e}");
        }
    }
    fn associated(&mut self, bss: &Bss, aid: u16) {
        let c = &mut self.card;
        c.associated = true;
        if let Err(e) = c.mac_context(ACTION_MODIFY, &bss.bssid, true, aid, bss.beacon_int).and_then(|_| c.add_station(&bss.bssid, true, aid)) {
            crate::klog!("iwlwifi: association update failed: {e}");
        }
        c.session_protection(false);
    }
    fn disconnected(&mut self) {
        let c = &mut self.card;
        if c.dead {
            return;
        }
        c.associated = false;
        c.session_protection(false);
        c.free_queue();
        if c.sta_added {
            let _ = c.command(LONG, REMOVE_STA, &Cmd::new().u8(0).zeros(3).0);
            c.sta_added = false;
        }
        if c.bound {
            let _ = c.binding(ACTION_REMOVE);
            c.bound = false;
        }
        let _ = c.mac_context(ACTION_MODIFY, &[0xFF; 6], false, 0, 100);
    }
    fn poll(&mut self) {
        self.card.check_errors();
    }
}

#[derive(Default)]
pub struct IwlWifi {
    devices: Vec<Device>,
    running: Option<String>,
}

impl Driver for IwlWifi {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.devices = super::pci::find(|d| d.vendor == 0x8086 && IDS.contains(&d.device));
        !self.devices.is_empty()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.vendor == 0x8086 && IDS.contains(&d.device)
    }
    fn start(&mut self) -> Result<(), String> {
        let d = self.devices[0].clone();
        let fw = parse_firmware(FW_CC_A0)?;
        crate::klog!(
            "iwlwifi: {} at {}, firmware {} ({} lmac / {} umac / {} paging sections)",
            d.friendly(),
            d.location(),
            fw.version,
            fw.lmac.len(),
            fw.umac.len(),
            fw.paging.len()
        );
        let regs = d.bar(0).ok_or("no memory BAR")? as usize;
        d.enable_dma();
        let cmdq = Card::new_queue(CMD_QUEUE_SIZE)?;
        let mut card = Card {
            regs,
            mac: [0; 6],
            tx_chains: 0,
            rx_chains: 0,
            cmdq,
            dataq: None,
            rx_free: 0,
            rx_used: 0,
            rx_status: 0,
            rx_bufs: 0,
            rx_read: 0,
            backlog: VecDeque::new(),
            frames: VecDeque::new(),
            error_table: 0,
            umac_error_table: 0,
            dead: false,
            scanning: false,
            scan_uid: 0,
            channel: (2412, 1),
            associated: false,
            sta_added: false,
            bound: false,
            rate: 3,
            fail_streak: 0,
            ok_streak: 0,
        };
        crate::klog!("iwlwifi: hardware revision {:08x}", card.rd(CSR_HW_REV));
        card.boot(&fw).inspect_err(|e| crate::klog!("iwlwifi: start failed: {e}"))?;
        let name = format!("Intel Wi-Fi 6 AX200 ({})", crate::net::fmt_mac(card.mac));
        self.running = Some(name.clone());
        crate::wifi::attach(MANIFEST.id, String::from("Intel Wi-Fi 6 AX200"), Box::new(IntelRadio { card }));
        Ok(())
    }
    fn stop(&mut self) {
        crate::wifi::detach(MANIFEST.id);
        if self.running.take().is_some() {
            if let Some(d) = self.devices.first() {
                d.disable_dma();
            }
        }
    }
    fn details(&self) -> String {
        self.running.clone().unwrap_or_else(|| format!("{} card(s)", self.devices.len()))
    }
}
