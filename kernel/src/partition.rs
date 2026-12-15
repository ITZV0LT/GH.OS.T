//! Partition table parsing: GPT, MBR (with extended/logical partitions) and Apple Partition Map.
//! Works on any byte source (disk images today, block devices once storage drivers land).

use crate::formats::{crc32, le16, le32};
use crate::fs::magic;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug)]
pub struct Partition {
    pub index: usize,
    pub start_lba: u64,
    pub sectors: u64,
    pub sector_size: u32,
    pub type_name: String,
    pub name: String,
    /// Filesystem found inside the partition by signature.
    pub fs: Option<&'static str>,
    /// GPT partition GUID, or a synthetic id for MBR/APM.
    pub uuid: String,
    /// EFI system, Microsoft reserved, recovery, BIOS boot...: hidden from auto-mount by default.
    pub system: bool,
}

impl Partition {
    pub fn byte_start(&self) -> u64 {
        self.start_lba * self.sector_size as u64
    }
    pub fn byte_len(&self) -> u64 {
        self.sectors * self.sector_size as u64
    }
}

const SECTOR: usize = 512;

/// Random-access byte source: a disk image in memory or a block device.
pub struct Src<'a> {
    pub read: &'a mut dyn FnMut(u64, usize) -> Vec<u8>,
    pub size: u64,
    pub ss: u64,
}

impl Src<'_> {
    fn get(&mut self, off: u64, len: usize) -> Vec<u8> {
        if off >= self.size {
            return alloc::vec![0; len];
        }
        let n = len.min((self.size - off) as usize);
        let mut v = (self.read)(off, n);
        v.resize(len, 0);
        v
    }
}

fn le64(d: &[u8], o: usize) -> u64 {
    le32(d, o) as u64 | (le32(d, o + 4) as u64) << 32
}

fn guid(d: &[u8]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        le32(d, 0),
        le16(d, 4),
        le16(d, 6),
        d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]
    )
}

fn gpt_type(g: &str) -> (&'static str, bool) {
    match g {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => ("EFI System", true),
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => ("Microsoft basic data", false),
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => ("Microsoft reserved", true),
        "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" => ("Windows recovery", true),
        "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3" => ("Windows LDM metadata", true),
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => ("Linux filesystem", false),
        "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => ("Linux swap", true),
        "E6D6D379-F507-44C2-A23C-238F2A3DF928" => ("Linux LVM", false),
        "A19D880F-05FC-4D3B-A006-743F0F84911E" => ("Linux RAID", false),
        "CA7D7CCB-63ED-4C53-861C-1742536059CC" => ("Linux LUKS", false),
        "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709" => ("Linux root (x86-64)", false),
        "933AC7E1-2EB4-4F13-B844-0E14E2AEF915" => ("Linux /home", false),
        "BC13C2FF-59E6-4262-A352-B275FD6F7172" => ("Linux /boot (XBOOTLDR)", false),
        "7C3457EF-0000-11AA-AA11-00306543ECAC" => ("Apple APFS", false),
        "48465300-0000-11AA-AA11-00306543ECAC" => ("Apple HFS+", false),
        "426F6F74-0000-11AA-AA11-00306543ECAC" => ("Apple boot", true),
        "21686148-6449-6E6F-744E-656564454649" => ("BIOS boot", true),
        "516E7CB4-6ECF-11D6-8FF8-00022D09712B" => ("FreeBSD data", false),
        "83BD6B9D-7F41-11DC-BE0B-001560B84F0F" => ("FreeBSD boot", true),
        "6A898CC3-1DD2-11B2-99A6-080020736631" => ("ZFS", false),
        "FE3A2A5D-4F32-41A7-B725-ACCC3285A309" => ("ChromeOS kernel", true),
        _ => ("Unknown type", false),
    }
}

fn mbr_type(t: u8) -> (&'static str, bool) {
    match t {
        0x01 => ("FAT12", false),
        0x04 | 0x06 | 0x0E => ("FAT16", false),
        0x05 | 0x0F | 0x85 => ("Extended", false),
        0x00 => ("Disc image", false),
        0x07 => ("NTFS / exFAT / HPFS", false),
        0x0B | 0x0C => ("FAT32", false),
        0x11 | 0x14 | 0x16 | 0x17 | 0x1B | 0x1C | 0x1E => ("Hidden FAT/NTFS", true),
        0x27 => ("Windows recovery", true),
        0x82 => ("Linux swap", true),
        0x83 => ("Linux", false),
        0x8E => ("Linux LVM", false),
        0xA5 => ("FreeBSD", false),
        0xA6 => ("OpenBSD", false),
        0xA9 => ("NetBSD", false),
        0xAF => ("Apple HFS+", false),
        0xEE => ("GPT protective", true),
        0xEF => ("EFI System", true),
        0xFD => ("Linux RAID", false),
        _ => ("Unknown", false),
    }
}

