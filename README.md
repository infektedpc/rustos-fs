# rustos-fs

rustfs: a simple on-disk filesystem for a Rust OS, plus the `rustos-mkfs`
CLI. No external crates.

## On-disk format

All integers little-endian, block size 4096.

```
block 0            superblock
block 1..          block bitmap (1 bit per block, 1 = used)
next               inode table (128-byte inodes)
rest               data blocks
```

Superblock (block 0): magic `[8]` `"RUSTFS1\0"`, `block_size u32 @8`,
`total_blocks u32 @12`, `inode_count u32 @16`, `bitmap_start u32 @20`,
`bitmap_blocks u32 @24`, `inode_table_start u32 @28`,
`inode_table_blocks u32 @32`, `data_start u32 @36`, `root_inode u32 @40`.

Inode (128 bytes): `id u32 @0`, `file_type u8 @4` (0 free, 1 file, 2 dir),
`size u64 @8`, `block_count u32 @20`, `direct[12] u32 @24`.

Directory entry (64 bytes): `inode u32 @0`, `name_len u8 @4`,
`file_type u8 @5`, `name[56] @8`. One data block holds 64 entries.

## Limits

- Max file: 12 direct blocks = **48 KiB**.
- Max 64 entries per directory (one data block).
- Max name: 56 bytes per path component. No `..` in paths.
- `write_file` creates missing parent directories (`mkdir -p` semantics)
  and overwrites an existing file (truncating it).

## Build / test

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo test
cargo build --release   # binary at target/release/rustos-mkfs
```

## CLI

```sh
rustos-mkfs create --size-mb 16 --out rustfs.img
rustos-mkfs add rustfs.img hello.txt /hello.txt
rustos-mkfs ls rustfs.img
rustos-mkfs ls rustfs.img /docs
rustos-mkfs cat rustfs.img /hello.txt
rustos-mkfs mkdir rustfs.img /docs
```

## Library

```rust
use rustos_fs::Filesystem;

let mut fs = Filesystem::create_mb(16)?;
fs.write_file("/hello.txt", b"hello, rustfs")?;
assert_eq!(fs.read_file("/hello.txt")?, b"hello, rustfs");
for e in fs.list_dir("/")? { println!("{} {}", e.name, e.size); }
fs.save_to_file(std::path::Path::new("rustfs.img"))?;
let fs = Filesystem::load_from_file(std::path::Path::new("rustfs.img"))?;
```

## no_std reader

`src/reader.rs` uses **only `core`** — no `std`, no `alloc`. Copy it into
a kernel to read rustfs images there:

```rust
// kernel side (core only):
let n = rustfs_reader::read_file_into(image, "/kernel.bin", &mut buf)?;
let empty = DirEntry { inode: 0, file_type: 0, name: [0; 56], name_len: 0 };
let mut entries = [empty; 64];
let n = rustfs_reader::list_dir_into(image, "/", &mut entries)?;
```

## Limitations

- No indirect blocks, no journaling, no permissions, no timestamps,
  no deletion / rename yet, no concurrent access.
- A crash mid-write can leave the bitmap/inode inconsistent; run
  `rustos-mkfs` on a copy if the image matters.
