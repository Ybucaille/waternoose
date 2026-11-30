//! Compiles recompiled functions with clang and runs them against C harnesses.
//!
//! `synthetic_functions` needs only clang. `dash_leaf_functions` needs the
//! dump (`dumps/extracted/17559/$flash_dash.xex`) and is ignored by default:
//! `cargo test -p recomp -- --ignored`.

use recomp::{analyse, codegen, Image, Stats};
use std::path::{Path, PathBuf};
use std::process::Command;

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Emits `funcs` (all functions when empty) of `img`, compiles them with the
/// harness and runs it. Returns the harness output.
fn build_and_run(img: &Image, extra_seeds: &[u32], only: &[u32], harness: &str, name: &str) -> String {
    let an = analyse(img, extra_seeds);
    let funcs: Vec<_> = only.iter().map(|a| an.functions.get(a).unwrap_or_else(|| panic!("no function at {a:#x}"))).collect();
    let mut stats = Stats::default();
    let files = codegen::emit_files(img, &funcs, &mut stats);
    assert!(stats.unimplemented.is_empty(), "unimplemented instructions: {:?}", stats.unimplemented);

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let mut sources = vec![manifest_dir().join("tests").join(harness)];
    for (file, text) in &files {
        if file.starts_with("recomp_") {
            std::fs::write(dir.join(file), text).unwrap();
            sources.push(dir.join(file));
        }
    }
    let exe = dir.join("harness");
    let out = Command::new("clang")
        .args(["-std=c17", "-O2", "-Wall", "-Wextra", "-fno-strict-aliasing", "-fno-math-errno", "-march=x86-64-v2", "-I"])
        .arg(manifest_dir().join("../runtime/include"))
        .arg("-I")
        .arg(manifest_dir().join("tests"))
        .args(&sources)
        .arg("-o")
        .arg(&exe)
        .arg("-lm")
        .output()
        .expect("clang is required for this test");
    // Warnings in generated code are bugs.
    assert!(out.status.success() && out.stderr.is_empty(), "clang:\n{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    assert!(run.status.success() && stdout.trim() == "OK", "harness failed:\n{stdout}");
    stdout
}

// Hand encoders for the synthetic functions.
fn d(op: u32, rt: u32, ra: u32, imm: i32) -> u32 {
    op << 26 | rt << 21 | ra << 16 | (imm as u32 & 0xffff)
}
fn x(op: u32, rt: u32, ra: u32, rb: u32, xo: u32) -> u32 {
    op << 26 | rt << 21 | ra << 16 | rb << 11 | xo << 1
}
fn m(rs: u32, ra: u32, sh: u32, mb: u32, me: u32) -> u32 {
    21 << 26 | rs << 21 | ra << 16 | sh << 11 | mb << 6 | me << 1
}
/// rldicl ra,rs,sh,mb
fn rldicl(rs: u32, ra: u32, sh: u32, mb: u32) -> u32 {
    30 << 26 | rs << 21 | ra << 16 | (sh & 31) << 11 | (mb & 31) << 6 | (mb >> 5) << 5 | (sh >> 5) << 1
}
fn bc(bo: u32, bi: u32, from: u32, to: u32) -> u32 {
    16 << 26 | bo << 21 | bi << 16 | (to.wrapping_sub(from) & 0xfffc)
}
const BLR: u32 = 0x4e80_0020;
const NOP: u32 = 24 << 26;

#[test]
fn synthetic_functions() {
    const A: u32 = 0x8200_0000;
    const B: u32 = 0x8200_0100;
    let stw = |rs, off, ra| d(36, rs, ra, off);
    let mut words = vec![
        // A: r3 = sum of the r4 bytes at r3.
        d(14, 5, 0, 0),                // li r5,0
        d(34, 6, 3, 0),                // loop: lbz r6,0(r3)
        x(31, 5, 5, 6, 266),           // add r5,r5,r6
        d(14, 3, 3, 1),                // addi r3,r3,1
        d(13, 4, 4, -1),               // addic. r4,r4,-1
        bc(4, 2, A + 20, A + 4),       // bne loop
        x(31, 5, 3, 5, 444),           // mr r3,r5
        BLR,
    ];
    words.resize(64, NOP);
    let b = vec![
        m(4, 6, 4, 0, 27),               // rlwinm r6,r4,4,0,27
        stw(6, 0, 3),
        x(31, 4, 7, 1, 824),             // srawi r7,r4,1
        stw(7, 4, 3),
        x(31, 8, 5, 0, 202),             // addze r8,r5
        stw(8, 8, 3),
        x(31, 9, 4, 5, 235),             // mullw r9,r4,r5
        stw(9, 12, 3),
        x(31, 10, 4, 5, 11),             // mulhwu r10,r4,r5
        stw(10, 16, 3),
        x(31, 11, 4, 5, 459),            // divwu r11,r4,r5
        stw(11, 20, 3),
        x(31, 5, 12, 0, 26),             // cntlzw r12,r5
        stw(12, 24, 3),
        x(31, 4, 14, 5, 124),            // nor r14,r4,r5
        stw(14, 28, 3),
        x(31, 7 << 2, 4, 5, 0),          // cmpw cr7,r4,r5
        x(31, 6 << 2, 4, 5, 32),         // cmplw cr6,r4,r5
        x(31, 15, 0, 0, 19),             // mfcr r15
        stw(15, 32, 3),
        d(14, 13, 0, 36),                // li r13,36
        x(31, 4, 3, 13, 662),            // stwbrx r4,r3,r13
        rldicl(4, 17, 36, 60),           // rldicl r17,r4,36,60
        stw(17, 40, 3),
        BLR,
    ];
    words.extend(b);
    let img = Image::from_words(A, &words);
    build_and_run(&img, &[B], &[A, B], "harness_synth.c", "synth");
}

/// Overflow forms, reservations and floating point memory access.
#[test]
fn synthetic_oe_atomics_fpu() {
    const A: u32 = 0x8200_0000;
    const B: u32 = 0x8200_0100;
    const C: u32 = 0x8200_0200;
    const OE: u32 = 512;
    let f63 = |frt: u32, fra: u32, frb: u32, xo: u32| 63 << 26 | frt << 21 | fra << 16 | frb << 11 | xo << 1;
    let mut words = vec![
        x(31, 5, 3, 4, 266 + OE), // addo r5,r3,r4
        x(31, 6, 3, 4, 40 + OE),  // subfo r6,r3,r4
        x(31, 7, 3, 0, 104 + OE), // nego r7,r3
        x(31, 8, 3, 4, 491 + OE), // divwo r8,r3,r4
        BLR,
    ];
    words.resize(64, NOP);
    let mut b = vec![
        x(31, 5, 0, 3, 20),      // lwarx r5,0,r3
        d(14, 5, 5, 1),          // addi r5,r5,1
        x(31, 5, 0, 3, 150) | 1, // stwcx. r5,0,r3
        BLR,
    ];
    b.resize(64, NOP);
    words.extend(b);
    let c = vec![
        d(50, 1, 3, 0),        // lfd f1,0(r3)
        f63(2, 1, 1, 21),      // fadd f2,f1,f1
        d(54, 2, 3, 8),        // stfd f2,8(r3)
        d(48, 3, 3, 16),       // lfs f3,16(r3)
        d(52, 3, 3, 20),       // stfs f3,20(r3)
        f63(4, 0, 2, 15),      // fctiwz f4,f2
        x(31, 4, 0, 3, 983),   // stfiwx f4,0,r3  (r3 base: overwritten below)
        BLR,
    ];
    words.extend(c);
    let img = Image::from_words(A, &words);
    build_and_run(&img, &[B, C], &[A, B, C], "harness_oe.c", "oe");
}

#[test]
#[ignore = "needs the dash.xex dump"]
fn dash_leaf_functions() {
    let path = manifest_dir().join("../../dumps/extracted/17559/$flash_dash.xex");
    let bytes = std::fs::read(Path::new(&path)).expect("dash.xex dump");
    let img = Image::from_xex(&bytes).unwrap();
    let out = build_and_run(&img, &[], &[0x9219_96f8, 0x922b_62e0], "harness_dash.c", "dash");
    assert_eq!(out.trim(), "OK");
}

/// `setjmp` / `longjmp` of the CRT (spec section 13): found by their register save pattern, `setjmp` expanded
/// in its caller, `longjmp` resuming that C frame.
#[test]
fn synthetic_setjmp_longjmp() {
    const S: u32 = 0x8200_0000;
    const L: u32 = 0x8200_0200;
    const T: u32 = 0x8200_0300;
    const M: u32 = 0x8200_0400;
    const MFLR_R0: u32 = 0x7c08_02a6;
    const MTLR_R5: u32 = 0x7ca8_03a6;
    let branch = |from: u32, to: u32, lk: u32| 18 << 26 | (to.wrapping_sub(from) & 0x03ff_fffc) | lk;
    let mr = |ra, rs| x(31, rs, ra, rs, 444);
    // setjmp: f14-f31 at 0.., r13-r31 at 152.., lr at 308, r1 at 144, r3 = 0.
    let mut s = vec![MFLR_R0];
    s.extend((14..32).map(|f| d(54, f, 3, ((f - 14) * 8) as i32)));
    s.extend((13..32).map(|r| d(62, r, 3, (152 + (r - 13) * 8) as i32)));
    s.extend([d(36, 0, 3, 308), d(62, 1, 3, 144), d(14, 3, 0, 0), BLR]);
    // longjmp(r3 = buffer, r4 = value): restores the same state, r3 = value.
    let mut l = vec![mr(7, 3)];
    l.extend((14..32).map(|f| d(50, f, 7, ((f - 14) * 8) as i32)));
    l.extend((13..32).map(|r| d(58, r, 7, (152 + (r - 13) * 8) as i32)));
    l.extend([d(32, 5, 7, 308), MTLR_R5, d(58, 1, 7, 144), mr(3, 4), BLR]);
    // throw(r3 = buffer, r4 = value): clobbers r31, then longjmps (a call that does not return).
    let t = vec![MFLR_R0, d(36, 0, 1, 8), d(14, 31, 0, 0), branch(T + 12, L, 1), d(14, 3, 0, 99), BLR];
    // main: r31 = 0x1234; if (setjmp(buf) == 0) throw(buf, 42); return r3 + 1000.
    let mut m = vec![MFLR_R0, d(36, 0, 1, 16), d(14, 31, 0, 0x1234), d(14, 3, 0, 0x1000)];
    let bl_s = M + 4 * m.len() as u32;
    m.extend([
        branch(bl_s, S, 1),
        d(11, 0, 3, 0), // cmpwi r3,0
        0,
        d(14, 3, 0, 0x1000),
        d(14, 4, 0, 42),
    ]);
    let bl_t = M + 4 * m.len() as u32;
    m.extend([branch(bl_t, T, 1), d(14, 3, 0, 7)]);
    let skip_end = M + 4 * m.len() as u32; // after the not-taken path
    let after = skip_end + 4;
    m.push(branch(skip_end, after + 4, 0)); // b end
    m.push(d(14, 3, 3, 1000)); // after: addi r3,r3,1000
    m.extend([d(32, 0, 1, 16), 0x7c08_03a6, BLR]); // lwz r0,8(r1); mtlr r0; blr
    m[6] = bc(4, 2, M + 24, after); // bne after
    // Image: S, L, T, M in one 4 KiB block.
    let mut words = vec![NOP; 0x500 / 4];
    for (at, body) in [(S, &s), (L, &l), (T, &t), (M, &m)] {
        let i = ((at - S) / 4) as usize;
        words[i..i + body.len()].copy_from_slice(body);
    }
    let img = Image::from_words(S, &words);
    let an = analyse(&img, &[L, T, M]);
    let found = recomp::setjmp::find(&img, an.functions.values());
    assert_eq!((found.setjmp, found.longjmp), (vec![S], vec![L]));
    build_and_run(&img, &[L, T, M], &[S, L, T, M], "harness_jmp.c", "jmp");
}
