//! `dumpcheck <file> [--expect-crc <hex>] [--extract <name> <outdir>]
//! [--disasm <hexaddr> <n>] [--decode-stats]`: prints metadata and
//! verification verdicts for an STFS/PIRS package, a XEX2 executable or a
//! CB/CD/CE bootloader. Only metadata is printed, never file contents.
//! `--extract` writes one file of an STFS package to `outdir`. For a XEX2,
//! `--disasm` prints `n` disassembled instructions from a virtual address and
//! `--decode-stats` decodes every word of the executable sections and counts
//! the words the PowerPC decoder does not know, overall and inside the
//! functions described by `.pdata`.

use std::collections::BTreeMap;
use std::process::ExitCode;
use xex::bootloader;
use xex::stfs::{Package, SignatureVerdict};
use xex::xex2::{self, Compression, Encryption, Xex};

fn main() -> ExitCode {
    let mut path = None;
    let mut expect_crc = None;
    let mut extract: Option<(String, String)> = None;
    let mut opts = CodeOpts::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--expect-crc" => match args.next().map(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16)) {
                Some(Ok(v)) => expect_crc = Some(v),
                _ => return usage(),
            },
            "--extract" => match (args.next(), args.next()) {
                (Some(n), Some(d)) => extract = Some((n, d)),
                _ => return usage(),
            },
            "--disasm" => match (args.next().map(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16)), args.next().map(|v| v.parse::<u32>())) {
                (Some(Ok(addr)), Some(Ok(n))) => opts.disasm = Some((addr, n)),
                _ => return usage(),
            },
            "--decode-stats" => opts.stats = true,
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
        check_stfs(&data) && extract.is_none_or(|(n, d)| extract_file(&data, &n, &d))
    } else if extract.is_some() {
        eprintln!("--extract needs an STFS package");
        false
    } else if (opts.disasm.is_some() || opts.stats) && !Xex::detect(&data) {
        eprintln!("--disasm and --decode-stats need a XEX2 executable");
        false
    } else if Xex::detect(&data) {
        check_xex(&data, &opts)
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
    eprintln!("usage: dumpcheck <file> [--expect-crc <hex>] [--extract <name> <outdir>] [--disasm <hexaddr> <n>] [--decode-stats]");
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

fn extract_file(data: &[u8], name: &str, outdir: &str) -> bool {
    let run = || -> Result<(), String> {
        let p = Package::parse(data).map_err(|e| e.to_string())?;
        let entry = p
            .find_file(name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no file named {name} in the package"))?;
        let bytes = p.extract(&entry).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(outdir).map_err(|e| format!("{outdir}: {e}"))?;
        let out = std::path::Path::new(outdir).join(&entry.name);
        std::fs::write(&out, &bytes).map_err(|e| format!("{}: {e}", out.display()))?;
        println!("extracted {} ({} bytes) to {}", entry.path, bytes.len(), out.display());
        Ok(())
    };
    match run() {
        Ok(()) => true,
        Err(e) => {
            println!("extract: ERROR {e}");
            false
        }
    }
}

#[derive(Default)]
struct CodeOpts {
    disasm: Option<(u32, u32)>,
    stats: bool,
}

fn check_xex(data: &[u8], opts: &CodeOpts) -> bool {
    let x = match Xex::parse(data) {
        Ok(x) => x,
        Err(e) => {
            println!("XEX2 parse error: {e}");
            return false;
        }
    };
    println!("format: XEX2");
    println!("module flags: {:#010x}, PE data offset: {:#x}, security offset: {:#x}", x.module_flags, x.pe_data_offset, x.security_offset);
    println!("optional headers: {}", x.optional_headers.len());
    if let Some(n) = &x.original_pe_name {
        println!("original PE name: {n}");
    }
    if let Some(e) = &x.execution_info {
        println!(
            "execution info: title id {:#010x}, media id {:#x}, version {}, base version {}, platform {}, type {}, disc {}/{}",
            e.title_id, e.media_id, e.version, e.base_version, e.platform, e.executable_type, e.disc_number, e.disc_count
        );
    }
    if let Some(v) = x.system_flags {
        println!("system flags: {v:#010x}");
    }
    if let Some(t) = &x.tls_info {
        println!(
            "TLS: {} slots, raw data at {:#x}, data size {:#x}, raw size {:#x}",
            t.slot_count, t.raw_data_address, t.data_size, t.raw_data_size
        );
    }
    let s = &x.security;
    println!(
        "security: image size {:#x} ({}), load address {:#010x}, image flags {:#010x}, page size {:#x}, {} page descriptors, region {:#x}, media {:#x}",
        s.image_size, s.image_size, s.load_address, s.image_flags, s.page_size(), s.pages.len(), s.region, s.allowed_media_types
    );
    if let Some(a) = x.image_base_address {
        println!("image base address: {a:#010x}");
    }
    if let Some(a) = x.original_base_address {
        println!("original base address: {a:#010x}");
    }
    if let Some(a) = x.entry_point {
        println!("entry point: {a:#010x}");
    }
    let Some(ff) = &x.file_format else {
        println!("file format: MISSING");
        return false;
    };
    let enc = match ff.encryption {
        Encryption::None => "none".to_string(),
        Encryption::Normal => "normal (AES-128-CBC)".to_string(),
        Encryption::Other(v) => format!("unknown ({v})"),
    };
    let comp = match ff.compression {
        Compression::None => "none".to_string(),
        Compression::Basic => format!("basic ({} blocks)", ff.basic_blocks.len()),
        Compression::Normal => format!("normal LZX (window {:#x})", ff.window_size),
        Compression::Delta => "delta".to_string(),
        Compression::Other(v) => format!("unknown ({v})"),
    };
    println!("encryption: {enc}, compression: {comp}");
    println!("import libraries: {} ({} imports)", x.import_libraries.len(), x.import_count());
    for l in &x.import_libraries {
        println!("  {} v{} (min v{}): {} imports", l.name, l.version, l.min_version, l.records.len());
    }

    let img = match x.extract_image() {
        Ok(i) => i,
        Err(e) => {
            println!("image: ERROR {e}");
            return false;
        }
    };
    println!("image: {} bytes decrypted/decompressed, MZ ok", img.len());
    match xex2::parse_pe(&img) {
        Ok(pe) => {
            let machine_ok = pe.machine == xex2::MACHINE_POWERPC_BE;
            println!(
                "PE: machine {:#06x} ({}), entry RVA {:#x}, image base {:#010x}, size of image {:#x}",
                pe.machine,
                if machine_ok { "PowerPC BE, ok" } else { "UNEXPECTED" },
                pe.entry_rva,
                pe.image_base,
                pe.size_of_image
            );
            println!("sections: {}", pe.sections.len());
            for sec in &pe.sections {
                println!(
                    "  {:<8} va {:#010x} vsize {:#x} raw {:#x}+{:#x} flags {:#010x}",
                    sec.name, sec.virtual_address, sec.virtual_size, sec.raw_offset, sec.raw_size, sec.characteristics
                );
            }
            if machine_ok {
                let code = Code { img: &img, pe: &pe };
                if let Some((addr, n)) = opts.disasm {
                    code.disasm(addr, n);
                }
                if opts.stats {
                    code.decode_stats();
                }
            }
            machine_ok
        }
        Err(e) => {
            println!("PE: ERROR {e}");
            false
        }
    }
}

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;

/// A reconstructed PE image: sections are stored at their virtual offsets.
struct Code<'a> {
    img: &'a [u8],
    pe: &'a xex2::PeInfo,
}

impl Code<'_> {
    fn word_at(&self, rva: usize) -> Option<u32> {
        let b = self.img.get(rva..rva + 4)?;
        Some(u32::from_be_bytes(b.try_into().unwrap()))
    }

    fn exec_sections(&self) -> impl Iterator<Item = &xex2::Section> {
        self.pe.sections.iter().filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    }

    fn disasm(&self, addr: u32, n: u32) {
        println!("disassembly of {n} instruction(s) from {addr:#010x}:");
        for k in 0..n {
            let a = addr.wrapping_add(k * 4);
            let rva = a.wrapping_sub(self.pe.image_base) as usize;
            match self.word_at(rva) {
                Some(w) => println!("  {a:08x}:  {w:08x}  {}", ppc::decode(w, a)),
                None => {
                    println!("  {a:08x}:  <outside the image>");
                    break;
                }
            }
        }
    }

    /// Function ranges (start, end) in absolute addresses from `.pdata`: each
    /// 8-byte entry is the begin address and a word packing the prologue
    /// length (8 bits), the function length in instructions (22 bits), and
    /// two flags.
    fn pdata_ranges(&self) -> Vec<(u32, u32)> {
        let Some(sec) = self.pe.sections.iter().find(|s| s.name == ".pdata") else { return vec![] };
        let start = sec.virtual_address as usize;
        let len = sec.virtual_size as usize;
        (0..len / 8)
            .filter_map(|i| {
                let begin = self.word_at(start + i * 8)?;
                let packed = self.word_at(start + i * 8 + 4)?;
                let words = (packed >> 8) & 0x3f_ffff;
                (begin != 0 && words != 0).then(|| (begin, begin.wrapping_add(words * 4)))
            })
            .collect()
    }

    fn decode_stats(&self) {
        let base = self.pe.image_base;
        let ranges = self.pdata_ranges();
        println!("decode stats: {} .pdata function entries", ranges.len());
        // Word-granular mask of the image marking the words inside pdata functions.
        let mut in_func = vec![false; self.img.len() / 4 + 1];
        for &(b, e) in &ranges {
            let (b, e) = (b.wrapping_sub(base) as usize / 4, e.wrapping_sub(base) as usize / 4);
            for m in in_func.iter_mut().take(e).skip(b) {
                *m = true;
            }
        }
        let mut all = Stats::default();
        let mut func = Stats::default();
        for sec in self.exec_sections() {
            let first = sec.virtual_address as usize;
            let size = (sec.virtual_size as usize).min(self.img.len().saturating_sub(first)) & !3;
            println!("  executable section {:<8} va {:#010x} size {:#x}", sec.name, base.wrapping_add(sec.virtual_address), size);
            for off in (first..first + size).step_by(4) {
                let w = self.word_at(off).unwrap();
                let addr = base.wrapping_add(off as u32);
                let insn = ppc::decode(w, addr);
                let inside = in_func[off / 4];
                for (st, on) in [(&mut all, true), (&mut func, inside)] {
                    if on {
                        st.total += 1;
                        if !insn.is_valid() {
                            st.unknown += 1;
                            st.zero += u64::from(w == 0);
                            let e = st.patterns.entry(pattern(w)).or_insert((0, addr, w));
                            e.0 += 1;
                        }
                    }
                }
            }
        }
        all.print("all executable sections");
        func.print("inside .pdata functions");
    }
}

