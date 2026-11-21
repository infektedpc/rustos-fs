//! rustos-mkfs — CLI for rustfs images.
//! Usage:
//!   rustos-mkfs create --size-mb 16 --out rustfs.img
//!   rustos-mkfs add <img> <hostfile> <guestpath>
//!   rustos-mkfs ls <img> [guestpath]
//!   rustos-mkfs cat <img> <guestpath>
//!   rustos-mkfs mkdir <img> <guestpath>

use rustos_fs::{Filesystem, FsError};
use std::env;
use std::fs;
use std::path::Path;
use std::process::exit;

fn usage() -> ! {
    eprintln!("rustos-mkfs — rustfs image tool");
    eprintln!("  rustos-mkfs create --size-mb <N> --out <file.img>");
    eprintln!("  rustos-mkfs add <img> <hostfile> <guestpath>");
    eprintln!("  rustos-mkfs ls <img> [guestpath]");
    eprintln!("  rustos-mkfs cat <img> <guestpath>");
    eprintln!("  rustos-mkfs mkdir <img> <guestpath>");
    exit(2);
}

fn fail(e: FsError) -> ! {
    eprintln!("rustos-mkfs: error: {:?}", e);
    exit(1);
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 { usage(); }
    match args[1].as_str() {
        "create" => {
            let mut size_mb: Option<usize> = None;
            let mut out: Option<String> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--size-mb" => {
                        size_mb = args.get(i + 1).and_then(|v| v.parse().ok());
                        i += 2;
                    }
                    "--out" => {
                        out = args.get(i + 1).cloned();
                        i += 2;
                    }
                    _ => usage(),
                }
            }
            let (size_mb, out) = match (size_mb, out) {
                (Some(s), Some(o)) if s > 0 => (s, o),
                _ => usage(),
            };
            match Filesystem::create_mb(size_mb) {
                Ok(fs) => {
                    if let Err(e) = fs.save_to_file(Path::new(&out)) { fail(e); }
                    println!("created {} ({} MiB, rustfs)", out, size_mb);
                }
                Err(e) => fail(e),
            }
        }
        "add" => {
            if args.len() != 5 { usage(); }
            let mut fs = Filesystem::load_from_file(Path::new(&args[2])).unwrap_or_else(|e| fail(e));
            let data = fs::read(&args[3]).unwrap_or_else(|e| {
                eprintln!("rustos-mkfs: cannot read {}: {}", args[3], e);
                exit(1);
            });
            if let Err(e) = fs.write_file(&args[4], &data) { fail(e); }
            if let Err(e) = fs.save_to_file(Path::new(&args[2])) { fail(e); }
            println!("added {} -> {} ({} bytes)", args[3], args[4], data.len());
        }
        "ls" => {
            if args.len() < 3 || args.len() > 4 { usage(); }
            let path = args.get(3).map(|s| s.as_str()).unwrap_or("/");
            let fs = Filesystem::load_from_file(Path::new(&args[2])).unwrap_or_else(|e| fail(e));
            match fs.list_dir(path) {
                Ok(entries) => {
                    for e in entries {
                        let kind = if e.file_type == rustos_fs::FILE_TYPE_DIR { "dir " } else { "file" };
                        println!("{} {:>8} {}", kind, e.size, e.name);
                    }
                }
                Err(e) => fail(e),
            }
        }
        "cat" => {
            if args.len() != 4 { usage(); }
            let fs = Filesystem::load_from_file(Path::new(&args[2])).unwrap_or_else(|e| fail(e));
            match fs.read_file(&args[3]) {
                Ok(data) => {
                    use std::io::Write;
                    let _ = std::io::stdout().write_all(&data);
                }
                Err(e) => fail(e),
            }
        }
        "mkdir" => {
            if args.len() != 4 { usage(); }
            let mut fs = Filesystem::load_from_file(Path::new(&args[2])).unwrap_or_else(|e| fail(e));
            if let Err(e) = fs.mkdir(&args[3]) { fail(e); }
            if let Err(e) = fs.save_to_file(Path::new(&args[2])) { fail(e); }
            println!("created directory {}", args[3]);
        }
        _ => usage(),
    }
}
