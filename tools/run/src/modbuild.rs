//! Recompiles a module to C and builds it into `cache/<xex sha1>/<module>.so`.

use recomp::{analyse, codegen, Image, Stats};
use sha1::{Digest, Sha1};
use std::path::{Path, PathBuf};
use std::process::Command;

const CFLAGS: &[&str] = &["-O2", "-march=x86-64-v2", "-fPIC", "-w", "-fno-strict-aliasing"];
/// Two clang jobs, one when less than 6 GB of memory is available (recompiled xam and dash are large).
fn jobs() -> usize {
    let avail_kb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("MemAvailable:")?.split_whitespace().next()?.parse::<u64>().ok()))
        .unwrap_or(0);
    if avail_kb < 6 * 1024 * 1024 { 1 } else { 2 }
}

pub fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("repository root")
}

/// `cache/<xex sha1>/`: everything derived from one module lives under it.
pub fn cache_dir(xex: &[u8]) -> PathBuf {
    repo_root().join("cache").join(hex(&Sha1::digest(xex)))
}

/// The cached shared object of a module, when the cache has a current one (nothing is built).
pub fn lookup(xex: &[u8], module: &str) -> Option<PathBuf> {
    let header = std::fs::read(repo_root().join("crates/runtime/include/ppc.h")).ok()?;
    let dir = cache_dir(xex);
    let so = dir.join(format!("{module}.so"));
    let stamp_ok = std::fs::read_to_string(dir.join("ppc.h.sha1")).is_ok_and(|s| s.trim() == hex(&Sha1::digest(&header)));
    (so.exists() && stamp_ok).then_some(so)
}

/// Returns the path of the module's shared object, building it when the cache misses.
pub fn ensure(xex: &[u8], module: &str, force: bool) -> Result<PathBuf, String> {
    let root = repo_root();
    let include = root.join("crates/runtime/include");
    let header = std::fs::read(include.join("ppc.h")).map_err(|e| format!("ppc.h: {e}"))?;
    let key = hex(&Sha1::digest(xex));
    let dir = root.join("cache").join(&key);
    let so = dir.join(format!("{module}.so"));
    let stamp = dir.join("ppc.h.sha1");
    let header_hash = hex(&Sha1::digest(&header));
    if !force && so.exists() && std::fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == header_hash) {
        eprintln!("[run] cache hit: {}", so.display());
        return Ok(so);
    }
    let t0 = std::time::Instant::now();
    let src = dir.join("c");
    let _ = std::fs::remove_dir_all(&src);
    std::fs::create_dir_all(&src).map_err(|e| e.to_string())?;
    let mut img = Image::from_xex(xex)?;
    img.module = module.to_string();
    let an = analyse(&img, &[]);
    let funcs: Vec<_> = an.functions.values().collect();
    let mut stats = Stats::default();
    let files = codegen::emit_files(&img, &funcs, &mut stats);
    for (name, text) in &files {
        std::fs::write(src.join(name), text).map_err(|e| format!("{name}: {e}"))?;
    }
    let hex = |v: &[u32]| v.iter().map(|a| format!("{a:08x}")).collect::<Vec<_>>().join(" ");
    eprintln!("[run] {module}: setjmp [{}], longjmp [{}]", hex(&stats.jmp.setjmp), hex(&stats.jmp.longjmp));
    eprintln!("[run] recompiled {} functions, {} instructions into {} C files", funcs.len(), stats.insns, files.len());
    let mut objs = Vec::new();
    let mut pending: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (name, _) in &files {
        let c = src.join(name);
        let o = src.join(format!("{name}.o"));
        objs.push(o.clone());
        pending.push((c, o));
    }
    let jobs = jobs();
    let mut running: Vec<(std::process::Child, PathBuf)> = Vec::new();
    while !pending.is_empty() || !running.is_empty() {
        while running.len() < jobs && !pending.is_empty() {
            let (c, o) = pending.pop().unwrap();
            let child = Command::new("clang")
                .args(CFLAGS)
                .arg("-I")
                .arg(&include)
                .arg("-c")
                .arg(&c)
                .arg("-o")
                .arg(&o)
                .spawn()
                .map_err(|e| format!("clang: {e}"))?;
            running.push((child, c));
        }
        let (mut child, c) = running.remove(0);
        let st = child.wait().map_err(|e| e.to_string())?;
        if !st.success() {
            for (mut other, _) in running {
                let _ = other.kill();
            }
            return Err(format!("clang failed on {}", c.display()));
        }
    }
    let st = Command::new("clang")
        .args(["-shared", "-o"])
        .arg(&so)
        .args(&objs)
        .arg("-lm")
        .status()
        .map_err(|e| format!("clang link: {e}"))?;
    if !st.success() {
        return Err("link failed".into());
    }
    std::fs::write(&stamp, header_hash).map_err(|e| e.to_string())?;
    eprintln!("[run] built {} in {:.0?}", so.display(), t0.elapsed());
    Ok(so)
}
