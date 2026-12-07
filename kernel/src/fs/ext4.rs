//! ext2 / ext3 / ext4 (read-only): extents, block maps, 64-bit descriptors, htree directories
//! (read linearly). Self-contained like `fat.rs` so the host tool can test it.

// Shared with the host tool (tools/ghostimg), which uses parts the kernel does not.
#![allow(dead_code)]

use super::fat::ByteIo;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub inode: u32,
}

pub struct Ext4<D: ByteIo> {
    dev: D,
    block: u64,
    inodes_per_group: u32,
    inode_size: u64,
    desc_size: u64,
    gdt_offset: u64,
    pub label: String,
    pub version: &'static str,
}

struct Inode {
    mode: u16,
    size: u64,
    mtime: u64,
    flags: u32,
    iblock: [u8; 60],
}

fn le16(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

const MAX_FILE: u64 = 1 << 31;

impl<D: ByteIo> Ext4<D> {
    pub fn open(mut dev: D) -> Result<Self, String> {
        let mut sb = [0u8; 1024];
        dev.read_at(1024, &mut sb)?;
        if le16(&sb, 56) != 0xEF53 {
            return Err("not an ext2/3/4 volume".into());
        }
        let block = 1024u64 << le32(&sb, 24);
        let rev = le32(&sb, 76);
        let inode_size = if rev >= 1 { le16(&sb, 88) as u64 } else { 128 };
        let incompat = le32(&sb, 96);
        let compat = le32(&sb, 92);
        let desc_size = if incompat & 0x80 != 0 { (le16(&sb, 254) as u64).max(32) } else { 32 };
        let first_data = le32(&sb, 20) as u64;
        let name_end = sb[120..136].iter().position(|&b| b == 0).unwrap_or(16);
        let version = if incompat & 0x40 != 0 || incompat & 0x80 != 0 || incompat & 0x200 != 0 {
            "ext4"
        } else if compat & 0x4 != 0 {
            "ext3"
        } else {
            "ext2"
        };
        Ok(Ext4 {
            dev,
            block,
            inodes_per_group: le32(&sb, 40),
            inode_size,
            desc_size,
            gdt_offset: (first_data + 1) * block,
            label: String::from_utf8_lossy(&sb[120..120 + name_end]).into_owned(),
            version,
        })
    }

    fn read_block(&mut self, b: u64, buf: &mut [u8]) -> Result<(), String> {
        self.dev.read_at(b * self.block, buf)
    }

    fn inode(&mut self, ino: u32) -> Result<Inode, String> {
        if ino == 0 {
            return Err("bad inode".into());
        }
        let group = (ino - 1) / self.inodes_per_group;
        let index = (ino - 1) % self.inodes_per_group;
        let mut d = vec![0u8; self.desc_size as usize];
        self.dev.read_at(self.gdt_offset + group as u64 * self.desc_size, &mut d)?;
        let mut table = le32(&d, 8) as u64;
        if self.desc_size >= 64 {
            table |= (le32(&d, 0x28) as u64) << 32;
        }
        let mut raw = vec![0u8; self.inode_size.max(128) as usize];
        self.dev.read_at(table * self.block + index as u64 * self.inode_size, &mut raw)?;
        let mut iblock = [0u8; 60];
        iblock.copy_from_slice(&raw[40..100]);
        Ok(Inode {
            mode: le16(&raw, 0),
            size: le32(&raw, 4) as u64 | (le32(&raw, 108) as u64) << 32,
            mtime: le32(&raw, 16) as u64,
            flags: le32(&raw, 32),
            iblock,
        })
    }

    /// Physical block for each logical block of the file (0 = hole / unwritten).
    fn block_map(&mut self, ino: &Inode) -> Result<Vec<u64>, String> {
        let nblocks = ino.size.div_ceil(self.block) as usize;
        let mut map = vec![0u64; nblocks];
        if ino.flags & 0x80000 != 0 {
            self.walk_extents(&ino.iblock, &mut map, 0)?;
        } else {
            let mut pos = 0usize;
            for i in 0..12 {
                if pos < nblocks {
                    map[pos] = le32(&ino.iblock, i * 4) as u64;
                }
                pos += 1;
            }
            for (k, depth) in [(12, 1), (13, 2), (14, 3)] {
                if pos >= nblocks {
                    break;
                }
                let b = le32(&ino.iblock, k * 4) as u64;
                self.walk_indirect(b, depth, &mut map, &mut pos)?;
            }
        }
        Ok(map)
    }

    fn walk_indirect(&mut self, b: u64, depth: u32, map: &mut [u64], pos: &mut usize) -> Result<(), String> {
        let per = (self.block / 4) as usize;
        if b == 0 {
            *pos += per.pow(depth);
            return Ok(());
        }
        let mut buf = vec![0u8; self.block as usize];
        self.read_block(b, &mut buf)?;
        for i in 0..per {
            if *pos >= map.len() {
                return Ok(());
            }
            let child = le32(&buf, i * 4) as u64;
            if depth == 1 {
                map[*pos] = child;
                *pos += 1;
            } else {
                self.walk_indirect(child, depth - 1, map, pos)?;
            }
        }
        Ok(())
    }

    fn walk_extents(&mut self, node: &[u8], map: &mut [u64], level: u32) -> Result<(), String> {
        if le16(node, 0) != 0xF30A || level > 8 {
            return Err("corrupt extent tree".into());
        }
        let entries = le16(node, 2) as usize;
        let depth = le16(node, 6);
        for i in 0..entries {
            let e = &node[12 + i * 12..24 + i * 12];
            if depth == 0 {
                let logical = le32(e, 0) as usize;
                let mut len = le16(e, 4) as usize;
                let unwritten = len > 32768;
                if unwritten {
                    len -= 32768;
                }
                let start = (le16(e, 6) as u64) << 32 | le32(e, 8) as u64;
                for k in 0..len {
                    if logical + k < map.len() {
                        map[logical + k] = if unwritten { 0 } else { start + k as u64 };
                    }
                }
            } else {
                let leaf = (le16(e, 8) as u64) << 32 | le32(e, 4) as u64;
                let mut buf = vec![0u8; self.block as usize];
                self.read_block(leaf, &mut buf)?;
                self.walk_extents(&buf, map, level + 1)?;
            }
        }
        Ok(())
    }

    fn data(&mut self, ino: &Inode) -> Result<Vec<u8>, String> {
        if ino.size > MAX_FILE {
            return Err("file too large to open in one piece yet".into());
        }
        if ino.flags & 0x1000_0000 != 0 || (ino.mode & 0xF000 == 0xA000 && ino.size < 60) {
            // inline data / fast symlink
            return Ok(ino.iblock[..ino.size.min(60) as usize].to_vec());
        }
        let map = self.block_map(ino)?;
        let mut out = vec![0u8; ino.size as usize];
        let bs = self.block as usize;
        let mut i = 0;
        while i < map.len() {
            if map[i] == 0 {
                i += 1;
                continue;
            }
            let mut run = 1;
            while i + run < map.len() && map[i + run] == map[i] + run as u64 && run < 256 {
                run += 1;
            }
            let start = i * bs;
            if start >= out.len() {
                break;
            }
            let end = ((i + run) * bs).min(out.len());
            let mut buf = vec![0u8; run * bs];
            self.read_block(map[i], &mut buf)?;
            out[start..end].copy_from_slice(&buf[..end - start]);
            i += run;
        }
        Ok(out)
    }

    fn dir_entries(&mut self, ino: u32) -> Result<Vec<(String, u32, bool)>, String> {
        let inode = self.inode(ino)?;
        if inode.mode & 0xF000 != 0x4000 {
            return Err("not a directory".into());
        }
        let data = self.data(&inode)?;
        let mut out = Vec::new();
        let bs = self.block as usize;
        for blk in data.chunks(bs) {
            let mut p = 0;
            while p + 8 <= blk.len() {
                let child = le32(blk, p);
                let rec = le16(blk, p + 4) as usize;
                let nlen = blk[p + 6] as usize;
                let ftype = blk[p + 7];
                if rec < 8 {
                    break;
                }
                if child != 0 && nlen > 0 && p + 8 + nlen <= blk.len() {
                    let name = String::from_utf8_lossy(&blk[p + 8..p + 8 + nlen]).into_owned();
                    if name != "." && name != ".." {
                        out.push((name, child, ftype == 2));
                    }
                }
                p += rec;
            }
        }
        Ok(out)
    }

    fn lookup(&mut self, path: &str) -> Result<u32, String> {
        let mut ino = 2;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let list = self.dir_entries(ino)?;
            ino = list.into_iter().find(|(n, _, _)| n == part).map(|(_, i, _)| i).ok_or_else(|| "not found".to_string())?;
        }
        Ok(ino)
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let dir = self.lookup(path)?;
        let mut out = Vec::new();
        for (name, ino, _) in self.dir_entries(dir)? {
            if let Ok(i) = self.inode(ino) {
                out.push(Entry { name, is_dir: i.mode & 0xF000 == 0x4000, size: i.size, mtime: i.mtime, inode: ino });
            }
        }
        Ok(out)
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        let ino = self.lookup(path)?;
        let i = self.inode(ino)?;
        let name = path.rsplit('/').next().unwrap_or("").to_string();
        Ok(Entry { name, is_dir: i.mode & 0xF000 == 0x4000, size: i.size, mtime: i.mtime, inode: ino })
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        let ino = self.lookup(path)?;
        let i = self.inode(ino)?;
        if i.mode & 0xF000 == 0x4000 {
            return Err("is a directory".into());
        }
        self.data(&i)
    }

    /// The first `max` bytes of a file (all of it if it is smaller).
    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let ino = self.lookup(path)?;
        let mut i = self.inode(ino)?;
        if i.mode & 0xF000 == 0x4000 {
            return Err("is a directory".into());
        }
        // symlinks keep their size: it decides how their target is stored
        if i.mode & 0xF000 != 0xA000 {
            i.size = i.size.min(max as u64);
        }
        self.data(&i)
    }
}
