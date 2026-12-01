//! Core-only reader for rustfs images.
//!
//! This module uses **only `core`** — no `std`, no `alloc` — so it can be
//! copied verbatim into a `no_std` kernel to read files from a rustfs
//! image. All outputs are written into caller-supplied buffers.

/// On-disk format (all integers little-endian):
/// * Block size 4096. Block 0 = superblock.
/// * Block 1.. = block bitmap (1 bit per block, 1 = used).
/// * Then the inode table (128-byte inodes), then data blocks.
/// * Superblock (block 0): magic[8] "RUSTFS1\0", block_size u32 @8,
///   total_blocks u32 @12, inode_count u32 @16, bitmap_start u32 @20,
///   bitmap_blocks u32 @24, inode_table_start u32 @28,
///   inode_table_blocks u32 @32, data_start u32 @36, root_inode u32 @40.
/// * Inode (128 bytes): id u32 @0, file_type u8 @4 (0 free, 1 file,
///   2 dir), size u64 @8, block_count u32 @20, direct[12] u32 @24.
/// * Directory entry (64 bytes): inode u32 @0, name_len u8 @4,
///   file_type u8 @5, name[56] @8. One data block holds 64 entries.
/// * Limits: max file 12 * 4096 = 48 KiB (direct blocks only),
///   max 64 entries per directory (one data block), max name 56 bytes.
pub const BLOCK_SIZE: usize = 4096;
pub const MAGIC: &[u8; 8] = b"RUSTFS1\0";
pub const INODE_SIZE: usize = 128;
pub const MAX_DIRECT_BLOCKS: usize = 12;
pub const MAX_FILE_SIZE: usize = MAX_DIRECT_BLOCKS * BLOCK_SIZE;
pub const DIR_ENTRY_SIZE: usize = 64;
pub const MAX_NAME_LEN: usize = 56;
pub const ENTRIES_PER_DIR_BLOCK: usize = BLOCK_SIZE / DIR_ENTRY_SIZE;

pub const FILE_TYPE_FREE: u8 = 0;
pub const FILE_TYPE_FILE: u8 = 1;
pub const FILE_TYPE_DIR: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    InvalidMagic,
    ImageTooSmall,
    InvalidPath,
    NotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    NoSpace,
    FileTooLarge,
    NameTooLong,
    BufferTooSmall,
    Io,
}

impl core::fmt::Display for FsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub block_size: u32,
    pub total_blocks: u32,
    pub inode_count: u32,
    pub bitmap_start: u32,
    pub bitmap_blocks: u32,
    pub inode_table_start: u32,
    pub inode_table_blocks: u32,
    pub data_start: u32,
    pub root_inode: u32,
}

