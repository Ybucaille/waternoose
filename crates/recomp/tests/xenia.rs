//! Instruction oracle: Xenia's PPC instruction tests (design spec section 15).
//!
//! Not run by default. Fetch the tests, then:
//!
//! ```text
//! tools/xenia-tests/fetch.sh
//! cargo test -q -p recomp --test xenia -- --ignored --nocapture
//! ```
//!
//! `XENIA_TESTS=<dir>` points at another clone (default `target/xenia-tests`) and
//! `XENIA_FILTER=<text>` restricts the run to the matching `instr_*.s` files.
//! Each `test_*` label of each file is assembled with `llvm-mc`, recompiled as one
//! function, run from its `REGISTER_IN`/`MEMORY_IN` state and compared with its
//! `REGISTER_OUT`/`MEMORY_OUT` (vector registers are four big-endian words `[w0, w1, w2, w3]`).
//! Instructions `llvm-mc` does not know (the VMX128 forms and `lvlx`/`lvrx`/`stvlx`/`stvrx`) are
//! encoded by a small encoder built on the decoder's tables and substituted as `.long` before
//! assembling. Tests that still cannot be assembled are skipped. The Xenia files are never committed.

use ppc::{decode, Opcode, Operand};
use recomp::{analyse, codegen, Image, Stats};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Guest address of the assembled code. Below 2 GiB so that `lis rX, label@h` relocations fit.
const BASE: u32 = 0x7FFF_0000;
const TESTING: &str = "src/xenia/cpu/ppc/testing";

#[derive(Default)]
struct Test {
    name: String,
    /// First and last source line (0-based, inclusive) of the test.
    lines: (usize, usize),
    reg_in: Vec<(String, String)>,
    reg_out: Vec<(String, String)>,
    mem_in: Vec<(u32, Vec<u8>)>,
    mem_out: Vec<(u32, Vec<u8>)>,
    /// Why the test is skipped.
    skip: Option<String>,
    /// Start address once assembled.
    addr: u32,
}

#[derive(Default)]
struct FileResult {
    pass: usize,
    fail: usize,
    skip: BTreeMap<String, usize>,
    details: Vec<String>,
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn parse_bytes(s: &str) -> Vec<u8> {
    let hex: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn parse_u64(s: &str) -> u64 {
    let s = s.trim_end_matches(['u', 'U', 'l', 'L']);
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).unwrap_or_else(|_| panic!("bad number {s}"))
    } else if let Some(n) = s.strip_prefix('-') {
        (n.parse::<u64>()
            .unwrap_or_else(|_| panic!("bad number {s}")) as i64)
            .wrapping_neg() as u64
    } else {
        s.parse().unwrap_or_else(|_| panic!("bad number {s}"))
    }
}

/// Splits a source file into its tests. Returns the tests and the first test line.
fn parse_tests(src: &str) -> Vec<Test> {
    let lines: Vec<&str> = src.lines().collect();
    let mut tests: Vec<Test> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if let Some(name) = l.strip_suffix(':').filter(|n| n.starts_with("test_")) {
            if let Some(t) = tests.last_mut() {
                t.lines.1 = i - 1;
            }
            tests.push(Test {
                name: name.to_string(),
                lines: (i, i),
                ..Test::default()
            });
        }
        let Some(rest) = l.trim().strip_prefix("#_ ") else {
            continue;
        };
        let Some(t) = tests.last_mut() else { continue };
        let (kind, rest) = rest.split_once(' ').unwrap_or((rest, ""));
        let rest = rest.trim();
        match kind {
            "REGISTER_IN" | "REGISTER_OUT" => {
                let (r, v) = rest
                    .split_once(' ')
                    .unwrap_or_else(|| panic!("bad annotation {l}"));
                let list = if kind == "REGISTER_IN" {
                    &mut t.reg_in
                } else {
                    &mut t.reg_out
                };
                list.push((r.to_string(), v.trim().to_string()));
            }
            "MEMORY_IN" | "MEMORY_OUT" => {
                let (a, v) = rest
                    .split_once(' ')
                    .unwrap_or_else(|| panic!("bad annotation {l}"));
                let a = u32::from_str_radix(a, 16).unwrap();
                let list = if kind == "MEMORY_IN" {
                    &mut t.mem_in
                } else {
                    &mut t.mem_out
                };
                list.push((a, parse_bytes(v)));
            }
            _ => {}
        }
    }
    if let Some(t) = tests.last_mut() {
        t.lines.1 = lines.len() - 1;
    }
    tests
}


