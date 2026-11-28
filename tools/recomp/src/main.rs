//! `recomp <module.xex> [--report] [--out <dir>] [--module <name>] [--only <hexaddr>...]`
//!
//! `--report` prints analysis statistics. `--out` writes C files for the
//! whole module, or only for the functions listed after `--only`.

use recomp::analyse::{SEED_CODE, SEED_DATA, SEED_ENTRY, SEED_EXPORT, SEED_EXTRA, SEED_PDATA, SEED_SWEEP, SEED_TAIL};
use recomp::{analyse, codegen, Image, Stats};
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() -> ExitCode {
    eprintln!("usage: recomp <module.xex> [--report] [--out <dir>] [--module <name>] [--only <hexaddr>...]");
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
            "--only" => in_only = true,
            s if in_only => match parse_hex(s) {
                Some(v) => only.push(v),
                None => return usage(),
            },
            _ => return usage(),
        }
    }
    if !report && out.is_none() {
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
    let only_other = |bit: u8| an.seeds.values().filter(|&&b| b == bit).count();
    println!(
        "seeds with a single origin: bl sweep only {}, body discovery only {}, export only {}, data words only {}, lis+addi only {}",
        only_other(SEED_SWEEP),
        only_other(SEED_TAIL),
        only_other(SEED_EXPORT),
        only_other(SEED_DATA),
        only_other(SEED_CODE)
    );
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