#[derive(Default)]
struct Stats {
    total: u64,
    unknown: u64,
    zero: u64,
    /// pattern -> (count, first address, first word)
    patterns: BTreeMap<(u32, Option<u32>), (u64, u32, u32)>,
}

/// Primary opcode and, where one exists, the extended opcode field.
fn pattern(w: u32) -> (u32, Option<u32>) {
    let p = w >> 26;
    let ext = match p {
        4..=6 => Some(w & 0x7ff),
        19 | 30 | 31 | 58 | 59 | 62 | 63 => Some((w >> 1) & 0x3ff),
        _ => None,
    };
    (p, ext)
}

impl Stats {
    fn print(&self, what: &str) {
        let pct = if self.total == 0 { 0.0 } else { 100.0 * self.unknown as f64 / self.total as f64 };
        println!("{what}: {} words, {} unknown ({pct:.3}%), of which {} are zero words", self.total, self.unknown, self.zero);
        let mut top: Vec<_> = self.patterns.iter().collect();
        top.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(b.0)));
        for ((p, ext), (n, addr, w)) in top.into_iter().take(20) {
            let ext = ext.map_or("-".to_string(), |e| format!("{e:#x}"));
            println!("  primary {p:2} ext {ext:>6}: {n:8}  e.g. {addr:#010x}: {w:08x}");
        }
    }
}
