//! rustos-fs — rustfs filesystem library (std) + `rustos-mkfs` CLI.
//!
//! The on-disk format is documented in [`reader`]. The reader module is
//! core-only and can be copied into a `no_std` kernel; this library adds
//! the mutable operations (create / write / mkdir) on top of it.
//!
//! With the `no_std` feature the std-only parts are gated off and the
//! library builds for a `no_std` target (core + alloc): `Filesystem`
//! itself — create / write / mkdir / read / list — is alloc-only and
//! works in the kernel (Batch 14), while `load_from_file`,
//! `save_to_file`, and the `std::error::Error` impl stay host-only.

#![cfg_attr(feature = "no_std", no_std)]

#[cfg(feature = "no_std")]
extern crate alloc;

#[cfg(feature = "no_std")]
use alloc::{
    string::{String, ToString},
    vec,
    vec::Vec,
};
#[cfg(not(feature = "no_std"))]
use std::{fs, io};
#[cfg(not(feature = "no_std"))]
use std::path::Path;

pub mod reader;

pub use reader::{
    DirEntry, FsError, Inode, Superblock, BLOCK_SIZE, FILE_TYPE_DIR, FILE_TYPE_FILE,
    MAX_FILE_SIZE, MAX_NAME_LEN,
};

use reader::{
    block_range, find_inode as reader_find_inode, read_inode, FILE_TYPE_FREE,
    INODE_SIZE, MAX_DIRECT_BLOCKS,
};

#[cfg(not(feature = "no_std"))]
impl From<io::Error> for FsError {
    fn from(_: io::Error) -> Self { FsError::Io }
}

#[cfg(not(feature = "no_std"))]
impl std::error::Error for FsError {}

/// One directory listing entry (owned, std side).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    pub inode: u32,
    pub file_type: u8,
    pub size: u64,
}

pub struct Filesystem {
    image: Vec<u8>,
    /// Blocks changed since the last [`Filesystem::take_dirty_blocks`]
    /// (Batch 15): every mutation marks the blocks it touched, so
    /// the kernel can flush only those blocks to disk instead of
    /// rewriting the whole partition on every `write` syscall.
    /// May hold duplicates; `take_dirty_blocks` dedupes + sorts.
    /// Build-time images ignore it (`into_image` takes everything);
    /// [`Filesystem::open`] starts it empty — a fresh mount has
    /// nothing to flush.
    dirty: Vec<u32>,
}

fn split_path(path: &str) -> Result<Vec<String>, FsError> {
    if !path.starts_with('/') { return Err(FsError::InvalidPath); }
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." { continue; }
        if part == ".." { return Err(FsError::InvalidPath); }
        if part.len() > MAX_NAME_LEN { return Err(FsError::NameTooLong); }
        parts.push(part.to_string());
    }
    Ok(parts)
}

impl Filesystem {
    /// Create a fresh empty filesystem image of `size_bytes` (rounded up
    /// to a whole number of blocks; minimum 64 KiB).
    pub fn create(size_bytes: usize) -> Result<Self, FsError> {
        let size_bytes = size_bytes.max(64 * 1024);
        let total_blocks = (size_bytes / BLOCK_SIZE) as u32;
        if total_blocks < 16 { return Err(FsError::ImageTooSmall); }
        let inode_count = (total_blocks / 32).max(16);
        let bitmap_blocks = ((total_blocks as usize + 7) / 8).div_ceil(BLOCK_SIZE) as u32;
        let inode_table_blocks = ((inode_count as usize * INODE_SIZE).div_ceil(BLOCK_SIZE)) as u32;
        let sb = Superblock {
            block_size: BLOCK_SIZE as u32,
            total_blocks,
            inode_count,
            bitmap_start: 1,
            bitmap_blocks,
            inode_table_start: 1 + bitmap_blocks,
            inode_table_blocks,
            data_start: 1 + bitmap_blocks + inode_table_blocks,
            root_inode: 0,
        };
        let mut image = vec![0u8; total_blocks as usize * BLOCK_SIZE];
        image[..BLOCK_SIZE].copy_from_slice(&sb.to_bytes());
        let mut fs = Self { image, dirty: Vec::new() };
        // Mark metadata blocks used in the bitmap.
        for b in 0..sb.data_start {
            fs.set_bitmap(b, true);
        }
        // Root directory: inode 0, one data block.
        let root_block = fs.alloc_block()?;
        let mut root = Inode::empty(0);
        root.file_type = FILE_TYPE_DIR;
        root.block_count = 1;
        root.direct[0] = root_block;
        fs.write_inode(&root);
        Ok(fs)
    }

