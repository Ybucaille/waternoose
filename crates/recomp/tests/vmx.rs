//! Checks the vector helpers of `ppc.h` (spec section 5) against a scalar model written in guest
//! terms: `tests/vmx_ref.c`, compiled with clang and run on random inputs.

use std::path::PathBuf;
use std::process::Command;

#[test]
fn vector_helpers_match_the_scalar_model() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vmx_ref");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("vmx_ref");
    let out = Command::new("clang")
        .args(["-std=c17", "-O1", "-Wall", "-Wextra", "-fno-strict-aliasing", "-fno-math-errno", "-march=x86-64-v2", "-I"])
        .arg(manifest.join("../runtime/include"))
        .arg(manifest.join("tests/vmx_ref.c"))
        .arg("-o")
        .arg(&exe)
        .arg("-lm")
        .output()
        .expect("clang is required for this test");
    assert!(out.status.success() && out.stderr.is_empty(), "clang:\n{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success() && stdout.trim() == "OK", "vector model mismatch:\n{stdout}");
}

/// MXCSR mode switches (spec section 7): only on FPU <-> VMX transitions, after a call and at labels.
#[test]
fn mxcsr_mode_is_tracked_per_function() {
    use recomp::{analyse, codegen, Image, Stats};
    const A: u32 = 0x8200_0000;
    const B: u32 = 0x8200_0100;
    let vaddfp = |d: u32, a: u32, b: u32| 4 << 26 | d << 21 | a << 16 | b << 11 | 10;
    let vand = |d: u32, a: u32, b: u32| 4 << 26 | d << 21 | a << 16 | b << 11 | 1028;
    let fadd = |d: u32, a: u32, b: u32| 63 << 26 | d << 21 | a << 16 | b << 11 | 21 << 1;
    let mut words = vec![
        vaddfp(1, 2, 3),                                 // vmx
        vaddfp(4, 1, 1),                                 // same mode: nothing
        vand(5, 1, 4),                                   // integer: nothing
        fadd(2, 1, 1),                                   // fpu
        fadd(3, 2, 2),                                   // nothing
        18 << 26 | (B - (A + 20)) | 1,                   // bl B: mode unknown afterwards
        fadd(4, 3, 3),                                   // fpu again
        vaddfp(6, 1, 2),                                 // vmx
        16 << 26 | 12 << 21 | 2 << 16 | 8,               // beq L
        vaddfp(5, 4, 4),                                 // same mode: nothing
        vaddfp(7, 1, 2),                                 // L: a label, mode unknown again: vmx
        0x4e80_0020,                                     // blr
    ];
    words.resize(64, 24 << 26);
    words.push(0x4e80_0020); // B: blr
    let img = Image::from_words(A, &words);
    let an = analyse(&img, &[B]);
    let mut text = String::new();
    let mut stats = Stats::default();
    codegen::emit_function(&img, &an.functions[&A], &mut text, &mut stats, &mut Default::default());
    assert!(stats.unimplemented.is_empty(), "{:?}", stats.unimplemented);
    let modes: String = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("ppc_mxcsr_").map(|m| if m.starts_with("vmx") { 'v' } else { 'f' }))
        .collect();
    assert_eq!(modes, "vffvv", "{text}");
}

/// No VMX or VMX128 opcode of the decoder falls back to `rt_unimplemented`.
#[test]
fn every_vector_opcode_is_translated() {
    use ppc::{decode, Opcode};
    use recomp::{analyse, codegen, Image, Stats};
    const A: u32 = 0x8200_0000;
    let is_vector = |m: &str| m.starts_with('v') || m.starts_with("lv") || m.starts_with("stv") || m == "mfvscr" || m == "mtvscr";
    let mut missing = Vec::new();
    let mut seen = 0;
    for &op in Opcode::ALL.iter().filter(|o| is_vector(o.mnemonic())) {
        // The smallest word of a vector primary opcode that decodes to `op`.
        let Some(word) = [4u32, 5, 6, 31].iter().flat_map(|p| (0..0x800u32).map(move |l| p << 26 | l)).find(|&w| decode(w, 0).op == op)
        else {
            missing.push(format!("{} (no word)", op.mnemonic()));
            continue;
        };
        let img = Image::from_words(A, &[word, 0x4e80_0020]);
        let an = analyse(&img, &[]);
        let mut stats = Stats::default();
        let mut text = String::new();
        codegen::emit_function(&img, &an.functions[&A], &mut text, &mut stats, &mut Default::default());
        seen += 1;
        if !stats.unimplemented.is_empty() {
            missing.push(op.mnemonic().to_string());
        }
    }
    assert!(missing.is_empty(), "not translated: {missing:?}");
    assert!(seen > 190, "only {seen} vector opcodes found");
}
