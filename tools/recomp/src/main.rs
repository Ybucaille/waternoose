//! `recomp <module.xex> [--report] [--out <dir>] [--module <name>] [--only <hexaddr>...] [--shaders <dir>]`
//!
//! `--report` prints analysis statistics. `--out` writes C files for the
//! whole module, or only for the functions listed after `--only`. `--shaders`
//! writes one `S<n>.txt` (container, constant table, disassembly) per Xenos
//! shader container found in the image.

use recomp::analyse::{SEED_CODE, SEED_DATA, SEED_ENTRY, SEED_EXPORT, SEED_EXTRA, SEED_PDATA, SEED_SWEEP, SEED_TAIL};
use recomp::{analyse, codegen, Image, Stats};
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() -> ExitCode {
    eprintln!("usage: recomp <module.xex> [--report] [--out <dir>] [--module <name>] [--only <hexaddr>...] [--shaders <dir>]");
    ExitCode::from(2)
}

fn parse_hex(s: &str) -> Option<u32> {
    u32::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else { return usage() };
    let (mut report, mut out, mut only) = (false, None::<PathBuf>, Vec::<u32>::new());
    let mut module = None::<String>;
    let mut shaders = None::<PathBuf>;
    let mut in_only = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--report" => (report, in_only) = (true, false),
            "--out" => {
                let Some(d) = args.next() else { return usage() };
                (out, in_only) = (Some(d.into()), false);
            }
            "--module" => {
                let Some(m) = args.next() else { return usage() };
                (module, in_only) = (Some(m), false);
            }
            "--shaders" => {
                let Some(d) = args.next() else { return usage() };
                (shaders, in_only) = (Some(d.into()), false);
            }
            "--only" => in_only = true,
            s if in_only => match parse_hex(s) {
                Some(v) => only.push(v),
                None => return usage(),
            },
            _ => return usage(),
        }
    }
    if !report && out.is_none() && shaders.is_none() {
        return usage();
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let img = match Image::from_xex(&bytes) {
        Ok(mut i) => {
            if let Some(m) = module {
                i.module = m;
            }
            i
        }
        Err(e) => {
            eprintln!("{path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(dir) = &shaders {
        if let Err(e) = write_shaders(&img, dir) {
            eprintln!("shaders: {e}");
            return ExitCode::FAILURE;
        }
    }
    if !report && out.is_none() {
        return ExitCode::SUCCESS;
    }
    let an = analyse(&img, &only);
    if report {
        print_report(&img, &an);
    }
    if let Some(dir) = out {
        let funcs: Vec<_> = if only.is_empty() {
            an.functions.values().collect()
        } else {
            let mut v = Vec::new();
            for a in &only {
                match an.functions.get(a) {
                    Some(f) => v.push(f),
                    None => {
                        eprintln!("{a:#010x}: no function there (not code?)");
                        return ExitCode::FAILURE;
                    }
                }
            }
            v
        };
        let mut stats = Stats::default();
        let files = codegen::emit_files(&img, &funcs, &mut stats);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("{}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
        for (name, text) in &files {
            if let Err(e) = std::fs::write(dir.join(name), text) {
                eprintln!("{name}: {e}");
                return ExitCode::FAILURE;
            }
        }
        println!("wrote {} files, {} functions, {} instructions to {}", files.len(), funcs.len(), stats.insns, dir.display());
    }
    ExitCode::SUCCESS
}

/// Writes `S<n>.txt`, `.glsl`, `.spv` and `.meta` for every shader container of the image (n = index by
/// address) and prints a one-line summary of each. Fails if any of them does not parse or decode.
fn write_shaders(img: &Image, dir: &std::path::Path) -> Result<(), String> {
    use std::fmt::Write;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut failed = 0;
    for (n, addr) in xenos::container::find(&img.data, img.base).into_iter().enumerate() {
        let bytes = &img.data[(addr - img.base) as usize..];
        let parsed = xenos::container::parse(bytes).map_err(|e| e.to_string()).and_then(|c| {
            let p = xenos::ucode::Program::decode(&c.ucode, c.kind).map_err(|e| e.to_string())?;
            Ok((c, p))
        });
        let (c, p) = match parsed {
            Ok(v) => v,
            Err(e) => {
                eprintln!("S{n} {addr:#010x}: {e}");
                failed += 1;
                continue;
            }
        };
        let mut t = String::new();
        let _ = writeln!(t, "// S{n}: {} container at {addr:#010x}, {:#x} bytes", c.kind.name(), c.size());
        let _ = writeln!(t, "// header: {:x?}", c.header);
        let _ = writeln!(t, "// ctab: creator {:?}, target {}, version {:#x}, flags {:#x}", c.ctab.creator, c.ctab.target, c.ctab.version, c.ctab.flags);
        for k in &c.ctab.constants {
            let _ = writeln!(
                t,
                "//   {}{}..{} {} ({} {}x{}, {} element(s))",
                k.set.prefix(),
                k.index,
                u32::from(k.index) + u32::from(k.count.max(1)) - 1,
                k.name,
                k.ty.class_name(),
                k.ty.rows,
                k.ty.columns,
                k.ty.elements
            );
        }
        if let Some(s) = &c.state {
            let _ = writeln!(t, "// state block: mask {:#x}, flags {:#x}, data {:x?}", s.mask, s.flags, s.data);
        }
        let _ = writeln!(t, "// info block: {:x?}", c.info);
        for (i, v) in c.literals.chunks(4).enumerate() {
            let f: Vec<f32> = v.iter().map(|&w| f32::from_bits(w)).collect();
            let _ = writeln!(t, "// literal {i}: {f:?}");
        }
        let _ = writeln!(t, "// microcode: {} words, {} instructions, {} control-flow instructions", c.ucode.len(), p.instruction_count(), p.cf.len());
        let _ = writeln!(t);
        t.push_str(&xenos::disasm::disassemble(&p, Some(&c.ctab)));
        let path = dir.join(format!("S{n}.txt"));
        std::fs::write(&path, t).map_err(|e| format!("{}: {e}", path.display()))?;
        // The GLSL and the metadata are written even when naga rejects the GLSL.
        let write = |ext: &str, bytes: Vec<u8>| {
            let path = dir.join(format!("S{n}.{ext}"));
            std::fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))
        };
        let spirv = xenos::glsl::translate(&c, &p).map_err(|e| e.to_string()).and_then(|t| {
            write("glsl", t.glsl.clone().into_bytes())?;
            write("meta", t.meta.into_bytes())?;
            let words = xenos::spirv::glsl_to_spirv(&t.glsl, c.kind).map_err(|e| e.to_string())?;
            write("spv", xenos::spirv::spirv_bytes(&words))
        });
        if let Err(e) = spirv {
            eprintln!("S{n} {addr:#010x}: translation: {e}");
            failed += 1;
        }
        let f = p.features();
        let kinds: Vec<String> = f.cf_kinds.iter().map(|(k, v)| format!("{k}x{v}")).collect();
        let special: Vec<&str> = f.special.iter().map(String::as_str).collect();
        println!("S{n} {addr:#010x} {} {} instr, cf [{}], special [{}]", c.kind.name(), p.instruction_count(), kinds.join(" "), special.join(" "));
    }
    if failed > 0 {
        return Err(format!("{failed} container(s) failed"));
    }
    Ok(())
}

fn print_report(img: &Image, an: &recomp::Analysis) {
    let total = an.functions.len();
    let from = |bit: u8| an.seeds.values().filter(|&&b| b & bit != 0).count();
    let pdata_funcs = an.functions.values().filter(|f| f.pdata).count();
    println!("functions: {total} ({pdata_funcs} with .pdata ranges, {} others)", total - pdata_funcs);
    println!(
        "seeds by origin (a seed may have several): entry {}, pdata {} (of {} entries), bl sweep {}, tail/call targets found in bodies {}, extra {}, exports {} (of {}), data words {}, lis+addi pairs {}",
        from(SEED_ENTRY),
        from(SEED_PDATA),
        img.pdata.len(),
        from(SEED_SWEEP),
        from(SEED_TAIL),
        from(SEED_EXTRA),
        from(SEED_EXPORT),
        img.exports.len(),
        from(SEED_DATA),
        from(SEED_CODE)
    );
    let jmp = recomp::setjmp::find(img, an.functions.values());
    let hex = |v: &[u32]| v.iter().map(|a| format!("{a:08x}")).collect::<Vec<_>>().join(" ");
    println!("setjmp: [{}], longjmp: [{}]", hex(&jmp.setjmp), hex(&jmp.longjmp));
    let only_other = |bit: u8| an.seeds.values().filter(|&&b| b == bit).count();
    println!(
        "seeds with a single origin: bl sweep only {}, body discovery only {}, export only {}, data words only {}, lis+addi only {}",
        only_other(SEED_SWEEP),
        only_other(SEED_TAIL),
        only_other(SEED_EXPORT),
        only_other(SEED_DATA),
        only_other(SEED_CODE)
    );
    println!("found only between two functions (no origin): {}", an.seeds.values().filter(|&&b| b == 0).count());
    let new_funcs = an.seeds.values().filter(|&&b| b & (SEED_EXPORT | SEED_DATA | SEED_CODE) != 0 && b & (SEED_ENTRY | SEED_PDATA | SEED_SWEEP | SEED_EXTRA) == 0).count();
    println!("functions only reachable through exports, data pointers or lis+addi pairs: {new_funcs} (before body discovery: see 'single origin' lines)");
    let thunks = img.imports.iter().filter(|i| i.thunk).count();
    println!("imports: {} thunks, {} slots", thunks, img.imports.len() - thunks);
    let thunk_like = an.rejected.iter().filter(|&&a| img.word(a).is_some_and(|w| w >> 24 == 1)).count();
    println!(
        "rejected call/branch targets (distinct, not code): {} ({thunk_like} look like import thunks: first word type 1)",
        an.rejected.len()
    );
    let insns: usize = an.functions.values().map(|f| f.addrs.len()).sum();
    let unresolved: Vec<u32> = an.functions.values().flat_map(|f| f.unresolved.iter().copied()).collect();
    let table_like: Vec<u32> = an
        .functions
        .values()
        .flat_map(|f| f.unresolved.iter().map(|&a| (a, f.begin)))
        .filter(|&(a, b)| recomp::jumptable::looks_like_table(img, a, b))
        .map(|(a, _)| a)
        .collect();
    let tables = an.functions.values().map(|f| f.tables.len()).sum::<usize>();
    let entries: usize = an.functions.values().flat_map(|f| f.tables.values()).map(Vec::len).sum();
    let indirect: u32 = an.functions.values().map(|f| f.indirect_calls).sum();
    let zero: u32 = an.functions.values().map(|f| f.zero_stops).sum();
    println!("reachable instructions: {insns}");
    println!(
        "bctr: {tables} jump tables resolved ({entries} entries); {} unresolved (rt_call_indirect tail calls), of which {} index a table without a bound check (function pointer dispatch, not resolvable locally) and {} are vtable / function pointer jumps; indirect calls (bctrl/blrl): {indirect}",
        unresolved.len(),
        table_like.len(),
        unresolved.len() - table_like.len()
    );
    if !table_like.is_empty() {
        let list: Vec<String> = table_like.iter().map(|a| format!("{a:08x}")).collect();
        println!("unresolved table-like bctr addresses: {}", list.join(" "));
    }
    if !unresolved.is_empty() {
        let list: Vec<String> = unresolved.iter().map(|a| format!("{a:08x}")).collect();
        println!("unresolved bctr addresses (all): {}", list.join(" "));
    }
    println!("blocks ending on a zero word: {zero}");
    let bad: Vec<_> = an.functions.values().flat_map(|f| f.bad.iter()).collect();
    println!("undecodable words in bodies: {}", bad.len());
    for (a, w) in bad.iter().take(10) {
        println!("  {a:08x}: {w:08x}");
    }
    let mut stats = Stats::default();
    let mut sink = String::new();
    let mut callees = std::collections::BTreeSet::new();
    for f in an.functions.values() {
        sink.clear();
        codegen::emit_function(img, f, &mut sink, &mut stats, &mut callees);
    }
    let unimpl: u64 = stats.unimplemented.values().sum();
    println!("instructions falling back to rt_unimplemented: {unimpl} of {}", stats.insns);
    let mut top: Vec<_> = stats.unimplemented.iter().collect::<Vec<_>>();
    top.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    for (m, n) in top.iter().take(20) {
        println!("  {m:<10} {n}");
    }
}
