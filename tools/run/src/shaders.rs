//! Translates the module's Xenos shaders into `cache/<xex sha1>/shaders/` (step 5.4 of
//! `docs/bootanim.md`, section 4.2), calling the `xenos` crate as a library. Output per container
//! `S<n>` (n = index by address): `.spv` and `.meta` (formats in `docs/shaders.md`), plus `index.txt`
//! with one `<n> <container address> <VS|PS>` line each, which `crates/gpu` loads at device creation.
//! Same cache rule as the module's `.so` (`modbuild`): rebuilt on `--rebuild` or when the translator's
//! sources changed (stamp = SHA-1 of the `xenos` crate files compiled into this binary).

use sha1::{Digest, Sha1};
use std::path::Path;

/// The translator's sources: any change invalidates the cached output.
const XENOS_SOURCES: &[&str] = &[
    include_str!("../../../crates/xenos/src/lib.rs"),
    include_str!("../../../crates/xenos/src/container.rs"),
    include_str!("../../../crates/xenos/src/ctab.rs"),
    include_str!("../../../crates/xenos/src/disasm.rs"),
    include_str!("../../../crates/xenos/src/glsl.rs"),
    include_str!("../../../crates/xenos/src/spirv.rs"),
    include_str!("../../../crates/xenos/src/ucode.rs"),
];

fn stamp() -> String {
    let mut h = Sha1::new();
    for s in XENOS_SOURCES {
        h.update(s.as_bytes());
    }
    crate::modbuild::hex(&h.finalize())
}

/// Returns the shader directory of the module whose image is `img`, translating when the cache misses.
pub fn ensure(img: &recomp::Image, dir: &Path, force: bool) -> Result<(), String> {
    let stamp_file = dir.join("xenos.sha1");
    let want = stamp();
    if !force && dir.join("index.txt").exists() && std::fs::read_to_string(&stamp_file).is_ok_and(|s| s.trim() == want) {
        eprintln!("[run] shaders cache hit: {}", dir.display());
        return Ok(());
    }
    let t0 = std::time::Instant::now();
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut index = String::new();
    let mut skipped = 0;
    let addrs = xenos::container::find(&img.data, img.base);
    for (n, &addr) in addrs.iter().enumerate() {
        let bytes = &img.data[(addr - img.base) as usize..];
        let fail = |e: &dyn std::fmt::Display| format!("shader S{n} at {addr:#010x}: {e}");
        // A shader the translator does not handle yet is left out (a draw that binds it is reported by the
        // GPU side); the rest of the module's shaders still load.
        let translated = (|| {
            let c = xenos::container::parse(bytes).map_err(|e| fail(&e))?;
            let p = xenos::ucode::Program::decode(&c.ucode, c.kind).map_err(|e| fail(&e))?;
            let t = xenos::glsl::translate(&c, &p).map_err(|e| fail(&e))?;
            let words = xenos::spirv::glsl_to_spirv(&t.glsl, c.kind).map_err(|e| fail(&e))?;
            Ok::<_, String>((c.kind.name(), t.meta, words))
        })();
        let (kind, meta, words) = match translated {
            Ok(x) => x,
            Err(e) => {
                eprintln!("[run] shaders: skipped: {e}");
                skipped += 1;
                continue;
            }
        };
        let write = |ext: &str, data: Vec<u8>| {
            let path = dir.join(format!("S{n}.{ext}"));
            std::fs::write(&path, data).map_err(|e| format!("{}: {e}", path.display()))
        };
        write("spv", xenos::spirv::spirv_bytes(&words))?;
        write("meta", meta.into_bytes())?;
        index.push_str(&format!("{n} {addr:#010x} {kind}\n"));
    }
    std::fs::write(dir.join("index.txt"), index).map_err(|e| e.to_string())?;
    std::fs::write(&stamp_file, want).map_err(|e| e.to_string())?;
    eprintln!("[run] translated {} shaders ({skipped} skipped) into {} in {:.0?}", addrs.len() - skipped, dir.display(), t0.elapsed());
    Ok(())
}