    pub fn create_mb(size_mb: usize) -> Result<Self, FsError> {
        Self::create(size_mb * 1024 * 1024)
    }

    pub fn open(image: Vec<u8>) -> Result<Self, FsError> {
        Superblock::parse(&image)?;
        // A fresh mount has nothing to flush: whatever the image
        // holds is already on disk.
        Ok(Self { image, dirty: Vec::new() })
    }

    /// Host-only (needs `std::fs`): load an image from a file.
    #[cfg(not(feature = "no_std"))]
    pub fn load_from_file(path: &Path) -> Result<Self, FsError> {
        Self::open(fs::read(path)?)
    }

    /// Host-only (needs `std::fs`): write the image to a file.
    #[cfg(not(feature = "no_std"))]
    pub fn save_to_file(&self, path: &Path) -> Result<(), FsError> {
        fs::write(path, &self.image)?;
        Ok(())
    }

    pub fn image(&self) -> &[u8] { &self.image }
    pub fn into_image(self) -> Vec<u8> { self.image }

    /// Record that `block` changed. Called by every mutation
    /// helper below; callers of `write_file` / `mkdir` never mark
    /// blocks themselves.
    fn mark_dirty(&mut self, block: u32) {
        self.dirty.push(block);
    }

    /// Blocks changed since the last call, sorted and deduped,
    /// and the dirty set is cleared: the caller has flushed them
    /// (or is about to — only clear after a successful flush).
    /// The kernel's disk flush drives this after each mutation.
    pub fn take_dirty_blocks(&mut self) -> Vec<u32> {
        let mut dirty = core::mem::take(&mut self.dirty);
        dirty.sort_unstable();
        dirty.dedup();
        dirty
    }

    /// Blocks currently dirty (peek, does not clear).
    pub fn dirty_blocks(&self) -> &[u32] {
        &self.dirty
    }

    pub fn superblock(&self) -> Result<Superblock, FsError> {
        Superblock::parse(&self.image)
    }

    // -- bitmap ------------------------------------------------------------
    fn bitmap_bit(&self, block: u32) -> bool {
        let sb = self.superblock().expect("valid sb");
        let off = sb.bitmap_start as usize * BLOCK_SIZE + block as usize / 8;
        (self.image[off] >> (block % 8)) & 1 == 1
    }
    fn set_bitmap(&mut self, block: u32, used: bool) {
        let sb = self.superblock().expect("valid sb");
        let off = sb.bitmap_start as usize * BLOCK_SIZE + block as usize / 8;
        if used { self.image[off] |= 1 << (block % 8); } else { self.image[off] &= !(1 << (block % 8)); }
        // The bitmap byte for `block` lives in this bitmap block.
        self.mark_dirty(sb.bitmap_start + (block as usize / 8 / BLOCK_SIZE) as u32);
    }
    fn alloc_block(&mut self) -> Result<u32, FsError> {
        let sb = self.superblock()?;
        for b in sb.data_start..sb.total_blocks {
            if !self.bitmap_bit(b) {
                self.set_bitmap(b, true);
                return Ok(b);
            }
        }
        Err(FsError::NoSpace)
    }
    fn free_block(&mut self, block: u32) { self.set_bitmap(block, false); }

    // -- inodes ------------------------------------------------------------
    fn alloc_inode(&mut self, file_type: u8) -> Result<u32, FsError> {
        let sb = self.superblock()?;
        for id in 0..sb.inode_count {
            let inode = read_inode(&self.image, &sb, id)?;
            if inode.file_type == FILE_TYPE_FREE {
                let mut inode = Inode::empty(id);
                inode.file_type = file_type;
                self.write_inode(&inode);
                return Ok(id);
            }
        }
        Err(FsError::NoSpace)
    }
    fn write_inode(&mut self, inode: &Inode) {
        let sb = self.superblock().expect("valid sb");
        let off = sb.inode_table_start as usize * BLOCK_SIZE + inode.id as usize * INODE_SIZE;
        let bytes = inode.to_bytes();
        self.image[off..off + INODE_SIZE].copy_from_slice(&bytes);
        self.mark_dirty(sb.inode_table_start + (inode.id as usize * INODE_SIZE / BLOCK_SIZE) as u32);
    }
    fn read_inode(&self, id: u32) -> Result<Inode, FsError> {
        let sb = self.superblock()?;
        read_inode(&self.image, &sb, id)
    }