impl Superblock {
    pub fn parse(image: &[u8]) -> Result<Self, FsError> {
        if image.len() < BLOCK_SIZE { return Err(FsError::ImageTooSmall); }
        if &image[0..8] != MAGIC { return Err(FsError::InvalidMagic); }
        let u32_at = |off: usize| u32::from_le_bytes(image[off..off + 4].try_into().unwrap());
        Ok(Self {
            block_size: u32_at(8),
            total_blocks: u32_at(12),
            inode_count: u32_at(16),
            bitmap_start: u32_at(20),
            bitmap_blocks: u32_at(24),
            inode_table_start: u32_at(28),
            inode_table_blocks: u32_at(32),
            data_start: u32_at(36),
            root_inode: u32_at(40),
        })
    }
    pub fn to_bytes(&self) -> [u8; BLOCK_SIZE] {
        let mut b = [0u8; BLOCK_SIZE];
        b[0..8].copy_from_slice(MAGIC);
        let put = |b: &mut [u8; BLOCK_SIZE], off: usize, v: u32| {
            b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        };
        put(&mut b, 8, self.block_size);
        put(&mut b, 12, self.total_blocks);
        put(&mut b, 16, self.inode_count);
        put(&mut b, 20, self.bitmap_start);
        put(&mut b, 24, self.bitmap_blocks);
        put(&mut b, 28, self.inode_table_start);
        put(&mut b, 32, self.inode_table_blocks);
        put(&mut b, 36, self.data_start);
        put(&mut b, 40, self.root_inode);
        b
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inode {
    pub id: u32,
    pub file_type: u8,
    pub size: u64,
    pub block_count: u32,
    pub direct: [u32; MAX_DIRECT_BLOCKS],
}

impl Inode {
    pub fn parse(bytes: &[u8]) -> Result<Self, FsError> {
        if bytes.len() < INODE_SIZE { return Err(FsError::ImageTooSmall); }
        let u32_at = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        let u64_at = |off: usize| u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
        let mut direct = [0u32; MAX_DIRECT_BLOCKS];
        for i in 0..MAX_DIRECT_BLOCKS { direct[i] = u32_at(24 + i * 4); }
        Ok(Self {
            id: u32_at(0),
            file_type: bytes[4],
            size: u64_at(8),
            block_count: u32_at(20),
            direct,
        })
    }
    pub fn to_bytes(&self) -> [u8; INODE_SIZE] {
        let mut b = [0u8; INODE_SIZE];
        b[0..4].copy_from_slice(&self.id.to_le_bytes());
        b[4] = self.file_type;
        b[8..16].copy_from_slice(&self.size.to_le_bytes());
        b[20..24].copy_from_slice(&self.block_count.to_le_bytes());
        for i in 0..MAX_DIRECT_BLOCKS {
            b[24 + i * 4..28 + i * 4].copy_from_slice(&self.direct[i].to_le_bytes());
        }
        b
    }
    pub fn empty(id: u32) -> Self {
        Self { id, file_type: FILE_TYPE_FREE, size: 0, block_count: 0, direct: [0; MAX_DIRECT_BLOCKS] }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub inode: u32,
    pub file_type: u8,
    pub name: [u8; MAX_NAME_LEN],
    pub name_len: u8,
}

impl DirEntry {
    pub fn parse(bytes: &[u8]) -> Self {
        let mut name = [0u8; MAX_NAME_LEN];
        let len = bytes[4] as usize;
        let len = len.min(MAX_NAME_LEN);
        name[..len].copy_from_slice(&bytes[8..8 + len]);
        Self {
            inode: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            file_type: bytes[5],
            name,
            name_len: bytes[4],
        }
    }
    pub fn to_bytes(&self) -> [u8; DIR_ENTRY_SIZE] {
        let mut b = [0u8; DIR_ENTRY_SIZE];
        b[0..4].copy_from_slice(&self.inode.to_le_bytes());
        b[4] = self.name_len;
        b[5] = self.file_type;
        b[8..8 + MAX_NAME_LEN].copy_from_slice(&self.name);
        b
    }
    pub fn name_str(&self) -> &str {
        let len = (self.name_len as usize).min(MAX_NAME_LEN);
        core::str::from_utf8(&self.name[..len]).unwrap_or("")
    }
    pub fn is_empty(&self) -> bool { self.name_len == 0 }
}

pub fn block_range(image: &[u8], block: u32) -> Result<&[u8], FsError> {
    let start = block as usize * BLOCK_SIZE;
    let end = start + BLOCK_SIZE;
    if end > image.len() { return Err(FsError::ImageTooSmall); }
    Ok(&image[start..end])
}

pub fn read_inode(image: &[u8], sb: &Superblock, id: u32) -> Result<Inode, FsError> {
    if id >= sb.inode_count { return Err(FsError::NotFound); }
    let off = sb.inode_table_start as usize * BLOCK_SIZE + id as usize * INODE_SIZE;
    if off + INODE_SIZE > image.len() { return Err(FsError::ImageTooSmall); }
    Inode::parse(&image[off..off + INODE_SIZE])
}

/// Look up `name` in directory inode `dir_id`; returns the entry's inode id.
pub fn lookup_in_dir(image: &[u8], sb: &Superblock, dir_id: u32, name: &str) -> Result<u32, FsError> {
    let dir = read_inode(image, sb, dir_id)?;
    if dir.file_type != FILE_TYPE_DIR { return Err(FsError::NotADirectory); }
    if dir.block_count == 0 { return Err(FsError::NotFound); }
    let block = block_range(image, dir.direct[0])?;
    for i in 0..ENTRIES_PER_DIR_BLOCK {
        let e = DirEntry::parse(&block[i * DIR_ENTRY_SIZE..(i + 1) * DIR_ENTRY_SIZE]);
        if !e.is_empty() && e.name_str() == name {
            return Ok(e.inode);
        }
    }
    Err(FsError::NotFound)
}

/// Resolve an absolute path ("/a/b/c") to an inode id.
pub fn find_inode(image: &[u8], sb: &Superblock, path: &str) -> Result<u32, FsError> {
    if !path.starts_with('/') { return Err(FsError::InvalidPath); }
    let mut cur = sb.root_inode;
    for part in path.split('/') {
        if part.is_empty() || part == "." { continue; }
        if part == ".." { return Err(FsError::InvalidPath); }
        if part.len() > MAX_NAME_LEN { return Err(FsError::NameTooLong); }
        cur = lookup_in_dir(image, sb, cur, part)?;
    }
    Ok(cur)
}

/// Copy a file's contents into `out`. Returns bytes copied.
/// Err(BufferTooSmall) if `out` is smaller than the file.
pub fn read_file_into(image: &[u8], path: &str, out: &mut [u8]) -> Result<usize, FsError> {
    let sb = Superblock::parse(image)?;
    let id = find_inode(image, &sb, path)?;
    let inode = read_inode(image, &sb, id)?;
    if inode.file_type != FILE_TYPE_FILE { return Err(FsError::IsADirectory); }
    let size = inode.size as usize;
    if size > out.len() { return Err(FsError::BufferTooSmall); }
    let mut copied = 0usize;
    for i in 0..inode.block_count as usize {
        let block = block_range(image, inode.direct[i])?;
        let take = (size - copied).min(BLOCK_SIZE);
        out[copied..copied + take].copy_from_slice(&block[..take]);
        copied += take;
    }
    Ok(copied)
}

pub fn file_size(image: &[u8], path: &str) -> Result<u64, FsError> {
    let sb = Superblock::parse(image)?;
    let id = find_inode(image, &sb, path)?;
    Ok(read_inode(image, &sb, id)?.size)
}

/// List a directory into `out`. Returns the entry count.
/// Err(BufferTooSmall) if there are more entries than `out` holds.
pub fn list_dir_into(image: &[u8], path: &str, out: &mut [DirEntry]) -> Result<usize, FsError> {
    let sb = Superblock::parse(image)?;
    let id = find_inode(image, &sb, path)?;
    list_dir_inode_into(image, &sb, id, out)
}

/// List a directory *inode* into `out` (Batch 14: the kernel's fd
/// table holds inode numbers, not paths, so a directory `read`
/// lists by inode, not by re-resolving a path). Returns the entry
/// count. Err(BufferTooSmall) if there are more entries than `out`
/// holds.
pub fn list_dir_inode_into(image: &[u8], sb: &Superblock, dir_id: u32, out: &mut [DirEntry]) -> Result<usize, FsError> {
    let dir = read_inode(image, sb, dir_id)?;
    if dir.file_type != FILE_TYPE_DIR { return Err(FsError::NotADirectory); }
    if dir.block_count == 0 { return Ok(0); }
    let block = block_range(image, dir.direct[0])?;
    let mut n = 0usize;
    for i in 0..ENTRIES_PER_DIR_BLOCK {
        let e = DirEntry::parse(&block[i * DIR_ENTRY_SIZE..(i + 1) * DIR_ENTRY_SIZE]);
        if e.is_empty() { continue; }
        if n >= out.len() { return Err(FsError::BufferTooSmall); }
        out[n] = e;
        n += 1;
    }
    Ok(n)
}