/// Base words (all operand fields zero) of the opcodes the encoder handles, found by asking the
/// decoder: the smallest word of each primary opcode whose decoding gives the opcode.
fn base_words() -> &'static BTreeMap<Opcode, u32> {
    static MAP: OnceLock<BTreeMap<Opcode, u32>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = BTreeMap::new();
        for primary in [4u32, 5, 6, 31] {
            for low in 0..0x800u32 {
                let w = primary << 26 | low;
                let op = decode(w, 0).op;
                if op != Opcode::Invalid {
                    m.entry(op).or_insert(w);
                }
            }
        }
        m
    })
}

/// Parses `v12`, `r4`, `0x1f`, `-1`.
fn encoder_number(t: &str) -> i64 {
    let t = t.trim();
    let t = t.strip_prefix(['v', 'r']).unwrap_or(t);
    if let Some(h) = t.strip_prefix("0x") {
        i64::from_str_radix(h, 16).unwrap()
    } else {
        t.parse().unwrap_or_else(|_| panic!("bad operand {t}"))
    }
}

/// Encodes one instruction `llvm-mc` does not know: the VMX128 mnemonics and the Xenon `lvlx`,
/// `lvrx`, `stvlx`, `stvrx` families. Fields follow the form the decoder gives the opcode; the
/// result is checked by decoding it again.
fn encode_unknown(code: &str) -> Option<u32> {
    let code = code.trim();
    let (mn, rest) = code.split_once(char::is_whitespace).unwrap_or((code, ""));
    let rc = mn.ends_with('.');
    let mn = mn.trim_end_matches('.');
    let known = mn.ends_with("128") || ["lvlx", "lvlxl", "lvrx", "lvrxl", "stvlx", "stvlxl", "stvrx", "stvrxl"].contains(&mn);
    if !known {
        return None;
    }
    let op = Opcode::ALL.iter().copied().find(|o| o.mnemonic() == mn)?;
    let base = *base_words().get(&op)?;
    let args: Vec<u32> = rest.split(',').filter(|a| !a.trim().is_empty()).map(|a| encoder_number(a) as u32).collect();
    let shape = decode(base, 0);
    let kinds = shape.operands();
    let is_vr = |i: usize| matches!(kinds.get(i), Some(Operand::Vr(_)));
    let v = |i: usize| args[i];
    // VMX128 register fields: vD (5 + 2 bits), vA (5 + 1 + 1 bits), vB (5 + 2 bits).
    let vd = |x: u32| (x & 31) << 21 | (x >> 5) << 2;
    let va = |x: u32| (x & 31) << 16 | ((x >> 5) & 1) << 5 | ((x >> 6) & 1) << 10;
    let vb = |x: u32| (x & 31) << 11 | (x >> 5) & 3;
    let mut w = base | u32::from(rc) << 6;
    if base >> 26 == 31 {
        // lvlx vD, rA, rB: plain VMX register fields.
        w |= (v(0) & 31) << 21 | (v(1) & 31) << 16 | (v(2) & 31) << 11;
    } else {
        match (mn, kinds.len()) {
            (m, 3) if m.starts_with("lv") || m.starts_with("stv") => w |= vd(v(0)) | (v(1) & 31) << 16 | (v(2) & 31) << 11,
            ("vpermwi128", 3) => w |= vd(v(0)) | vb(v(1)) | (v(2) & 31) << 16 | (v(2) >> 5) << 6,
            (_, 3) if is_vr(2) => w |= vd(v(0)) | va(v(1)) | vb(v(2)),
            (_, 3) => w |= vd(v(0)) | vb(v(1)) | (v(2) & 31) << 16, // vspltw128, vcfpsxws128, vupkd3d128
            (_, 2) if matches!(kinds[1], Operand::Simm(_)) => w |= vd(v(0)) | (v(1) & 31) << 16,
            (_, 2) => w |= vd(v(0)) | vb(v(1)),
            (m, 4) if m.starts_with("vsldoi") => w |= vd(v(0)) | va(v(1)) | vb(v(2)) | (v(3) & 15) << 6,
            (_, 4) if is_vr(3) => w |= vd(v(0)) | va(v(1)) | vb(v(2)) | (v(3) & 7) << 6, // vperm128
            (_, 4) => w |= vd(v(0)) | vb(v(1)) | (v(2) & 31) << 16 | (v(3) & 3) << 6, // vrlimi128, vpkd3d128
            _ => panic!("cannot encode {code}"),
        }
    }
    let back = decode(w, 0);
    assert_eq!(back.op, op, "encoder: {code} gave {w:#010x} = {back}");
    Some(w)
}