    fn add_dir_entry(&mut self, dir_id: u32, name: &str, inode_id: u32, file_type: u8) -> Result<(), FsError> {
        let dir = self.read_inode(dir_id)?;
        if dir.file_type != FILE_TYPE_DIR { return Err(FsError::NotADirectory); }
        if dir.block_count == 0 { return Err(FsError::NotFound); }
        let block_no = dir.direct[0];
        // Clone the block, edit, write back (avoids borrow conflicts).
        let mut block = block_range(&self.image, block_no)?.to_vec();
        for i in 0..reader::ENTRIES_PER_DIR_BLOCK {
            let off = i * reader::DIR_ENTRY_SIZE;
            let e = DirEntry::parse(&block[off..off + reader::DIR_ENTRY_SIZE]);
            if e.is_empty() {
                let mut name_bytes = [0u8; MAX_NAME_LEN];
                name_bytes[..name.len()].copy_from_slice(name.as_bytes());
                let entry = DirEntry { inode: inode_id, file_type, name: name_bytes, name_len: name.len() as u8 };
                let bytes = entry.to_bytes();
                block[off..off + reader::DIR_ENTRY_SIZE].copy_from_slice(&bytes);
                let start = block_no as usize * BLOCK_SIZE;
                self.image[start..start + BLOCK_SIZE].copy_from_slice(&block);
                self.mark_dirty(block_no);
                return Ok(());
            }
        }
        Err(FsError::NoSpace) // directory full (64 entries)
    }

    /// Resolve a path, creating missing parent directories as needed.
    /// Returns (parent_inode_id, file_name) for a non-root path.
    fn resolve_parent(&mut self, path: &str) -> Result<(u32, String), FsError> {
        let parts = split_path(path)?;
        if parts.is_empty() { return Err(FsError::InvalidPath); }
        let name = parts[parts.len() - 1].clone();
        let mut cur = self.superblock()?.root_inode;
        for part in &parts[..parts.len() - 1] {
            let sb = self.superblock()?;
            match reader::lookup_in_dir(&self.image, &sb, cur, part) {
                Ok(id) => {
                    let inode = self.read_inode(id)?;
                    if inode.file_type != FILE_TYPE_DIR { return Err(FsError::NotADirectory); }
                    cur = id;
                }
                Err(FsError::NotFound) => {
                    // Create the missing intermediate directory.
                    let new_id = self.alloc_inode(FILE_TYPE_DIR)?;
                    let block = self.alloc_block()?;
                    // Zero the fresh dir block: a reused block
                    // still holds its previous file's bytes, and
                    // an un-zeroed dir block would list ghost
                    // entries (Batch 15 — found by the dirty
                    // tracking test: mkdir never wrote the block,
                    // so it was never marked dirty either).
                    let bstart = block as usize * BLOCK_SIZE;
                    for b in &mut self.image[bstart..bstart + BLOCK_SIZE] {
                        *b = 0;
                    }
                    self.mark_dirty(block);
                    let mut inode = Inode::empty(new_id);
                    inode.file_type = FILE_TYPE_DIR;
                    inode.block_count = 1;
                    inode.direct[0] = block;
                    self.write_inode(&inode);
                    self.add_dir_entry(cur, part, new_id, FILE_TYPE_DIR)?;
                    cur = new_id;
                }
                Err(e) => return Err(e),
            }
        }
        Ok((cur, name))
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        let (parent, name) = self.resolve_parent(path)?;
        let sb = self.superblock()?;
        if reader::lookup_in_dir(&self.image, &sb, parent, &name).is_ok() {
            return Err(FsError::AlreadyExists);
        }
        let new_id = self.alloc_inode(FILE_TYPE_DIR)?;
        let block = self.alloc_block()?;
        // Zero the fresh dir block (see resolve_parent: a reused
        // block holds stale bytes that would list as ghost
        // entries, and the block must be marked dirty so the
        // kernel flushes the zeros to disk).
        let bstart = block as usize * BLOCK_SIZE;
        for b in &mut self.image[bstart..bstart + BLOCK_SIZE] {
            *b = 0;
        }
        self.mark_dirty(block);
        let mut inode = Inode::empty(new_id);
        inode.file_type = FILE_TYPE_DIR;
        inode.block_count = 1;
        inode.direct[0] = block;
        self.write_inode(&inode);
        self.add_dir_entry(parent, &name, new_id, FILE_TYPE_DIR)
    }

