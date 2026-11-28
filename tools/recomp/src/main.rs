//! `recomp <module.xex> [--report] [--out <dir>] [--only <hexaddr>...]`
//!
//! `--report` prints analysis statistics. `--out` writes C files for the
//! whole module, or only for the functions listed after `--only`.

use recomp::analyse::{SEED_ENTRY, SEED_EXTRA, SEED_PDATA, SEED_SWEEP, SEED_TAIL};
use recomp::{analyse, codegen, Image, Stats};
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() -> ExitCode {
    eprintln!("usage: recomp <module.xex> [--report] [--out <dir>] [--only <hexaddr>...]");
    ExitCode::from(2)
}

fn parse_hex(s: &str) -> Option<u32> {
    u32::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else { return usage() };
    let (mut report, mut out, mut only) = (false, None::<PathBuf>, Vec::<u32>::new());
    let mut in_only = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--report" => (report, in_only) = (true, false),
            "--out" => {
                let Some(d) = args.next() else { return usage() };
                (out, in_only) = (Some(d.into()), false);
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
        Ok(i) => i,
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
        "seeds by origin (a seed may have several): entry {}, pdata {} (of {} entries), bl sweep {}, tail/call targets found in bodies {}, extra {}",
        from(SEED_ENTRY),
        from(SEED_PDATA),
        img.pdata.len(),
        from(SEED_SWEEP),
        from(SEED_TAIL),
        from(SEED_EXTRA)
    );
    let only_other = |bit: u8| an.seeds.values().filter(|&&b| b == bit).count();
    println!(
        "seeds with a single origin: bl sweep only {}, body discovery only {}",
        only_other(SEED_SWEEP),
        only_other(SEED_TAIL)
    );
    let thunks = an.rejected.iter().filter(|&&a| img.word(a).is_some_and(|w| w >> 24 == 1)).count();
    println!(
        "rejected call/branch targets (distinct, not code): {} ({thunks} look like import thunks: first word type 1)",
        an.rejected.len()
    );
    let insns: usize = an.functions.values().map(|f| f.addrs.len()).sum();
    let bctr: u32 = an.functions.values().map(|f| f.unresolved_bctr).sum();
    let indirect: u32 = an.functions.values().map(|f| f.indirect_calls).sum();
    let zero: u32 = an.functions.values().map(|f| f.zero_stops).sum();
    println!("reachable instructions: {insns}");
    println!("unresolved bctr (no jump table support yet): {bctr}; indirect calls (bctrl/blrl): {indirect}");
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