/// Replaces the instructions `llvm-mc` does not know by `.long` words (line numbers are kept).
fn substitute_encoded(src: &str) -> String {
    let mut out = String::new();
    for line in src.lines() {
        let (code, comment) = line.split_once('#').map_or((line, None), |(c, m)| (c, Some(m)));
        match encode_unknown(code) {
            Some(w) => {
                let _ = write!(out, "  .long {w:#010x}");
            }
            None => out.push_str(code),
        }
        if let Some(c) = comment {
            out.push('#');
            out.push_str(c);
        }
        out.push('\n');
    }
    out
}

/// `llvm-mc` wants bare register numbers: `r3`, `f1`, `v2`, `cr7` become `3`, `1`, `2`, `7`.
fn bare_registers(src: &str) -> String {
    let mut out = String::new();
    for line in src.lines() {
        let (code, comment) = line.split_once('#').map_or((line, ""), |(c, m)| (c, m));
        let mut tok = String::new();
        let flush = |tok: &mut String, out: &mut String| {
            let t: &str = tok;
            let digits = t
                .strip_prefix("cr")
                .or_else(|| t.strip_prefix(['r', 'f', 'v']));
            match digits {
                Some(d) if !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) => {
                    out.push_str(d)
                }
                _ => out.push_str(match t {
                    "xer" => "1",
                    "lr" => "8",
                    "ctr" => "9",
                    _ => t,
                }),
            }
            tok.clear();
        };
        for ch in code.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
                tok.push(ch);
            } else {
                flush(&mut tok, &mut out);
                out.push(ch);
            }
        }
        flush(&mut tok, &mut out);
        if line.contains('#') {
            out.push('#');
            out.push_str(comment);
        }
        out.push('\n');
    }
    out
}

fn run(cmd: &mut Command) -> (bool, String) {
    let o = cmd
        .output()
        .unwrap_or_else(|e| panic!("cannot run {cmd:?}: {e}"));
    let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&o.stderr));
    (o.status.success(), text)
}