    /// Create an empty file at `path` (missing parents are
    /// created, like `write_file`'s `resolve_parent`), returning
    /// its inode id. An existing file is `AlreadyExists`; an
    /// existing directory is `IsADirectory`. The kernel's
    /// `open(O_CREAT)` drives this (Batch 15).
    pub fn create_file(&mut self, path: &str) -> Result<u32, FsError> {
        let (parent, name) = self.resolve_parent(path)?;
        let sb = self.superblock()?;
        match reader::lookup_in_dir(&self.image, &sb, parent, &name) {
            Ok(id) => {
                let inode = self.read_inode(id)?;
                if inode.file_type == FILE_TYPE_DIR {
                    return Err(FsError::IsADirectory);
                }
                Err(FsError::AlreadyExists)
            }
            Err(FsError::NotFound) => {
                let id = self.alloc_inode(FILE_TYPE_FILE)?;
                self.add_dir_entry(parent, &name, id, FILE_TYPE_FILE)?;
                Ok(id)
            }
            Err(e) => Err(e),
        }
    }

    /// Read a whole file by inode id (the kernel's fd table holds
    /// inode numbers, not paths — see
    /// `reader::list_dir_inode_into`). The kernel's `write`
    /// syscall reads the current contents through this, splices
    /// the new bytes in, and writes back with
    /// [`Filesystem::write_file_inode`].
    pub fn read_file_inode(&self, id: u32) -> Result<Vec<u8>, FsError> {
        let inode = self.read_inode(id)?;
        if inode.file_type != FILE_TYPE_FILE {
            return Err(FsError::IsADirectory);
        }
        let mut out = vec![0u8; inode.size as usize];
        let mut copied = 0usize;
        for i in 0..inode.block_count as usize {
            let block = block_range(&self.image, inode.direct[i])?;
            let take = (inode.size as usize - copied).min(BLOCK_SIZE);
            out[copied..copied + take].copy_from_slice(&block[..take]);
            copied += take;
        }
        out.truncate(copied);
        Ok(out)
    }

