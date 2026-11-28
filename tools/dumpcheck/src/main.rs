//! `dumpcheck <file> [--expect-crc <hex>]`: prints metadata and verification
//! verdicts for an STFS/PIRS package or a CB/CD/CE bootloader. Only metadata
//! is printed, never file contents.

use std::process::ExitCode;
use xex::bootloader;
use xex::stfs::{Package, SignatureVerdict};

fn main() -> ExitCode {
    let mut path = None;
    let mut expect_crc = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--expect-crc" => match args.next().map(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16)) {
                Some(Ok(v)) => expect_crc = Some(v),
                _ => return usage(),
            },
            _ if path.is_none() => path = Some(a),
            _ => return usage(),
        }
    }
    let Some(path) = path else { return usage() };
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("cannot read {path}: {e}");
            return ExitCode::from(2);
        }
    };
    println!("file: {path} ({} bytes)", data.len());
    let ok = if Package::detect(&data) {
        check_stfs(&data)
    } else if data.first() == Some(&b'C') {
        check_bootloader(&data, expect_crc)
    } else {
        eprintln!("unknown format (magic {:02x?})", &data[..data.len().min(4)]);
        false
    };
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn usage() -> ExitCode {
    eprintln!("usage: dumpcheck <file> [--expect-crc <hex>]");
    ExitCode::from(2)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn check_stfs(data: &[u8]) -> bool {
    let p = match Package::parse(data) {
        Ok(p) => p,
        Err(e) => {
            println!("STFS parse error: {e}");
            return false;
        }
    };
    let h = &p.header;
    println!("format: STFS, magic {}", p.magic_str());
    println!("display name: {:?}", h.display_name);
    println!("content type: {:#x}, metadata version {}", h.content_type, h.metadata_version);
    println!("title id: {:#010x}, media id: {:#x}", h.title_id, h.media_id);
    println!("version: {:#x}, base version: {:#x}", h.version, h.base_version);
    println!("content size: {} bytes, header size: {:#x}", h.content_size, h.header_size);
    println!("header hash (stored): {}", hex(&h.header_hash));
    let v = &p.volume;
    println!(
        "volume: read-only={}, file table {} block(s) at {}, {} allocated / {} unallocated blocks",
        v.read_only_format(),
        v.file_table_block_count,
        v.file_table_block_number,
        v.total_alloc_blocks,
        v.total_unalloc_blocks
    );
    println!("top hash table hash: {}", hex(&v.top_hash_table_hash));

    let mut ok = true;
    let hh = p.verify_header_hash();
    println!("header SHA-1: {}", if hh { "OK" } else { "MISMATCH" });
    ok &= hh;

    match p.verify_hash_chain() {
        Ok(r) => {
            println!(
                "hash chain: {} (top hash {}, tables checked L0/L1/L2 = {}/{}/{}, bad tables {}, data blocks checked {}, bad blocks {})",
                if r.is_ok() { "OK" } else { "FAILED" },
                if r.top_hash_ok { "ok" } else { "bad" },
                r.tables_checked[0],
                r.tables_checked[1],
                r.tables_checked[2],
                r.bad_tables.len(),
                r.blocks_checked,
                r.bad_blocks.len()
            );
            ok &= r.is_ok();
        }
        Err(e) => {
            println!("hash chain: ERROR {e}");
            ok = false;
        }
    }

    match p.verify_signature() {
        SignatureVerdict::Valid => println!("RSA signature: VALID (retail PIRS key)"),
        SignatureVerdict::Invalid => {
            println!("RSA signature: INVALID");
            ok = false;
        }
        SignatureVerdict::NotChecked => println!("RSA signature: not checked (no key for this package kind)"),
    }

    match p.files() {
        Ok(files) => {
            let dirs = files.iter().filter(|f| f.is_directory).count();
            println!("files: {} entries ({} directories)", files.len(), dirs);
            for f in &files {
                if f.is_directory {
                    println!("  {}/", f.path);
                } else {
                    println!("  {} ({} bytes)", f.path, f.size);
                }
            }
        }
        Err(e) => {
            println!("file table: ERROR {e}");
            ok = false;
        }
    }
    ok
}

fn check_bootloader(data: &[u8], expect: Option<u32>) -> bool {
    let h = match bootloader::Header::parse(data) {
        Ok(h) => h,
        Err(e) => {
            println!("bootloader parse error: {e}");
            return false;
        }
    };
    println!("format: bootloader {}", h.stage.name());
    println!("version (build): {:#06x} = {}", h.version, h.version);
    println!("qfe: {:#06x}, flags: {:#06x}", h.qfe, h.flags);
    println!("entry: {:#010x}, size: {:#x} ({} bytes)", h.entry, h.size, h.size);
    println!("file length: {} ({})", data.len(), if data.len() == h.size as usize { "matches size field" } else { "differs from size field" });
    let mut ok = true;
    match bootloader::bls_crc32(data) {
        Some(c) => {
            println!("CRC-32 (xeBuild rule): {c:08x}");
            if let Some(e) = expect {
                let m = e == c;
                println!("expected CRC-32: {e:08x} -> {}", if m { "MATCH" } else { "MISMATCH" });
                ok &= m;
            }
        }
        None => {
            println!("CRC-32: cannot compute (file shorter than size field or no rule)");
            ok = false;
        }
    }
    ok
}