/// Assembles the file, dropping tests llvm-mc rejects. Returns the code words, or an
/// error when the file as a whole cannot be assembled.
fn assemble(src: &str, tests: &mut [Test], dir: &Path) -> Result<Vec<u32>, String> {
    let mut lines: Vec<String> = bare_registers(&substitute_encoded(src)).lines().map(String::from).collect();
    let first = tests.first().map_or(lines.len(), |t| t.lines.0);
    for t in tests.iter().filter(|t| t.skip.is_some()) {
        lines[t.lines.0..=t.lines.1]
            .iter_mut()
            .for_each(String::clear);
    }
    let obj = dir.join("t.o");
    for _ in 0..4 {
        let text = lines.join("\n");
        let (ok, msg) = run(Command::new("sh").current_dir(dir).arg("-c").arg(format!(
            "printf '%s\\n' \"$0\" | llvm-mc -triple=powerpc64-unknown-linux-gnu -mcpu=pwr7 -filetype=obj -o {} 2>&1",
            obj.display()
        )).arg(&text));
        if ok && !msg.contains("error:") {
            break;
        }
        let bad: Vec<usize> = msg
            .lines()
            .filter_map(|l| {
                l.strip_prefix("<stdin>:")?
                    .split(':')
                    .next()?
                    .parse::<usize>()
                    .ok()
            })
            .map(|n| n - 1)
            .collect();
        if bad.is_empty() || bad.iter().any(|&n| n < first) {
            return Err(msg.lines().take(2).collect::<Vec<_>>().join(" | "));
        }
        for t in tests.iter_mut().filter(|t| {
            t.skip.is_none() && bad.iter().any(|&n| (t.lines.0..=t.lines.1).contains(&n))
        }) {
            t.skip = Some("llvm-mc cannot assemble".into());
            lines[t.lines.0..=t.lines.1]
                .iter_mut()
                .for_each(String::clear);
        }
    }
    // Link at BASE so the relocations (`lis`/`addi` of a label, `.long label`) are applied.
    let elf = dir.join("t.elf");
    let (ok, msg) = run(Command::new("ld.lld")
        .args(["-m", "elf64ppc", "-e", "0", &format!("-Ttext={BASE:#x}"), "-o"])
        .arg(&elf)
        .arg(&obj));
    if !ok {
        return Err(msg);
    }
    let bin = dir.join("t.bin");
    let (ok, msg) = run(Command::new("llvm-objcopy")
        .args(["-O", "binary", "-j", ".text"])
        .arg(&elf)
        .arg(&bin));
    if !ok {
        return Err(msg);
    }
    let bytes = std::fs::read(&bin).map_err(|e| e.to_string())?;
    let words: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_be_bytes(*c))
        .collect();
    let (ok, syms) = run(Command::new("llvm-nm").arg(&obj));
    if !ok {
        return Err(syms);
    }
    let addrs: BTreeMap<&str, u32> = syms
        .lines()
        .filter_map(|l| {
            let mut p = l.split_whitespace();
            let (a, _, n) = (p.next()?, p.next()?, p.next()?);
            Some((n, u32::from_str_radix(a, 16).ok()?))
        })
        .collect();
    for t in tests.iter_mut().filter(|t| t.skip.is_none()) {
        match addrs.get(t.name.as_str()) {
            Some(&a) => t.addr = BASE + a,
            None => t.skip = Some("label not assembled".into()),
        }
    }
    Ok(words)
}

fn is_vector(mnemonic: &str) -> bool {
    mnemonic.starts_with('v') || mnemonic.starts_with("lv") || mnemonic.starts_with("stv")
}

/// `[00010203, 04050607, 08090A0B, 0C0D0E0F]` as four C hex literals.
fn vector_words(v: &str) -> String {
    let words: Vec<String> = v
        .trim_matches(['[', ']'])
        .split(',')
        .map(|w| format!("0x{}u", w.trim().trim_start_matches("0x")))
        .collect();
    assert_eq!(words.len(), 4, "bad vector {v}");
    words.join(", ")
}

fn c_double(v: &str) -> (String, bool) {
    if v.starts_with("0x") {
        (format!("0x{:x}ull", parse_u64(v)), true)
    } else {
        (
            format!(
                "0x{:x}ull",
                v.parse::<f64>()
                    .unwrap_or_else(|_| panic!("bad float {v}"))
                    .to_bits()
            ),
            false,
        )
    }
}

const PRELUDE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include "ppc.h"

void rt_call_indirect(PPCContext *restrict c, uint32_t addr) { (void)c; printf("FAIL indirect call to %08x\n", addr); exit(1); }
void rt_unimplemented(PPCContext *restrict c, uint32_t addr, uint32_t word) { (void)c; printf("FAIL unimplemented %08x at %08x\n", word, addr); exit(1); }
/* Xenia's tests expect traps to fall through. */
void rt_trap(PPCContext *restrict c, uint32_t addr, uint32_t kind) { (void)c; (void)addr; (void)kind; }
void rt_syscall(PPCContext *restrict c, uint32_t addr) { (void)c; (void)addr; exit(1); }
void rt_privileged(PPCContext *restrict c, uint32_t addr, uint32_t insn) { (void)c; (void)addr; (void)insn; exit(1); }
uint64_t rt_mftb(PPCContext *restrict c) { (void)c; return 0; }