fn detect_fs(src: &mut Src, byte_off: u64) -> Option<&'static str> {
    let head = src.get(byte_off, 70_000);
    match &head[32769..32774] {
        b"CD001" => return Some("ISO 9660"),
        b"BEA01" => return Some("UDF"),
        _ => {}
    }
    // an LVM physical volume: its label is in one of the first four sectors
    if (0..4).any(|s| &head[s * 512..s * 512 + 8] == b"LABELONE" && &head[s * 512 + 24..s * 512 + 32] == b"LVM2 001") {
        return Some("LVM");
    }
    let t = magic::identify(&head);
    matches!(t.category, magic::Category::Filesystem | magic::Category::Encrypted).then_some(t.name)
}

/// Parse an in-memory disk image (512-byte sectors).
pub fn parse(data: &[u8]) -> (&'static str, Vec<Partition>) {
    let mut read = |off: u64, len: usize| data[off as usize..(off as usize + len).min(data.len())].to_vec();
    parse_src(&mut Src { read: &mut read, size: data.len() as u64, ss: 512 })
}

/// Returns (scheme name, partitions).
pub fn parse_src(src: &mut Src) -> (&'static str, Vec<Partition>) {
    let ss = src.ss;
    let lba1 = src.get(ss, 512);
    if &lba1[..8] == b"EFI PART" {
        if let Some(p) = parse_gpt(src, &lba1) {
            return ("GPT", p);
        }
    }
    let lba0 = src.get(0, 512);
    if &lba0[..2] == b"ER" && &src.get(512, 2)[..] == b"PM" {
        return ("Apple Partition Map", parse_apm(src));
    }
    if lba0[510] == 0x55 && lba0[511] == 0xAA {
        let parts = parse_mbr(src, &lba0);
        if !parts.is_empty() {
            return ("MBR", parts);
        }
    }
    // a disc image (ISO 9660 descriptors or UDF's volume recognition at 32 KiB), an LVM physical
    // volume, or a filesystem filling the disk
    if let Some(fs) = detect_fs(src, 0) {
        let p = Partition {
            index: 1,
            start_lba: 0,
            sectors: src.size / ss,
            sector_size: ss as u32,
            type_name: "Whole disk".into(),
            name: String::new(),
            fs: Some(fs),
            uuid: "whole".into(),
            system: false,
        };
        return ("Superfloppy (no partition table)", alloc::vec![p]);
    }
    ("Unknown", Vec::new())
}

fn parse_gpt(src: &mut Src, h: &[u8]) -> Option<Vec<Partition>> {
    let ss = src.ss;
    let hsize = (le32(h, 12) as usize).clamp(92, 512);
    let mut hdr = h[..hsize].to_vec();
    let stored = le32(&hdr, 16);
    hdr[16..20].fill(0);
    if crc32(&hdr) != stored {
        crate::klog!("gpt: header CRC mismatch (continuing read-only)");
    }
    let entries_lba = le64(h, 72);
    let count = (le32(h, 80) as usize).min(256);
    let esize = (le32(h, 84) as usize).clamp(128, 512);
    let table = src.get(entries_lba * ss, count * esize);
    let mut out = Vec::new();
    for i in 0..count {
        let e = &table[i * esize..(i + 1) * esize];
        if e[..16].iter().all(|&b| b == 0) {
            continue;
        }
        let first = le64(e, 32);
        let last = le64(e, 40);
        let name: String = char::decode_utf16(e[56..128].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0))
            .map(|r| r.unwrap_or('?'))
            .collect();
        let (type_name, system) = gpt_type(&guid(&e[..16]));
        out.push(Partition {
            // the entry's slot, as firmware boot paths and Linux (sdaN) number it, gaps included
            index: i + 1,
            start_lba: first,
            sectors: last.saturating_sub(first) + 1,
            sector_size: ss as u32,
            type_name: type_name.into(),
            name,
            fs: detect_fs(src, first * ss),
            uuid: guid(&e[16..32]),
            system,
        });
    }
    Some(out)
}

fn parse_mbr(src: &mut Src, d: &[u8]) -> Vec<Partition> {
    let ss = src.ss;
    let disk_sig = le32(d, 440);
    let mut out = Vec::new();
    for i in 0..4 {
        let e = &d[446 + i * 16..446 + i * 16 + 16];
        let t = e[4];
        let start = le32(e, 8) as u64;
        let len = le32(e, 12) as u64;
        // type 0 is "empty", but hybrid ISOs use it on purpose for the disc itself (active, from
        // sector 0) so Windows leaves it alone
        if len == 0 || t == 0 && !(e[0] == 0x80 || start == 0) {
            continue;
        }
        if matches!(t, 0x05 | 0x0F | 0x85) {
            let mut ebr = start;
            for _ in 0..64 {
                let b = src.get(ebr * ss, 512);
                if b[510] != 0x55 || b[511] != 0xAA {
                    break;
                }
                let l = &b[446..462];
                if l[4] != 0 {
                    let s = ebr + le32(l, 8) as u64;
                    let (tn, system) = mbr_type(l[4]);
                    out.push(Partition {
                        index: out.len() + 1,
                        start_lba: s,
                        sectors: le32(l, 12) as u64,
                        sector_size: ss as u32,
                        type_name: format!("Logical: {tn}"),
                        name: String::new(),
                        fs: detect_fs(src, s * ss),
                        uuid: format!("{disk_sig:08X}-{s}"),
                        system,
                    });
                }
                let n = &b[462..478];
                if n[4] == 0 {
                    break;
                }
                ebr = start + le32(n, 8) as u64;
            }
            continue;
        }
        let active = if e[0] == 0x80 { " (active)" } else { "" };
        let (tn, system) = mbr_type(t);
        out.push(Partition {
            index: out.len() + 1,
            start_lba: start,
            sectors: len,
            sector_size: ss as u32,
            type_name: format!("{tn}{active}"),
            name: format!("type 0x{t:02X}"),
            fs: detect_fs(src, start * ss),
            uuid: format!("{disk_sig:08X}-{start}"),
            system,
        });
    }
    out
}

