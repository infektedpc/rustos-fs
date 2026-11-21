//! rustos-fs — rustfs filesystem library (std) + `rustos-mkfs` CLI.
//!
//! The on-disk format is documented in [`reader`]. The reader module is
//! core-only and can be copied into a `no_std` kernel; this library adds
//! the mutable operations (create / write / mkdir) on top of it.

pub mod reader;

pub use reader::{
    DirEntry, FsError, Inode, Superblock, BLOCK_SIZE, FILE_TYPE_DIR, FILE_TYPE_FILE,
    MAX_FILE_SIZE, MAX_NAME_LEN,
};

use reader::{
    block_range, find_inode as reader_find_inode, read_inode, FILE_TYPE_FREE,
    INODE_SIZE, MAX_DIRECT_BLOCKS,
};
use std::fs;
use std::io;
use std::path::Path;

impl From<io::Error> for FsError {
    fn from(_: io::Error) -> Self { FsError::Io }
}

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
        let mut fs = Self { image };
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
        Ok(Self { image })
    }

    pub fn load_from_file(path: &Path) -> Result<Self, FsError> {
        Self::open(fs::read(path)?)
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), FsError> {
        fs::write(path, &self.image)?;
        Ok(())
    }

    pub fn image(&self) -> &[u8] { &self.image }
    pub fn into_image(self) -> Vec<u8> { self.image }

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
        let mut inode = Inode::empty(new_id);
        inode.file_type = FILE_TYPE_DIR;
        inode.block_count = 1;
        inode.direct[0] = block;
        self.write_inode(&inode);
        self.add_dir_entry(parent, &name, new_id, FILE_TYPE_DIR)
    }

    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), FsError> {
        if data.len() > MAX_FILE_SIZE { return Err(FsError::FileTooLarge); }
        let (parent, name) = self.resolve_parent(path)?;
        let sb = self.superblock()?;
        let inode_id = match reader::lookup_in_dir(&self.image, &sb, parent, &name) {
            Ok(id) => {
                let old = self.read_inode(id)?;
                if old.file_type != FILE_TYPE_FILE { return Err(FsError::IsADirectory); }
                // Truncate: free old blocks.
                for i in 0..old.block_count as usize {
                    self.free_block(old.direct[i]);
                }
                id
            }
            Err(FsError::NotFound) => {
                let id = self.alloc_inode(FILE_TYPE_FILE)?;
                self.add_dir_entry(parent, &name, id, FILE_TYPE_FILE)?;
                id
            }
            Err(e) => return Err(e),
        };
        let block_count = data.len().div_ceil(BLOCK_SIZE);
        let mut direct = [0u32; MAX_DIRECT_BLOCKS];
        for i in 0..block_count {
            let block = self.alloc_block()?;
            direct[i] = block;
            let start = i * BLOCK_SIZE;
            let end = (start + BLOCK_SIZE).min(data.len());
            let bstart = block as usize * BLOCK_SIZE;
            // Zero the block first, then copy the slice.
            for b in &mut self.image[bstart..bstart + BLOCK_SIZE] { *b = 0; }
            self.image[bstart..bstart + (end - start)].copy_from_slice(&data[start..end]);
        }
        let mut inode = Inode::empty(inode_id);
        inode.file_type = FILE_TYPE_FILE;
        inode.size = data.len() as u64;
        inode.block_count = block_count as u32;
        inode.direct = direct;
        self.write_inode(&inode);
        Ok(())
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
}