static PPCContext ctx;
static int npass, nfail;
__attribute__((unused)) static double bits_d(uint64_t u) { double d; memcpy(&d, &u, 8); return d; }
__attribute__((unused)) static uint64_t d_bits(double d) { uint64_t u; memcpy(&u, &d, 8); return u; }
static int bad;
__attribute__((unused)) static void chk_u(const char *t, const char *r, uint64_t got, uint64_t want) {
    if (got != want) { printf("FAIL %s: %s = %#llx, expected %#llx\n", t, r, (unsigned long long)got, (unsigned long long)want); bad = 1; }
}
__attribute__((unused)) static void chk_fd(const char *t, const char *r, double got, double want) {
    if (got != want) { printf("FAIL %s: %s = %.17g (%#llx), expected %.17g\n", t, r, got, (unsigned long long)d_bits(got), want); bad = 1; }
}
__attribute__((unused)) static void chk_mem(const char *t, uint32_t a, const uint8_t *want, int n) {
    for (int i = 0; i < n; i++)
        if (PPC_MEM(a)[i] != want[i]) {
            printf("FAIL %s: memory %08x+%d = %02x, expected %02x\n", t, a, i, PPC_MEM(a)[i], want[i]);
            bad = 1;
        }
}
/* A vector is four big-endian words w0..w3; word k lives in host lane 3 - k (spec section 5). */
__attribute__((unused)) static void set_v(int n, uint32_t w0, uint32_t w1, uint32_t w2, uint32_t w3) {
    ctx.v[n].u32[3] = w0; ctx.v[n].u32[2] = w1; ctx.v[n].u32[1] = w2; ctx.v[n].u32[0] = w3;
}
__attribute__((unused)) static void chk_v(const char *t, const char *r, int n, uint32_t w0, uint32_t w1, uint32_t w2, uint32_t w3) {
    const uint32_t *g = ctx.v[n].u32;
    if (g[3] != w0 || g[2] != w1 || g[1] != w2 || g[0] != w3) {
        printf("FAIL %s: %s = [%08x, %08x, %08x, %08x], expected [%08x, %08x, %08x, %08x]\n", t, r, g[3], g[2], g[1], g[0], w0, w1, w2, w3);
        bad = 1;
    }
}
static void begin(void) {
    memset(&ctx, 0, sizeof ctx);
    memset(PPC_MEM(0x10000000), 0, 0x10000);
    ctx.lr = 0xBCBCBCBC;
    bad = 0;
}
static void end(void) { if (bad) nfail++; else npass++; }
"#;

/// The C harness of the runnable tests of a file.
fn harness(tests: &[&Test], image: Option<&[u32]>) -> String {
    let mut c = String::from(PRELUDE);
    for t in tests {
        let _ = writeln!(c, "void f_{:08X}(PPCContext *restrict c);", t.addr);
    }
    c.push_str("int main(void) {\n    if (mmap((void *)(GUEST_BASE + 0x10000000ull), 0x10000, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0) == MAP_FAILED) { perror(\"mmap\"); return 2; }\n");
    if let Some(words) = image {
        // Jump tables are read from guest memory: map the code image where it was assembled.
        let bytes: Vec<String> = words.iter().flat_map(|w| w.to_be_bytes()).map(|b| b.to_string()).collect();
        let _ = writeln!(
            c,
            "    {{ static const uint8_t img[] = {{{}}}; if (mmap((void *)(GUEST_BASE + 0x{BASE:x}ull), 0x10000, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0) == MAP_FAILED) {{ perror(\"mmap image\"); return 2; }} memcpy(PPC_MEM(0x{BASE:x}u), img, sizeof img); }}",
            bytes.join(",")
        );
    }
    for t in tests {
        let _ = writeln!(c, "    begin();");
        for (a, bytes) in &t.mem_in {
            for (i, b) in bytes.iter().enumerate() {
                let _ = writeln!(c, "    *PPC_MEM(0x{:x}u) = {b};", a + i as u32);
            }
        }
        for (r, v) in &t.reg_in {
            if let Some(n) = r.strip_prefix('r') {
                let _ = writeln!(c, "    ctx.r[{n}] = 0x{:x}ull;", parse_u64(v));
            } else if let Some(n) = r.strip_prefix('v') {
                let _ = writeln!(c, "    set_v({n}, {});", vector_words(v));
            } else if let Some(n) = r.strip_prefix('f') {
                let _ = writeln!(c, "    ctx.f[{n}] = bits_d({});", c_double(v).0);
            } else if r == "cr" {
                let _ = writeln!(
                    c,
                    "    ppc_mtcrf(&ctx, 0xff, 0x{:x}u);",
                    parse_u64(v) as u32
                );
            } else {
                panic!("unknown input register {r}");
            }
        }
        let _ = writeln!(c, "    f_{:08X}(&ctx);", t.addr);
        let name = &t.name;
        for (r, v) in &t.reg_out {
            if let Some(n) = r.strip_prefix('r') {
                let _ = writeln!(
                    c,
                    "    chk_u(\"{name}\", \"{r}\", ctx.r[{n}], 0x{:x}ull);",
                    parse_u64(v)
                );
            } else if let Some(n) = r.strip_prefix('v') {
                let _ = writeln!(c, "    chk_v(\"{name}\", \"{r}\", {n}, {});", vector_words(v));
            } else if let Some(n) = r.strip_prefix('f') {
                let (lit, raw) = c_double(v);
                if raw {
                    let _ = writeln!(
                        c,
                        "    chk_u(\"{name}\", \"{r}\", d_bits(ctx.f[{n}]), {lit});"
                    );
                } else {
                    let _ = writeln!(
                        c,
                        "    chk_fd(\"{name}\", \"{r}\", ctx.f[{n}], bits_d({lit}));"
                    );
                }
            } else if r == "cr" {
                let _ = writeln!(
                    c,
                    "    chk_u(\"{name}\", \"cr\", ppc_mfcr(&ctx), 0x{:x}u);",
                    parse_u64(v) as u32
                );
            } else {
                panic!("unknown output register {r}");
            }
        }
        for (a, bytes) in &t.mem_out {
            let list: Vec<String> = bytes.iter().map(|b| b.to_string()).collect();
            let _ = writeln!(c, "    {{ static const uint8_t w[] = {{{}}}; chk_mem(\"{name}\", 0x{a:x}u, w, {}); }}", list.join(","), bytes.len());
        }
        c.push_str("    end();\n");
    }
    c.push_str("    printf(\"RESULT %d %d\\n\", npass, nfail);\n    return 0;\n}\n");
    c
}