    /// Replace a file's contents by inode id: free its old
    /// blocks, allocate fresh ones, write `data`, update the
    /// inode. `write_file` resolves the path, then calls this;
    /// the kernel's `write` syscall drives this directly from
    /// the fd's inode (Batch 15).
    pub fn write_file_inode(&mut self, id: u32, data: &[u8]) -> Result<(), FsError> {
        if data.len() > MAX_FILE_SIZE {
            return Err(FsError::FileTooLarge);
        }
        let old = self.read_inode(id)?;
        if old.file_type != FILE_TYPE_FILE {
            return Err(FsError::IsADirectory);
        }
        // Truncate: free old blocks (their bitmap bits are
        // cleared, which marks the bitmap block dirty).
        for i in 0..old.block_count as usize {
            self.free_block(old.direct[i]);
        }
        let block_count = data.len().div_ceil(BLOCK_SIZE);
        let mut direct = [0u32; MAX_DIRECT_BLOCKS];
        for i in 0..block_count {
            let block = self.alloc_block()?;
            direct[i] = block;
            let start = i * BLOCK_SIZE;
            let end = (start + BLOCK_SIZE).min(data.len());
            let bstart = block as usize * BLOCK_SIZE;
            // Zero the block first, then copy the slice.
            for b in &mut self.image[bstart..bstart + BLOCK_SIZE] {
                *b = 0;
            }
            self.image[bstart..bstart + (end - start)].copy_from_slice(&data[start..end]);
            self.mark_dirty(block);
        }
        let mut inode = Inode::empty(id);
        inode.file_type = FILE_TYPE_FILE;
        inode.size = data.len() as u64;
        inode.block_count = block_count as u32;
        inode.direct = direct;
        self.write_inode(&inode);
        Ok(())
    }

    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), FsError> {
        if data.len() > MAX_FILE_SIZE { return Err(FsError::FileTooLarge); }
        let (parent, name) = self.resolve_parent(path)?;
        let sb = self.superblock()?;
        let inode_id = match reader::lookup_in_dir(&self.image, &sb, parent, &name) {
            // An existing file's type is checked by
            // write_file_inode (a directory is -EISDIR there).
            Ok(id) => id,
            Err(FsError::NotFound) => {
                let id = self.alloc_inode(FILE_TYPE_FILE)?;
                self.add_dir_entry(parent, &name, id, FILE_TYPE_FILE)?;
                id
            }
            Err(e) => return Err(e),
        };
        self.write_file_inode(inode_id, data)
    }

    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, FsError> {
        let sb = self.superblock()?;
        let id = reader_find_inode(&self.image, &sb, path)?;
        let inode = read_inode(&self.image, &sb, id)?;
        if inode.file_type != FILE_TYPE_FILE { return Err(FsError::IsADirectory); }
        let mut out = vec![0u8; inode.size as usize];
        let n = reader::read_file_into(&self.image, path, &mut out)?;
        out.truncate(n);
        Ok(out)
    }

    pub fn list_dir(&self, path: &str) -> Result<Vec<DirEntryInfo>, FsError> {
        let mut entries = [DirEntry { inode: 0, file_type: 0, name: [0; MAX_NAME_LEN], name_len: 0 }; reader::ENTRIES_PER_DIR_BLOCK];
        let n = reader::list_dir_into(&self.image, path, &mut entries)?;
        let mut out = Vec::new();
        for e in &entries[..n] {
            let inode = self.read_inode(e.inode)?;
            out.push(DirEntryInfo {
                name: e.name_str().to_string(),
                inode: e.inode,
                file_type: e.file_type,
                size: inode.size,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reader::{list_dir_into, read_file_into, DirEntry as RDirEntry};

    #[test]
    fn create_has_valid_superblock() {
        let fs = Filesystem::create(1024 * 1024).unwrap();
        let sb = fs.superblock().unwrap();
        assert_eq!(sb.block_size, BLOCK_SIZE as u32);
        assert_eq!(sb.total_blocks, 256);
        assert_eq!(sb.root_inode, 0);
        assert_eq!(&fs.image()[0..7], b"RUSTFS1");
        // Bad magic is rejected.
        let mut bad = fs.image().to_vec();
        bad[0] = b'X';
        assert!(matches!(Filesystem::open(bad), Err(FsError::InvalidMagic)));
    }

    #[test]
    fn roundtrip_create_add_read() {
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        fs.write_file("/hello.txt", b"hello, rustfs").unwrap();
        assert_eq!(fs.read_file("/hello.txt").unwrap(), b"hello, rustfs");
        let names: Vec<String> = fs.list_dir("/").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["hello.txt"]);
    }

    #[test]
    fn nested_dirs_and_overwrite() {
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        fs.write_file("/a/b/c.txt", b"deep").unwrap();
        assert_eq!(fs.read_file("/a/b/c.txt").unwrap(), b"deep");
        assert_eq!(fs.list_dir("/a").unwrap()[0].name, "b");
        fs.write_file("/a/b/c.txt", b"newer").unwrap();
        assert_eq!(fs.read_file("/a/b/c.txt").unwrap(), b"newer");
        fs.mkdir("/docs").unwrap();
        assert_eq!(fs.mkdir("/docs"), Err(FsError::AlreadyExists));
        assert_eq!(fs.list_dir("/docs").unwrap().len(), 0);
    }

    #[test]
    fn empty_file_and_binary_data() {
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        fs.write_file("/empty", b"").unwrap();
        assert_eq!(fs.read_file("/empty").unwrap(), b"");
        let data: Vec<u8> = (0..=255u8).cycle().take(9000).collect();
        fs.write_file("/bin.dat", &data).unwrap();
        assert_eq!(fs.read_file("/bin.dat").unwrap(), data);
    }

    #[test]
    fn errors_for_missing_and_wrong_types() {
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        assert_eq!(fs.read_file("/nope.txt"), Err(FsError::NotFound));
        assert_eq!(fs.list_dir("/nope"), Err(FsError::NotFound));
        fs.mkdir("/dir").unwrap();
        assert_eq!(fs.read_file("/dir"), Err(FsError::IsADirectory));
        assert_eq!(fs.write_file("/dir", b"x"), Err(FsError::IsADirectory));
        assert_eq!(fs.write_file("relative.txt", b"x"), Err(FsError::InvalidPath));
        assert_eq!(fs.write_file("/a/../b.txt", b"x"), Err(FsError::InvalidPath));
    }

    #[test]
    fn limits_are_enforced() {
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        let big = vec![0u8; MAX_FILE_SIZE + 1];
        assert_eq!(fs.write_file("/big", &big), Err(FsError::FileTooLarge));
        let long = format!("/{}.txt", "a".repeat(60));
        assert_eq!(fs.write_file(&long, b"x"), Err(FsError::NameTooLong));
    }

    #[test]
    fn core_only_reader_roundtrip() {
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        fs.write_file("/readme.txt", b"reader works").unwrap();
        let image = fs.image();
        // No std/alloc in reader: caller-supplied buffers only.
        let mut out = [0u8; 64];
        let n = read_file_into(image, "/readme.txt", &mut out).unwrap();
        assert_eq!(&out[..n], b"reader works");
        assert_eq!(reader::file_size(image, "/readme.txt").unwrap(), 12);
        let mut entries = [RDirEntry { inode: 0, file_type: 0, name: [0; MAX_NAME_LEN], name_len: 0 }; 64];
        let n = list_dir_into(image, "/", &mut entries).unwrap();
        assert_eq!(n, 1);
        assert_eq!(entries[0].name_str(), "readme.txt");
        // Too-small buffer is an error, not a silent truncation.
        let mut small = [0u8; 4];
        assert_eq!(read_file_into(image, "/readme.txt", &mut small), Err(FsError::BufferTooSmall));
    }

    #[test]
    fn list_dir_by_inode_matches_list_dir_by_path() {
        // Batch 14: the kernel's fd table holds inode numbers, not
        // paths, so directory reads list by inode — the by-inode
        // list must agree with the by-path list, including nested
        // directories.
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        fs.write_file("/a.txt", b"a").unwrap();
        fs.write_file("/etc/motd", b"m").unwrap();
        fs.write_file("/etc/hostname", b"h").unwrap();
        let image = fs.image();
        let sb = reader::Superblock::parse(image).unwrap();
        let mut entries = [RDirEntry { inode: 0, file_type: 0, name: [0; MAX_NAME_LEN], name_len: 0 }; 64];
        // Root inode 0: a.txt + etc.
        let n = reader::list_dir_inode_into(image, &sb, 0, &mut entries).unwrap();
        assert_eq!(n, 2);
        assert_eq!(entries[0].name_str(), "a.txt");
        assert_eq!(entries[1].name_str(), "etc");
        // /etc is inode 2 (root 0, a.txt 1, etc 2).
        let n = reader::list_dir_inode_into(image, &sb, 2, &mut entries).unwrap();
        assert_eq!(n, 2);
        assert_eq!(entries[0].name_str(), "motd");
        assert_eq!(entries[1].name_str(), "hostname");
        // A file inode is NotADirectory, not a listing.
        assert_eq!(
            reader::list_dir_inode_into(image, &sb, 1, &mut entries),
            Err(FsError::NotADirectory)
        );
    }

    #[test]
    fn inode_read_write_and_create_file() {
        // Batch 15: the kernel's `write` syscall works from the
        // fd's inode, not the path — read/write/create by inode
        // must agree with the path-based calls.
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        fs.write_file("/a.txt", b"first").unwrap();
        // /a.txt is inode 1 (root 0, a.txt 1).
        assert_eq!(fs.read_file_inode(1).unwrap(), b"first");
        fs.write_file_inode(1, b"second version").unwrap();
        assert_eq!(fs.read_file("/a.txt").unwrap(), b"second version");
        assert_eq!(fs.read_file_inode(1).unwrap(), b"second version");
        // Truncate to empty through the inode.
        fs.write_file_inode(1, b"").unwrap();
        assert_eq!(fs.read_file("/a.txt").unwrap(), b"");
        // create_file: a new empty file, then write through it.
        let id = fs.create_file("/b.txt").unwrap();
        assert_eq!(fs.read_file_inode(id).unwrap(), b"");
        fs.write_file_inode(id, b"bee").unwrap();
        assert_eq!(fs.read_file("/b.txt").unwrap(), b"bee");
        // create_file on an existing file / directory errors.
        assert_eq!(fs.create_file("/b.txt"), Err(FsError::AlreadyExists));
        fs.mkdir("/dir").unwrap();
        assert_eq!(fs.create_file("/dir"), Err(FsError::IsADirectory));
        // Inode ops on a directory / unknown inode error.
        assert_eq!(fs.read_file_inode(0), Err(FsError::IsADirectory));
        assert_eq!(fs.write_file_inode(0, b"x"), Err(FsError::IsADirectory));
        assert_eq!(fs.read_file_inode(999), Err(FsError::NotFound));
        // Missing parents are created by create_file, like write.
        let id = fs.create_file("/x/y/z.txt").unwrap();
        fs.write_file_inode(id, b"deep").unwrap();
        assert_eq!(fs.read_file("/x/y/z.txt").unwrap(), b"deep");
    }

    #[test]
    fn dirty_tracking_covers_every_mutation_site() {
        // Batch 15: the kernel flushes only dirty blocks to disk,
        // so the dirty set must be exactly the blocks a mutation
        // touched — bitmap, inode table, directory data, file data.
        // A 1 MiB image: block 0 superblock, block 1 bitmap,
        // block 2 inode table, block 3+ data (root dir block is
        // the first data block allocated).
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        // open() starts clean; create() dirtied the metadata, so
        // re-open the built image to reset the set.
        let image = fs.into_image();
        let mut fs = Filesystem::open(image).unwrap();
        assert!(fs.take_dirty_blocks().is_empty());
        // One small file: bitmap block (1), inode table block
        // (2), root dir data block (3), file data block (4).
        fs.write_file("/a.txt", b"a").unwrap();
        assert_eq!(fs.take_dirty_blocks(), vec![1, 2, 3, 4]);
        // Nothing dirty after the take.
        assert!(fs.take_dirty_blocks().is_empty());
        // Overwriting the same file frees block 4 and allocates a
        // fresh data block — the lowest free block, which is 4
        // again: bitmap + inode table + data. The root dir block
        // is untouched (the entry is reused).
        fs.write_file("/a.txt", b"b").unwrap();
        assert_eq!(fs.take_dirty_blocks(), vec![1, 2, 4]);
        // mkdir touches bitmap + inode table + the parent's dir
        // block (root, 3) + the new dir's data block (5: blocks
        // 3 and 4 are the root dir and a.txt).
        fs.mkdir("/dir").unwrap();
        assert_eq!(fs.take_dirty_blocks(), vec![1, 2, 3, 5]);
        // A nested write in the existing /dir: bitmap, inode
        // table, /dir's data block (5), file data (6).
        fs.write_file("/dir/f.txt", b"f").unwrap();
        assert_eq!(fs.take_dirty_blocks(), vec![1, 2, 5, 6]);
        // take_dirty_blocks dedupes + sorts: a multi-block file
        // (3 blocks of data) reports each block once, in order.
        let big = vec![b'x'; 9000];
        fs.write_file("/big.bin", &big).unwrap();
        let dirty = fs.take_dirty_blocks();
        assert_eq!(dirty, vec![1, 2, 3, 7, 8, 9]);
        // The flushed image reads back whole through a fresh open.
        let image = fs.into_image();
        let fs2 = Filesystem::open(image).unwrap();
        assert_eq!(fs2.read_file("/big.bin").unwrap(), big);
    }

    #[test]
    fn mkdir_reusing_a_freed_block_lists_empty() {
        // Batch 15 regression: a directory created in a block
        // freed by shrinking a file must not list the old file's
        // bytes as ghost entries — the fresh dir block is zeroed.
        let mut fs = Filesystem::create(1024 * 1024).unwrap();
        let big = vec![b'x'; 9000];
        fs.write_file("/big.bin", &big).unwrap();
        // Shrink to one block: blocks 5 and 6 are freed (block 4
        // is reallocated for the small file).
        fs.write_file("/big.bin", b"s").unwrap();
        // mkdir takes the lowest free data block (5).
        fs.mkdir("/dir").unwrap();
        assert_eq!(fs.list_dir("/dir").unwrap().len(), 0);
        // And a nested write through the reused block works.
        fs.write_file("/dir/f.txt", b"f").unwrap();
        assert_eq!(fs.read_file("/dir/f.txt").unwrap(), b"f");
        let names: Vec<String> =
            fs.list_dir("/dir").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["f.txt"]);
    }
}
