//! In-memory filesystem used for `/` until GH.OS.T boots from an installed disk.

use super::{DirEntry, FileSystem, FsError, FsResult, file_name, normalize, parent};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

struct Node {
    is_dir: bool,
    data: Vec<u8>,
    modified: u64,
}

pub struct RamFs {
    nodes: BTreeMap<String, Node>,
}

fn now() -> u64 {
    crate::drivers::rtc::epoch_now().max(0) as u64
}

impl RamFs {
    pub fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert("/".into(), Node { is_dir: true, data: Vec::new(), modified: 0 });
        RamFs { nodes }
    }

    fn children<'a>(&'a self, dir: &'a str) -> impl Iterator<Item = (&'a String, &'a Node)> + 'a {
        let prefix = if dir == "/" { String::from("/") } else { alloc::format!("{dir}/") };
        self.nodes
            .range(prefix.clone()..)
            .take_while(move |(k, _)| k.starts_with(&prefix))
            .filter(move |(k, _)| *k != dir && !k[if dir == "/" { 1 } else { dir.len() + 1 }..].contains('/'))
    }

    fn entry(path: &str, n: &Node) -> DirEntry {
        DirEntry { name: file_name(path).into(), is_dir: n.is_dir, size: n.data.len() as u64, modified: n.modified }
    }

    fn check_parent(&self, p: &str) -> FsResult<()> {
        match self.nodes.get(&parent(p)) {
            Some(n) if n.is_dir => Ok(()),
            Some(_) => Err(FsError::NotADirectory),
            None => Err(FsError::NotFound),
        }
    }
}

impl FileSystem for RamFs {
    fn fs_type(&self) -> &str {
        "ramfs"
    }
    fn read_only(&self) -> bool {
        false
    }
    fn list(&self, path: &str) -> FsResult<Vec<DirEntry>> {
        let p = normalize(path);
        match self.nodes.get(&p) {
            None => return Err(FsError::NotFound),
            Some(n) if !n.is_dir => return Err(FsError::NotADirectory),
            _ => {}
        }
        Ok(self.children(&p).map(|(k, n)| Self::entry(k, n)).collect())
    }
    fn stat(&self, path: &str) -> FsResult<DirEntry> {
        let p = normalize(path);
        self.nodes.get(&p).map(|n| Self::entry(&p, n)).ok_or(FsError::NotFound)
    }
    fn read(&self, path: &str) -> FsResult<Vec<u8>> {
        match self.nodes.get(&normalize(path)) {
            None => Err(FsError::NotFound),
            Some(n) if n.is_dir => Err(FsError::IsADirectory),
            Some(n) => Ok(n.data.clone()),
        }
    }
    fn read_head(&self, path: &str, max: usize) -> FsResult<Vec<u8>> {
        match self.nodes.get(&normalize(path)) {
            None => Err(FsError::NotFound),
            Some(n) if n.is_dir => Err(FsError::IsADirectory),
            Some(n) => Ok(n.data[..n.data.len().min(max)].to_vec()),
        }
    }
    fn write(&mut self, path: &str, data: &[u8]) -> FsResult<()> {
        let p = normalize(path);
        self.check_parent(&p)?;
        if let Some(n) = self.nodes.get(&p) {
            if n.is_dir {
                return Err(FsError::IsADirectory);
            }
        }
        self.nodes.insert(p, Node { is_dir: false, data: data.to_vec(), modified: now() });
        Ok(())
    }
    fn mkdir(&mut self, path: &str) -> FsResult<()> {
        let p = normalize(path);
        if self.nodes.contains_key(&p) {
            return Err(FsError::Exists);
        }
        self.check_parent(&p)?;
        self.nodes.insert(p, Node { is_dir: true, data: Vec::new(), modified: now() });
        Ok(())
    }
    fn remove(&mut self, path: &str) -> FsResult<()> {
        let p = normalize(path);
        if p == "/" {
            return Err(FsError::Invalid);
        }
        let is_dir = self.nodes.get(&p).ok_or(FsError::NotFound)?.is_dir;
        if is_dir && self.children(&p).next().is_some() {
            return Err(FsError::NotEmpty);
        }
        self.nodes.remove(&p);
        Ok(())
    }
    fn rename(&mut self, from: &str, to: &str) -> FsResult<()> {
        let a = normalize(from);
        let b = normalize(to);
        if !self.nodes.contains_key(&a) {
            return Err(FsError::NotFound);
        }
        if self.nodes.contains_key(&b) {
            return Err(FsError::Exists);
        }
        if b.starts_with(&alloc::format!("{a}/")) {
            return Err(FsError::Invalid);
        }
        self.check_parent(&b)?;
        let prefix = alloc::format!("{a}/");
        let keys: Vec<String> =
            self.nodes.keys().filter(|k| **k == a || k.starts_with(&prefix)).cloned().collect();
        for k in keys {
            let node = self.nodes.remove(&k).unwrap();
            let nk = alloc::format!("{b}{}", &k[a.len()..]);
            self.nodes.insert(nk, node);
        }
        Ok(())
    }
}