fn run_file(path: &Path, work: &Path) -> FileResult {
    let mut res = FileResult::default();
    let src = std::fs::read_to_string(path).unwrap();
    let mut tests = parse_tests(&src);
    let words = match assemble(&src, &mut tests, work) {
        Ok(w) => w,
        Err(e) => {
            res.skip
                .insert(format!("file not assembled ({e})"), tests.len());
            return res;
        }
    };
    let img = Image::from_words(BASE, &words);
    let starts: Vec<u32> = tests
        .iter()
        .filter(|t| t.skip.is_none())
        .map(|t| t.addr)
        .collect();
    let an = analyse(&img, &starts);
    if an.functions.values().any(|f| !f.unresolved.is_empty()) {
        res.skip.insert("unresolved bctr".into(), starts.len());
        return res;
    }
    let mut c_text = String::new();
    let mut callees = Default::default();
    for t in tests.iter_mut().filter(|t| t.skip.is_none()) {
        let Some(f) = an.functions.get(&t.addr) else {
            res.fail += 1;
            res.details.push(format!("{}: no function found", t.name));
            t.skip = Some("analysis".into());
            continue;
        };
        let mut stats = Stats::default();
        let mut body = String::new();
        codegen::emit_function(&img, f, &mut body, &mut stats, &mut callees);
        if stats.unimplemented.is_empty() {
            c_text.push_str(&body);
            c_text.push('\n');
        } else {
            let names: Vec<&String> = stats.unimplemented.keys().collect();
            if names.iter().all(|n| is_vector(n)) {
                *res.skip.entry("vector instructions".into()).or_default() += 1;
            } else {
                res.fail += 1;
                res.details.push(format!(
                    "{}: unimplemented {}",
                    t.name,
                    names
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                ));
            }
            t.skip = Some("unimplemented".into());
        }
    }
    // Helper functions the tests call (not entry points themselves).
    for f in an.functions.values().filter(|f| !starts.contains(&f.begin)) {
        let mut stats = Stats::default();
        codegen::emit_function(&img, f, &mut c_text, &mut stats, &mut callees);
    }
    for t in tests.iter().filter(|t| {
        t.skip.as_deref().is_some_and(|s| {
            s.starts_with("vector") || s.starts_with("llvm-mc") || s.starts_with("label")
        })
    }) {
        *res.skip.entry(format!("{} ({})", t.skip.clone().unwrap(), t.name)).or_default() += 1;
    }
    let runnable: Vec<&Test> = tests.iter().filter(|t| t.skip.is_none()).collect();
    if runnable.is_empty() {
        return res;
    }
    let mut full = String::from("#include \"ppc.h\"\n\n");
    for t in &callees {
        let _ = writeln!(
            full,
            "void {}(PPCContext *restrict c);",
            codegen::func_name(*t)
        );
    }
    full.push_str(&c_text);
    let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
    let (gen_c, main_c, exe) = (
        work.join(format!("{stem}_gen.c")),
        work.join(format!("{stem}_main.c")),
        work.join(&stem),
    );
    std::fs::write(&gen_c, full).unwrap();
    let has_tables = an.functions.values().any(|f| !f.tables.is_empty());
    std::fs::write(&main_c, harness(&runnable, has_tables.then_some(&words[..]))).unwrap();
    let (ok, msg) = run(Command::new("clang")
        .args([
            "-std=c17",
            "-O1",
            "-Wall",
            "-Wextra",
            "-fno-strict-aliasing",
            "-fno-math-errno",
            "-march=x86-64-v2",
            "-I",
        ])
        .arg(workspace().join("crates/runtime/include"))
        .arg(&gen_c)
        .arg(&main_c)
        .arg("-o")
        .arg(&exe)
        .arg("-lm"));
    if !ok || !msg.is_empty() {
        res.fail += runnable.len();
        res.details.push(format!(
            "clang failed ({}): {}",
            gen_c.display(),
            msg.lines().take(6).collect::<Vec<_>>().join("\n    ")
        ));
        return res;
    }
    let (_, out) = run(&mut Command::new(&exe));
    let mut got_result = false;
    for l in out.lines() {
        if let Some(r) = l.strip_prefix("RESULT ") {
            let mut p = r.split(' ').map(|n| n.parse::<usize>().unwrap());
            res.pass += p.next().unwrap();
            res.fail += p.next().unwrap();
            got_result = true;
        } else {
            res.details.push(l.to_string());
        }
    }
    if !got_result {
        res.fail += runnable.len();
    }
    res
}