fn parse_apm(src: &mut Src) -> Vec<Partition> {
    let first = src.get(SECTOR as u64, 512);
    let n = crate::formats::be32(&first, 4) as usize;
    let mut out = Vec::new();
    for i in 0..n.min(64) {
        let d = src.get((SECTOR * (i + 1)) as u64, 512);
        if &d[..2] != b"PM" {
            break;
        }
        let cstr = |a: usize, b: usize| -> String {
            let s = &d[a..b];
            String::from_utf8_lossy(&s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())]).into_owned()
        };
        let start = crate::formats::be32(&d, 8) as u64;
        let ty = cstr(48, 80);
        let system = ty.starts_with("Apple_partition_map") || ty == "Apple_Free" || ty.starts_with("Apple_Driver");
        out.push(Partition {
            index: i + 1,
            start_lba: start,
            sectors: crate::formats::be32(&d, 12) as u64,
            sector_size: 512,
            name: cstr(16, 48),
            fs: detect_fs(src, start * 512),
            uuid: format!("apm-{start}"),
            type_name: ty,
            system,
        });
    }
    out
}

/// Build a small GPT disk image (used for the built-in demo and tests).
pub fn build_demo_gpt(total_sectors: u64, parts: &[(&str, &str, u64, u64)]) -> Vec<u8> {
    let mut d = alloc::vec![0u8; total_sectors as usize * SECTOR];
    // Protective MBR
    d[446 + 4] = 0xEE;
    d[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    d[446 + 12..446 + 16].copy_from_slice(&((total_sectors - 1) as u32).to_le_bytes());
    d[510] = 0x55;
    d[511] = 0xAA;
    // Partition entries at LBA 2
    let parse_guid = |s: &str| -> [u8; 16] {
        let hex: Vec<u8> = s.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
        let byte = |i: usize| -> u8 {
            let v = |c: u8| if c.is_ascii_digit() { c - b'0' } else { (c | 0x20) - b'a' + 10 };
            v(hex[i * 2]) << 4 | v(hex[i * 2 + 1])
        };
        let mut g = [0u8; 16];
        for i in 0..16 {
            g[i] = byte(i);
        }
        g[0..4].reverse();
        g[4..6].reverse();
        g[6..8].reverse();
        g
    };
    for (i, (type_guid, name, first, last)) in parts.iter().enumerate() {
        let o = 2 * SECTOR + i * 128;
        d[o..o + 16].copy_from_slice(&parse_guid(type_guid));
        d[o + 16] = i as u8 + 1; // unique GUID (not important here)
        d[o + 32..o + 40].copy_from_slice(&first.to_le_bytes());
        d[o + 40..o + 48].copy_from_slice(&last.to_le_bytes());
        for (k, u) in name.encode_utf16().take(36).enumerate() {
            d[o + 56 + k * 2..o + 58 + k * 2].copy_from_slice(&u.to_le_bytes());
        }
    }
    let entries_crc = crc32(&d[2 * SECTOR..2 * SECTOR + 128 * 128]);
    let h = SECTOR;
    d[h..h + 8].copy_from_slice(b"EFI PART");
    d[h + 8..h + 12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    d[h + 12..h + 16].copy_from_slice(&92u32.to_le_bytes());
    d[h + 24..h + 32].copy_from_slice(&1u64.to_le_bytes());
    d[h + 32..h + 40].copy_from_slice(&(total_sectors - 1).to_le_bytes());
    d[h + 40..h + 48].copy_from_slice(&34u64.to_le_bytes());
    d[h + 48..h + 56].copy_from_slice(&(total_sectors - 34).to_le_bytes());
    d[h + 72..h + 80].copy_from_slice(&2u64.to_le_bytes());
    d[h + 80..h + 84].copy_from_slice(&128u32.to_le_bytes());
    d[h + 84..h + 88].copy_from_slice(&128u32.to_le_bytes());
    d[h + 88..h + 92].copy_from_slice(&entries_crc.to_le_bytes());
    let hcrc = crc32(&d[h..h + 92]);
    d[h + 16..h + 20].copy_from_slice(&hcrc.to_le_bytes());
    d
}