#[test]
#[ignore = "needs the Xenia tests: tools/xenia-tests/fetch.sh"]
fn xenia_instruction_tests() {
    let root = std::env::var_os("XENIA_TESTS")
        .map_or_else(|| workspace().join("target/xenia-tests"), PathBuf::from);
    let dir = root.join(TESTING);
    assert!(
        dir.is_dir(),
        "{} not found: run tools/xenia-tests/fetch.sh",
        dir.display()
    );
    let filter = std::env::var("XENIA_FILTER").unwrap_or_default();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy();
            n.ends_with(".s")
                && (n.starts_with("instr_") || n.starts_with("seq_"))
                && n.contains(&filter)
        })
        .collect();
    files.sort();
    let work = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("xenia");
    std::fs::create_dir_all(&work).unwrap();
    let (mut pass, mut fail, mut skip) = (0, 0, 0);
    let mut skipped_by: BTreeMap<String, usize> = BTreeMap::new();
    for f in &files {
        // One scratch directory per file keeps object files apart.
        let wd = work.join(f.file_stem().unwrap());
        std::fs::create_dir_all(&wd).unwrap();
        let r = run_file(f, &wd);
        let n: usize = r.skip.values().sum();
        pass += r.pass;
        fail += r.fail;
        skip += n;
        for (k, v) in &r.skip {
            *skipped_by.entry(k.clone()).or_default() += v;
        }
        let name = f.file_name().unwrap().to_string_lossy();
        if r.fail > 0 {
            println!("{name}: {} pass, {} fail, {n} skip", r.pass, r.fail);
            for d in &r.details {
                println!("    {d}");
            }
        }
    }
    println!(
        "TOTAL: {pass} pass, {fail} fail, {skip} skip ({} files)",
        files.len()
    );
    for (k, v) in &skipped_by {
        println!("    skipped: {v} x {k}");
    }
    assert_eq!(fail, 0, "{fail} Xenia test(s) failed");
}
