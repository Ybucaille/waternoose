//! C emission (design spec sections 3, 4, 6 and 12).
//!
//! Every guest instruction becomes a few C statements over `PPCContext *c`
//! (see `crates/runtime/include/ppc.h`). Instructions not handled here are
//! emitted as `rt_unimplemented(c, addr, word)` and counted in [`Stats`].

use crate::analyse::{bo_always, falls_through, branch_target, Function};
use crate::setjmp::{self, JmpFuncs};
use crate::Image;
use ppc::{decode, Insn, Opcode, Operand};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

mod vmx;

/// Counters filled while emitting.
#[derive(Debug, Default)]
pub struct Stats {
    /// Instructions emitted.
    pub insns: u64,
    /// Instructions replaced by `rt_unimplemented`, by mnemonic.
    pub unimplemented: BTreeMap<String, u64>,
    /// The CRT `setjmp` / `longjmp` found by `emit_files` (spec section 13).
    pub jmp: JmpFuncs,
}

/// Name of the C function of the guest function at `addr`.
pub fn func_name(addr: u32) -> String {
    format!("f_{addr:08X}")
}

fn gpr(n: u8) -> String {
    format!("c->r[{n}]")
}

fn u64lit(v: i64) -> String {
    format!("0x{:x}ull", v as u64)
}

/// PowerPC `MASK(mb, me)` (IBM bit numbering, 64 bits).
fn mask64(mb: u32, me: u32) -> u64 {
    let a = !0u64 >> mb;
    let b = !0u64 << (63 - me);
    if mb <= me {
        a & b
    } else {
        a | b
    }
}

/// MXCSR mode the generated code knows to be live (spec section 7).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mx {
    /// Function entry, a label (other paths may arrive in another mode), after a call.
    Unknown,
    /// Denormals kept, rounding from FPSCR[RN]: scalar FPU instructions.
    Fpu,
    /// Denormals flushed, round to nearest: VMX floating point.
    Vmx,
}

struct Em<'a> {
    out: &'a mut String,
    f: &'a Function,
    labels: BTreeSet<u32>,
    callees: &'a mut BTreeSet<u32>,
    mx: Mx,
    jmp: &'a JmpFuncs,
    /// The function expands a `setjmp` call: its C frame must stay alive, so no `musttail`.
    has_setjmp: bool,
}

macro_rules! w {
    ($s:expr, $($a:tt)*) => {{ let _ = writeln!($s.out, $($a)*); }};
}

/// Emits `f` as a C function into `out`. Called and tail-called functions are
/// added to `callees` (the caller declares them).
pub fn emit_function(img: &Image, f: &Function, out: &mut String, stats: &mut Stats, callees: &mut BTreeSet<u32>) {
    emit_function_with(img, f, out, stats, callees, &JmpFuncs::default());
}

/// [`emit_function`] knowing where the CRT `setjmp` and `longjmp` are (spec section 13): a call to `setjmp`
/// is expanded in place, and `longjmp` is emitted as `f_<addr>_body` behind a wrapper named `f_<addr>`.
pub fn emit_function_with(
    img: &Image,
    f: &Function,
    out: &mut String,
    stats: &mut Stats,
    callees: &mut BTreeSet<u32>,
    jmp: &JmpFuncs,
) {
    let insns: Vec<Insn> = f.addrs.iter().map(|&a| decode(img.word(a).unwrap_or(0), a)).collect();
    let in_body = |a: u32| f.addrs.binary_search(&a).is_ok();
    let labels = insns
        .iter()
        .filter(|i| matches!(i.op, Opcode::B | Opcode::Bc) && !i.lk)
        .filter_map(branch_target)
        .chain(f.tables.values().flatten().copied())
        .filter(|&t| in_body(t))
        .collect();
    let has_setjmp = insns.iter().any(|i| matches!(i.op, Opcode::B | Opcode::Bc) && i.lk && branch_target(i).is_some_and(|t| jmp.setjmp.contains(&t)));
    let mut em = Em { out, f, labels, callees, mx: Mx::Unknown, jmp, has_setjmp };
    let is_longjmp = jmp.longjmp.contains(&f.begin);
    let name = if is_longjmp { format!("{}_body", func_name(f.begin)) } else { func_name(f.begin) };
    w!(em, "void {name}(PPCContext *restrict c) {{");
    w!(em, "    (void)c;");
    for (k, insn) in insns.iter().enumerate() {
        let a = insn.addr;
        if em.labels.contains(&a) {
            w!(em, "L_{a:08X}:;");
            em.mx = Mx::Unknown;
        }
        w!(em, "    // {a:08x}: {insn}");
        stats.insns += 1;
        if !em.insn(insn, &in_body) {
            *stats.unimplemented.entry(mnemonic(insn)).or_default() += 1;
            w!(em, "    rt_unimplemented(c, 0x{a:08X}u, 0x{:08X}u);", insn.word);
        }
        let next = a.wrapping_add(4);
        if falls_through(insn) && insns.get(k + 1).is_none_or(|n| n.addr != next) {
            if next >= f.end || next < f.begin {
                let tc = em.tail_call(next);
                w!(em, "    {tc}");
            } else {
                let word = img.word(next).unwrap_or(0);
                w!(em, "    rt_unimplemented(c, 0x{next:08X}u, 0x{word:08X}u);");
            }
        }
    }
    w!(em, "}}");
    if is_longjmp {
        // The body restores the guest registers and sets r3; then the host stack follows the guest's.
        w!(em, "\nvoid {}(PPCContext *restrict c) {{", func_name(f.begin));
        w!(em, "    uint32_t jb = (uint32_t)c->r[3];");
        w!(em, "    {name}(c);");
        w!(em, "    rt_longjmp(jb);");
        w!(em, "}}");
    }
}

fn mnemonic(insn: &Insn) -> String {
    format!("{}{}", insn.op.mnemonic(), if insn.oe { "o" } else { "" })
}

impl Em<'_> {
    fn tail_call(&mut self, t: u32) -> String {
        self.callees.insert(t);
        if self.has_setjmp {
            return format!("{}(c); return;", func_name(t));
        }
        format!("__attribute__((musttail)) return {}(c);", func_name(t))
    }

    fn reg(o: Operand) -> String {
        match o {
            Operand::Gpr(n) => gpr(n),
            Operand::Gpr0(0) => "0".into(),
            Operand::Gpr0(n) => gpr(n),
            _ => unreachable!("not a register operand"),
        }
    }

    fn imm(o: Operand) -> i64 {
        match o {
            Operand::Simm(v) => i64::from(v),
            Operand::Uimm(v) => i64::from(v),
            Operand::Target(v) => i64::from(v),
            Operand::Spr(v) => i64::from(v),
            Operand::Cr(v) | Operand::CrBit(v) => i64::from(v),
            _ => unreachable!("not an immediate operand"),
        }
    }

    /// Writes `rd = expr` and updates CR0 for record forms. CR0 looks at the low
    /// word only, as Xenia and XenonRecomp do (settled by Xenia's `andis.` tests).
    fn set(&mut self, rd: Operand, expr: &str, rc: bool) {
        let d = Self::reg(rd);
        if rc {
            w!(self, "    {{ uint64_t t = {expr}; {d} = t; ppc_cr0(c, (int32_t)t); }}");
        } else {
            w!(self, "    {d} = {expr};");
        }
    }

    /// Full 64-bit effective address expression (needed for the update register) and the
    /// base register number of a load/store operand list (`ops[1..]`).
    fn address(ops: &[Operand], idx: bool) -> Option<(String, u8)> {
        if idx {
            let (Operand::Gpr0(ra) | Operand::Gpr(ra), Operand::Gpr(rb)) = (ops[1], ops[2]) else { return None };
            let a = if ra == 0 && matches!(ops[1], Operand::Gpr0(_)) { "0".to_string() } else { gpr(ra) };
            Some((format!("{a} + {}", gpr(rb)), ra))
        } else {
            let Operand::Mem { base, disp, ra0 } = ops[1] else { return None };
            let a = if ra0 && base == 0 { "0".to_string() } else { gpr(base) };
            Some((format!("{a} + {}", u64lit(i64::from(disp))), base))
        }
    }

    /// Reservation instructions and load/store multiple. Returns false when `insn` is not one.
    fn atomic(&mut self, insn: &Insn) -> bool {
        use Opcode::*;
        let ops = insn.operands();
        if !matches!(insn.op, Lwarx | Ldarx | Stwcx | Stdcx | Lmw | Stmw) {
            return false;
        }
        let Operand::Gpr(rt) = ops[0] else { return false };
        match insn.op {
            Lwarx | Ldarx | Stwcx | Stdcx => {
                let Some((full, _)) = Self::address(ops, true) else { return false };
                let ea = format!("(uint32_t)({full})");
                match insn.op {
                    Lwarx => w!(self, "    {} = ppc_lwarx(c, {ea});", gpr(rt)),
                    Ldarx => w!(self, "    {} = ppc_ldarx(c, {ea});", gpr(rt)),
                    Stwcx => w!(self, "    ppc_stwcx(c, {ea}, (uint32_t){});", gpr(rt)),
                    _ => w!(self, "    ppc_stdcx(c, {ea}, {});", gpr(rt)),
                }
            }
            Lmw | Stmw => {
                let Some((full, _)) = Self::address(ops, false) else { return false };
                w!(self, "    {{ uint32_t ea = (uint32_t)({full});");
                for n in rt..32 {
                    let off = 4 * u32::from(n - rt);
                    if insn.op == Lmw {
                        w!(self, "      {} = PPC_LOAD_U32(ea + {off}u);", gpr(n));
                    } else {
                        w!(self, "      PPC_STORE_U32(ea + {off}u, (uint32_t){});", gpr(n));
                    }
                }
                w!(self, "    }}");
            }
            _ => return false,
        }
        true
    }

    /// Floating point loads and stores. Returns false when `insn` is not one.
    fn fmemory(&mut self, insn: &Insn) -> bool {
        use Opcode::*;
        let ops = insn.operands();
        // (is_store, update, indexed, double)
        let (store, upd, idx, dbl) = match insn.op {
            Lfs => (false, false, false, false),
            Lfsu => (false, true, false, false),
            Lfsx => (false, false, true, false),
            Lfsux => (false, true, true, false),
            Lfd => (false, false, false, true),
            Lfdu => (false, true, false, true),
            Lfdx => (false, false, true, true),
            Lfdux => (false, true, true, true),
            Stfs => (true, false, false, false),
            Stfsu => (true, true, false, false),
            Stfsx => (true, false, true, false),
            Stfsux => (true, true, true, false),
            Stfd => (true, false, false, true),
            Stfdu => (true, true, false, true),
            Stfdx => (true, false, true, true),
            Stfdux => (true, true, true, true),
            Stfiwx => (true, false, true, false),
            _ => return false,
        };
        let Operand::Fpr(rt) = ops[0] else { return false };
        let Some((full, base)) = Self::address(ops, idx) else { return false };
        if matches!(insn.op, Lfs | Lfsu | Lfsx | Lfsux | Stfs | Stfsu | Stfsx | Stfsux) {
            // Single <-> double conversions flush denormals under FTZ/DAZ.
            self.need(Mx::Fpu);
        }
        let f = format!("c->f[{rt}]");
        let upd_store = if upd { format!(" {} = ea;", gpr(base)) } else { String::new() };
        if store {
            let val = match (insn.op, dbl) {
                (Stfiwx, _) => format!("PPC_STORE_U32((uint32_t)ea, (uint32_t)ppc_fbits({f}));"),
                (_, true) => format!("PPC_STORE_U64((uint32_t)ea, ppc_fbits({f}));"),
                (_, false) => format!("PPC_STORE_U32((uint32_t)ea, ppc_stfs({f}));"),
            };
            w!(self, "    {{ uint64_t ea = {full}; {val}{upd_store} }}");
        } else {
            let val = if dbl { "ppc_fd(PPC_LOAD_U64((uint32_t)ea))" } else { "ppc_ldfs(PPC_LOAD_U32((uint32_t)ea))" };
            w!(self, "    {{ uint64_t ea = {full}; {f} = {val};{upd_store} }}");
        }
        true
    }

    /// Floating point arithmetic, conversions, compares and FPSCR access.
    fn fpu(&mut self, insn: &Insn) -> bool {
        use Opcode::*;
        if matches!(
            insn.op,
            Fadd | Fadds | Fsub | Fsubs | Fmul | Fmuls | Fdiv | Fdivs | Fmadd | Fmadds | Fmsub | Fmsubs | Fnmadd | Fnmadds
                | Fnmsub | Fnmsubs | Fsel | Frsp | Fsqrt | Fsqrts | Fres | Frsqrte | Fcfid | Fctiw | Fctiwz | Fctid | Fctidz
                | Fcmpu | Fcmpo
        ) {
            self.need(Mx::Fpu);
        }
        let ok = self.fpu_inner(insn);
        if matches!(insn.op, Mtfsf | Mtfsfi | Mtfsb0 | Mtfsb1) {
            // The rounding mode changed under whatever MXCSR mode was live.
            self.mx = Mx::Unknown;
        }
        ok
    }

    fn fpu_inner(&mut self, insn: &Insn) -> bool {
        use Opcode::*;
        let ops = insn.operands();
        let fr = |i: usize| match ops[i] {
            Operand::Fpr(n) => format!("c->f[{n}]"),
            _ => unreachable!("not a floating point register"),
        };
        let rc = insn.rc;
        let expr = match insn.op {
            Fadd => format!("{} + {}", fr(1), fr(2)),
            Fadds => format!("ppc_fs({} + {})", fr(1), fr(2)),
            Fsub => format!("{} - {}", fr(1), fr(2)),
            Fsubs => format!("ppc_fs({} - {})", fr(1), fr(2)),
            Fmul => format!("{} * {}", fr(1), fr(2)),
            Fmuls => format!("ppc_fs({} * {})", fr(1), fr(2)),
            Fdiv => format!("{} / {}", fr(1), fr(2)),
            Fdivs => format!("ppc_fs({} / {})", fr(1), fr(2)),
            // Fused forms are [frt, fra, frc, frb]: fra * frc +/- frb.
            Fmadd => format!("__builtin_fma({}, {}, {})", fr(1), fr(2), fr(3)),
            Fmadds => format!("ppc_fs(__builtin_fma({}, {}, {}))", fr(1), fr(2), fr(3)),
            Fmsub => format!("__builtin_fma({}, {}, -{})", fr(1), fr(2), fr(3)),
            Fmsubs => format!("ppc_fs(__builtin_fma({}, {}, -{}))", fr(1), fr(2), fr(3)),
            Fnmadd => format!("-__builtin_fma({}, {}, {})", fr(1), fr(2), fr(3)),
            Fnmadds => format!("ppc_fs(-__builtin_fma({}, {}, {}))", fr(1), fr(2), fr(3)),
            Fnmsub => format!("-__builtin_fma({}, {}, -{})", fr(1), fr(2), fr(3)),
            Fnmsubs => format!("ppc_fs(-__builtin_fma({}, {}, -{}))", fr(1), fr(2), fr(3)),
            Fsel => format!("{} >= 0.0 ? {} : {}", fr(1), fr(2), fr(3)),
            Fmr => fr(1),
            Fneg => format!("ppc_fd(ppc_fbits({}) ^ 0x8000000000000000ull)", fr(1)),
            Fabs => format!("ppc_fd(ppc_fbits({}) & 0x7fffffffffffffffull)", fr(1)),
            Fnabs => format!("ppc_fd(ppc_fbits({}) | 0x8000000000000000ull)", fr(1)),
            Frsp => format!("ppc_fs({})", fr(1)),
            Fsqrt => format!("__builtin_sqrt({})", fr(1)),
            Fsqrts => format!("ppc_fs(__builtin_sqrt({}))", fr(1)),
            // Estimates are exact for now (section 7).
            Fres => format!("ppc_fs(1.0 / {})", fr(1)),
            Frsqrte => format!("1.0 / __builtin_sqrt({})", fr(1)),
            Fcfid => format!("(double)(int64_t)ppc_fbits({})", fr(1)),
            Fctiw => format!("ppc_fd(ppc_fctiw_sat(__builtin_nearbyint({})))", fr(1)),
            Fctiwz => format!("ppc_fd(ppc_fctiw_sat(__builtin_trunc({})))", fr(1)),
            Fctid => format!("ppc_fd(ppc_fctid_sat(__builtin_nearbyint({})))", fr(1)),
            Fctidz => format!("ppc_fd(ppc_fctid_sat(__builtin_trunc({})))", fr(1)),
            Mffs => "ppc_fd((uint64_t)c->fpscr)".to_string(),
            Fcmpu | Fcmpo => {
                let Operand::Cr(f) = ops[0] else { return false };
                w!(self, "    ppc_fcmp(c, {f}, {}, {});", fr(1), fr(2));
                return true;
            }
            Mtfsf => {
                w!(self, "    ppc_mtfsf(c, 0x{:x}u, ppc_fbits({}));", Self::imm(ops[0]), fr(1));
                if rc {
                    w!(self, "    ppc_cr1(c);");
                }
                return true;
            }
            Mtfsfi => {
                w!(self, "    ppc_mtfsfi(c, {}, {});", Self::imm(ops[0]), Self::imm(ops[1]));
                if rc {
                    w!(self, "    ppc_cr1(c);");
                }
                return true;
            }
            Mtfsb0 | Mtfsb1 => {
                w!(self, "    ppc_mtfsb(c, {}, {});", Self::imm(ops[0]), u8::from(insn.op == Mtfsb1));
                if rc {
                    w!(self, "    ppc_cr1(c);");
                }
                return true;
            }
            Mcrfs => {
                w!(self, "    ppc_mcrfs(c, {}, {});", Self::imm(ops[0]), Self::imm(ops[1]));
                return true;
            }
            _ => return false,
        };
        let Operand::Fpr(d) = ops[0] else { return false };
        w!(self, "    c->f[{d}] = {expr};");
        if rc {
            w!(self, "    ppc_cr1(c);");
        }
        true
    }

    fn load(&mut self, rt: u8, ea: &str, upd: Option<(u8, &str)>, mac: &str, conv: &str) {
        let v = format!("{conv}({mac}({ea}))");
        match upd {
            None => w!(self, "    {} = {v};", gpr(rt)),
            Some((ra, full)) => {
                w!(self, "    {{ uint64_t ea = {full}; {} = {conv}({mac}((uint32_t)ea)); {} = ea; }}", gpr(rt), gpr(ra))
            }
        }
    }

    /// Dispatches loads and stores. Returns false when `insn` is not one.
    fn memory(&mut self, insn: &Insn) -> bool {
        use Opcode::*;
        let ops = insn.operands();
        // (is_store, update, indexed, macro suffix, conversion for loads)
        let (store, upd, idx, ty, conv): (bool, bool, bool, &str, &str) = match insn.op {
            Lbz => (false, false, false, "U8", "(uint64_t)"),
            Lbzu => (false, true, false, "U8", "(uint64_t)"),
            Lbzx => (false, false, true, "U8", "(uint64_t)"),
            Lbzux => (false, true, true, "U8", "(uint64_t)"),
            Lhz => (false, false, false, "U16", "(uint64_t)"),
            Lhzu => (false, true, false, "U16", "(uint64_t)"),
            Lhzx => (false, false, true, "U16", "(uint64_t)"),
            Lhzux => (false, true, true, "U16", "(uint64_t)"),
            Lha => (false, false, false, "U16", "(uint64_t)(int64_t)(int16_t)"),
            Lhau => (false, true, false, "U16", "(uint64_t)(int64_t)(int16_t)"),
            Lhax => (false, false, true, "U16", "(uint64_t)(int64_t)(int16_t)"),
            Lhaux => (false, true, true, "U16", "(uint64_t)(int64_t)(int16_t)"),
            Lwz => (false, false, false, "U32", "(uint64_t)"),
            Lwzu => (false, true, false, "U32", "(uint64_t)"),
            Lwzx => (false, false, true, "U32", "(uint64_t)"),
            Lwzux => (false, true, true, "U32", "(uint64_t)"),
            Lwa => (false, false, false, "U32", "(uint64_t)(int64_t)(int32_t)"),
            Lwax => (false, false, true, "U32", "(uint64_t)(int64_t)(int32_t)"),
            Lwaux => (false, true, true, "U32", "(uint64_t)(int64_t)(int32_t)"),
            Ld => (false, false, false, "U64", "(uint64_t)"),
            Ldu => (false, true, false, "U64", "(uint64_t)"),
            Ldx => (false, false, true, "U64", "(uint64_t)"),
            Ldux => (false, true, true, "U64", "(uint64_t)"),
            Lhbrx => (false, false, true, "U16_LE", "(uint64_t)"),
            Lwbrx => (false, false, true, "U32_LE", "(uint64_t)"),
            Ldbrx => (false, false, true, "U64_LE", "(uint64_t)"),
            Stb => (true, false, false, "U8", ""),
            Stbu => (true, true, false, "U8", ""),
            Stbx => (true, false, true, "U8", ""),
            Stbux => (true, true, true, "U8", ""),
            Sth => (true, false, false, "U16", ""),
            Sthu => (true, true, false, "U16", ""),
            Sthx => (true, false, true, "U16", ""),
            Sthux => (true, true, true, "U16", ""),
            Stw => (true, false, false, "U32", ""),
            Stwu => (true, true, false, "U32", ""),
            Stwx => (true, false, true, "U32", ""),
            Stwux => (true, true, true, "U32", ""),
            Std => (true, false, false, "U64", ""),
            Stdu => (true, true, false, "U64", ""),
            Stdx => (true, false, true, "U64", ""),
            Stdux => (true, true, true, "U64", ""),
            Sthbrx => (true, false, true, "U16_LE", ""),
            Stwbrx => (true, false, true, "U32_LE", ""),
            Stdbrx => (true, false, true, "U64_LE", ""),
            _ => return false,
        };
        let Operand::Gpr(rt) = ops[0] else { return false };
        let Some((full, base_reg)) = Self::address(ops, idx) else { return false };
        let width = ty;
        if store {
            let val = match width.trim_end_matches("_LE") {
                "U8" => format!("(uint8_t){}", gpr(rt)),
                "U16" => format!("(uint16_t){}", gpr(rt)),
                "U32" => format!("(uint32_t){}", gpr(rt)),
                _ => gpr(rt),
            };
            if upd {
                w!(self, "    {{ uint64_t ea = {full}; PPC_STORE_{width}((uint32_t)ea, {val}); {} = ea; }}", gpr(base_reg));
            } else {
                w!(self, "    PPC_STORE_{width}((uint32_t)({full}), {val});");
            }
        } else if upd {
            self.load(rt, "", Some((base_reg, &full)), &format!("PPC_LOAD_{width}"), conv);
        } else {
            self.load(rt, &format!("(uint32_t)({full})"), None, &format!("PPC_LOAD_{width}"), conv);
        }
        true
    }

    /// Condition of a `bc`-style branch: optional CTR decrement statement and
    /// the C condition (None = always).
    fn condition(bo: u32, bi: u32) -> (bool, Option<String>) {
        let mut parts = Vec::new();
        let dec = bo & 4 == 0;
        if dec {
            parts.push(format!("(uint32_t)c->ctr {} 0", if bo & 2 != 0 { "==" } else { "!=" }));
        }
        if bo & 0x10 == 0 {
            parts.push(format!("{}c->cr[{bi}]", if bo & 8 != 0 { "" } else { "!" }));
        }
        (dec, if parts.is_empty() { None } else { Some(parts.join(" && ")) })
    }

    /// `action` guarded by the branch condition.
    fn guarded(&mut self, bo: u32, bi: u32, action: &str) {
        let (dec, cond) = Self::condition(bo, bi);
        match (dec, cond) {
            (_, None) => w!(self, "    {action}"),
            (true, Some(cond)) => w!(self, "    {{ c->ctr--; if ({cond}) {{ {action} }} }}"),
            (false, Some(cond)) => w!(self, "    if ({cond}) {{ {action} }}"),
        }
    }

    fn branch(&mut self, insn: &Insn, in_body: &dyn Fn(u32) -> bool) -> bool {
        let ops = insn.operands();
        let next = insn.addr.wrapping_add(4);
        let bo = |o: Operand| Self::imm(o) as u32 & 0x1f;
        match insn.op {
            Opcode::B | Opcode::Bc => {
                let (cbo, bi, t) = if insn.op == Opcode::B {
                    (0x14, 0, Self::imm(ops[0]) as u32)
                } else {
                    (bo(ops[0]), Self::imm(ops[1]) as u32, Self::imm(ops[2]) as u32)
                };
                if self.jmp.setjmp.contains(&t) {
                    assert!(
                        insn.lk && insn.op == Opcode::B,
                        "{:08x}: setjmp reached by a tail call or a conditional branch, which cannot be expanded in place",
                        insn.addr
                    );
                    // The guest body fills the guest jmp_buf (r3 at entry) and returns 0; the host setjmp
                    // then records this C frame. A longjmp resumes after the host setjmp with the guest
                    // registers (r3 = the value) already restored by the guest longjmp body.
                    self.callees.insert(t);
                    w!(self, "    {{ uint32_t jb = (uint32_t)c->r[3]; c->lr = 0x{next:08X}u; {}(c);", func_name(t));
                    w!(self, "      if (setjmp(*(jmp_buf *)rt_setjmp_slot(jb))) {{ /* back from longjmp */ }} }}");
                    return true;
                }
                if insn.lk {
                    if insn.op == Opcode::Bc && t == next && bo_always(cbo) {
                        w!(self, "    c->lr = 0x{next:08X}u;");
                        return true;
                    }
                    self.callees.insert(t);
                    let call = format!("c->lr = 0x{next:08X}u; {}(c);", func_name(t));
                    self.guarded(cbo, bi, &call);
                } else if in_body(t) {
                    self.guarded(cbo, bi, &format!("goto L_{t:08X};"));
                } else if t >= self.f.begin && t < self.f.end {
                    // Target inside the range but not code: the walk stopped there.
                    return false;
                } else {
                    let tc = self.tail_call(t);
                    self.guarded(cbo, bi, &tc);
                }
                true
            }
            Opcode::Bclr => {
                let (cbo, bi) = (bo(ops[0]), Self::imm(ops[1]) as u32);
                if insn.lk {
                    let call = format!("{{ uint32_t t = (uint32_t)c->lr; c->lr = 0x{next:08X}u; rt_call_indirect(c, t); }}");
                    self.guarded(cbo, bi, &call);
                } else {
                    self.guarded(cbo, bi, "return;");
                }
                true
            }
            Opcode::Bcctr if !insn.lk && self.f.tables.contains_key(&insn.addr) => {
                // Jump table: switch on the target address CTR holds (the index register may no
                // longer be live); every entry is an internal label or a tail call.
                let targets: BTreeSet<u32> = self.f.tables[&insn.addr].iter().copied().collect();
                w!(self, "    switch ((uint32_t)c->ctr) {{");
                for t in targets {
                    if in_body(t) {
                        w!(self, "    case 0x{t:08X}u: goto L_{t:08X};");
                    } else {
                        let tc = self.tail_call(t);
                        w!(self, "    case 0x{t:08X}u: {tc}");
                    }
                }
                w!(self, "    default: rt_call_indirect(c, (uint32_t)c->ctr); return;");
                w!(self, "    }}");
                true
            }
            Opcode::Bcctr => {
                let (cbo, bi) = (bo(ops[0]) | 4, Self::imm(ops[1]) as u32);
                let action = if insn.lk {
                    format!("c->lr = 0x{next:08X}u; rt_call_indirect(c, (uint32_t)c->ctr);")
                } else {
                    "rt_call_indirect(c, (uint32_t)c->ctr); return;".to_string()
                };
                self.guarded(cbo, bi, &action);
                true
            }
            _ => false,
        }
    }

    /// XER[OV] of the `o` form of an arithmetic instruction, from its source registers.
    /// 64-bit forms use bit 0 of the full result, word forms the 32-bit range.
    fn overflow(op: Opcode, src: &[String]) -> Option<String> {
        use Opcode::*;
        let a = src.first()?;
        let b = src.get(1);
        // Signed addition x + y + cin overflows when the operands agree in sign and the sum does not.
        let add = |x: &str, y: &str, cin: &str| {
            format!("(uint8_t)((~({x} ^ {y}) & ({x} ^ ({x} + {y} + {cin}))) >> 63)")
        };
        Some(match op {
            Add => add(a, b?, "0"),
            Addc => add(a, b?, "0"),
            Adde => add(a, b?, "c->ca"),
            Addze => add(a, "0", "c->ca"),
            Addme => add(a, "~0ull", "c->ca"),
            Subf => add(&format!("~{a}"), b?, "1"),
            Subfc => add(&format!("~{a}"), b?, "1"),
            Subfe => add(&format!("~{a}"), b?, "c->ca"),
            Subfze => add(&format!("~{a}"), "0", "c->ca"),
            Subfme => add(&format!("~{a}"), "~0ull", "c->ca"),
            Neg => format!("({a} == 0x8000000000000000ull)"),
            Mulld => format!("__builtin_mul_overflow((int64_t){a}, (int64_t){}, &(int64_t){{0}})", b?),
            Mullw => format!(
                "((int64_t)(int32_t){a} * (int64_t)(int32_t){} != (int64_t)(int32_t)((int64_t)(int32_t){a} * (int64_t)(int32_t){}))",
                b?, b?
            ),
            Divw => format!("((int32_t){0} == 0 || ((int32_t){a} == INT32_MIN && (int32_t){0} == -1))", b?),
            Divwu => format!("((uint32_t){} == 0)", b?),
            Divd => format!("({0} == 0 || ((int64_t){a} == INT64_MIN && (int64_t){0} == -1))", b?),
            Divdu => format!("({} == 0)", b?),
            _ => return None,
        })
    }

    /// Switches MXCSR to `m` unless the generated code knows it is already there.
    fn need(&mut self, m: Mx) {
        if self.mx != m {
            match m {
                Mx::Vmx => w!(self, "    ppc_mxcsr_vmx();"),
                _ => w!(self, "    ppc_mxcsr_fpu(c);"),
            }
            self.mx = m;
        }
    }

    /// Translates one instruction; false means "not supported". A call (or anything that enters the
    /// runtime) leaves MXCSR unknown.
    fn insn(&mut self, insn: &Insn, in_body: &dyn Fn(u32) -> bool) -> bool {
        use Opcode::*;
        let ok = self.insn_inner(insn, in_body);
        let call = matches!(insn.op, B | Bc | Bclr | Bcctr) && insn.lk;
        if call || matches!(insn.op, Sc | Tw | Twi | Td | Tdi | Mfmsr | Mtmsr | Mtmsrd) || !ok {
            self.mx = Mx::Unknown;
        }
        ok
    }

    fn insn_inner(&mut self, insn: &Insn, in_body: &dyn Fn(u32) -> bool) -> bool {
        use Opcode::*;
        if self.branch(insn, in_body)
            || self.memory(insn)
            || self.atomic(insn)
            || self.fmemory(insn)
            || self.fpu(insn)
            || self.vmx(insn)
        {
            return true;
        }
        let ops = insn.operands();
        let rc = insn.rc;
        let r = |i: usize| Self::reg(ops[i]);
        let imm = |i: usize| Self::imm(ops[i]);
        if insn.oe {
            // Computed from the operands before the destination is written.
            let Some(ov) = Self::overflow(insn.op, &ops.iter().skip(1).map(|&o| Self::reg(o)).collect::<Vec<_>>()) else {
                return false;
            };
            w!(self, "    c->ov = {ov}; c->so |= c->ov;");
        }
        match insn.op {
            Add => self.set(ops[0], &format!("{} + {}", r(1), r(2)), rc),
            Addi | Addis => {
                let v = if insn.op == Addi { imm(2) } else { imm(2) << 16 };
                if matches!(ops[1], Operand::Gpr0(0)) {
                    self.set(ops[0], &u64lit(v), false)
                } else {
                    self.set(ops[0], &format!("{} + {}", r(1), u64lit(v)), false)
                }
            }
            Addc => self.set(ops[0], &format!("ppc_addc(c, {}, {})", r(1), r(2)), rc),
            Adde => self.set(ops[0], &format!("ppc_adde(c, {}, {})", r(1), r(2)), rc),
            Addze => self.set(ops[0], &format!("ppc_adde(c, {}, 0)", r(1)), rc),
            Addme => self.set(ops[0], &format!("ppc_adde(c, {}, ~0ull)", r(1)), rc),
            Addic | AddicRc => {
                self.set(ops[0], &format!("ppc_addc(c, {}, {})", r(1), u64lit(imm(2))), rc)
            }
            Subf => self.set(ops[0], &format!("{} - {}", r(2), r(1)), rc),
            Subfc => self.set(ops[0], &format!("ppc_subfc(c, {}, {})", r(1), r(2)), rc),
            Subfe => self.set(ops[0], &format!("ppc_adde(c, ~{}, {})", r(1), r(2)), rc),
            Subfze => self.set(ops[0], &format!("ppc_adde(c, ~{}, 0)", r(1)), rc),
            Subfme => self.set(ops[0], &format!("ppc_adde(c, ~{}, ~0ull)", r(1)), rc),
            Subfic => self.set(ops[0], &format!("ppc_subfc(c, {}, {})", r(1), u64lit(imm(2))), false),
            Neg => self.set(ops[0], &format!("0 - {}", r(1)), rc),
            Mulli => self.set(ops[0], &format!("(uint64_t)((int64_t){} * {}ll)", r(1), imm(2)), false),
            Mullw => self.set(
                ops[0],
                &format!("(uint64_t)((int64_t)(int32_t){} * (int64_t)(int32_t){})", r(1), r(2)),
                rc,
            ),
            Mulhw => self.set(
                ops[0],
                &format!("(uint64_t)(int64_t)(int32_t)((uint64_t)((int64_t)(int32_t){} * (int64_t)(int32_t){}) >> 32)", r(1), r(2)),
                rc,
            ),
            Mulhwu => self.set(
                ops[0],
                &format!("(uint64_t)(uint32_t)(((uint64_t)(uint32_t){} * (uint64_t)(uint32_t){}) >> 32)", r(1), r(2)),
                rc,
            ),
            Mulld => self.set(ops[0], &format!("{} * {}", r(1), r(2)), rc),
            Mulhd => self.set(ops[0], &format!("(uint64_t)(((__int128)(int64_t){} * (int64_t){}) >> 64)", r(1), r(2)), rc),
            Mulhdu => self.set(
                ops[0],
                &format!("(uint64_t)(((unsigned __int128){} * {}) >> 64)", r(1), r(2)),
                rc,
            ),
            Divw => self.set(ops[0], &format!("ppc_divw({}, {})", r(1), r(2)), rc),
            Divwu => self.set(ops[0], &format!("ppc_divwu({}, {})", r(1), r(2)), rc),
            Divd => self.set(ops[0], &format!("ppc_divd({}, {})", r(1), r(2)), rc),
            Divdu => self.set(ops[0], &format!("ppc_divdu({}, {})", r(1), r(2)), rc),
            And => self.set(ops[0], &format!("{} & {}", r(1), r(2)), rc),
            Andc => self.set(ops[0], &format!("{} & ~{}", r(1), r(2)), rc),
            Or => {
                // `or rN,rN,rN` is a priority hint (nop).
                if ops[0] == ops[1] && ops[1] == ops[2] && !rc {
                    w!(self, "    // nop hint");
                } else {
                    self.set(ops[0], &format!("{} | {}", r(1), r(2)), rc)
                }
            }
            Orc => self.set(ops[0], &format!("{} | ~{}", r(1), r(2)), rc),
            Xor => self.set(ops[0], &format!("{} ^ {}", r(1), r(2)), rc),
            Nor => self.set(ops[0], &format!("~({} | {})", r(1), r(2)), rc),
            Nand => self.set(ops[0], &format!("~({} & {})", r(1), r(2)), rc),
            Eqv => self.set(ops[0], &format!("~({} ^ {})", r(1), r(2)), rc),
            Ori => self.set(ops[0], &format!("{} | 0x{:x}ull", r(1), imm(2)), false),
            Oris => self.set(ops[0], &format!("{} | 0x{:x}ull", r(1), imm(2) << 16), false),
            Xori => self.set(ops[0], &format!("{} ^ 0x{:x}ull", r(1), imm(2)), false),
            Xoris => self.set(ops[0], &format!("{} ^ 0x{:x}ull", r(1), imm(2) << 16), false),
            AndiRc => self.set(ops[0], &format!("{} & 0x{:x}ull", r(1), imm(2)), true),
            AndisRc => self.set(ops[0], &format!("{} & 0x{:x}ull", r(1), imm(2) << 16), true),
            Extsb => self.set(ops[0], &format!("(uint64_t)(int64_t)(int8_t){}", r(1)), rc),
            Extsh => self.set(ops[0], &format!("(uint64_t)(int64_t)(int16_t){}", r(1)), rc),
            Extsw => self.set(ops[0], &format!("(uint64_t)(int64_t)(int32_t){}", r(1)), rc),
            Cntlzw => {
                self.set(ops[0], &format!("(uint32_t){0} ? (uint64_t)__builtin_clz((uint32_t){0}) : 32ull", r(1)), rc)
            }
            Cntlzd => self.set(ops[0], &format!("{0} ? (uint64_t)__builtin_clzll({0}) : 64ull", r(1)), rc),
            Slw => self.set(ops[0], &format!("ppc_slw({}, {})", r(1), r(2)), rc),
            Srw => self.set(ops[0], &format!("ppc_srw({}, {})", r(1), r(2)), rc),
            Sraw => self.set(ops[0], &format!("ppc_sraw(c, {}, {})", r(1), r(2)), rc),
            Srawi => self.set(ops[0], &format!("ppc_sraw(c, {}, {})", r(1), imm(2)), rc),
            Sld => self.set(ops[0], &format!("ppc_sld({}, {})", r(1), r(2)), rc),
            Srd => self.set(ops[0], &format!("ppc_srd({}, {})", r(1), r(2)), rc),
            Srad => self.set(ops[0], &format!("ppc_srad(c, {}, {})", r(1), r(2)), rc),
            Sradi => self.set(ops[0], &format!("ppc_srad(c, {}, {})", r(1), imm(2)), rc),
            Rlwinm | Rlwimi | Rlwnm => {
                let (mb, me) = (imm(3) as u32, imm(4) as u32);
                let m = mask64(mb + 32, me + 32);
                let sh = if insn.op == Rlwnm { format!("({} & 31)", r(2)) } else { imm(2).to_string() };
                let rot = format!("ppc_rotl32({}, {sh})", r(1));
                if insn.op == Rlwimi {
                    let d = r(0);
                    self.set(ops[0], &format!("({rot} & 0x{m:x}ull) | ({d} & 0x{:x}ull)", !m), rc)
                } else {
                    self.set(ops[0], &format!("{rot} & 0x{m:x}ull"), rc)
                }
            }
            Rldicl | Rldicr | Rldic | Rldimi | Rldcl | Rldcr => {
                let (sh_op, n) = (ops[2], imm(3) as u32);
                let (m, rot) = {
                    let amount = match (insn.op, sh_op) {
                        (Rldcl | Rldcr, _) => format!("({} & 63)", r(2)),
                        _ => imm(2).to_string(),
                    };
                    let sh = if matches!(insn.op, Rldcl | Rldcr) { 0 } else { imm(2) as u32 };
                    let m = match insn.op {
                        Rldicl | Rldcl => mask64(n, 63),
                        Rldicr | Rldcr => mask64(0, n),
                        _ => mask64(n, 63 - sh),
                    };
                    (m, format!("ppc_rotl64({}, {amount})", r(1)))
                };
                if insn.op == Rldimi {
                    let d = r(0);
                    self.set(ops[0], &format!("({rot} & 0x{m:x}ull) | ({d} & 0x{:x}ull)", !m), rc)
                } else {
                    self.set(ops[0], &format!("{rot} & 0x{m:x}ull"), rc)
                }
            }
            Cmp | Cmpl | Cmpi | Cmpli => {
                let (Operand::Cr(f), l) = (ops[0], imm(1) != 0) else { return false };
                let signed = matches!(insn.op, Cmp | Cmpi);
                let b = match ops[3] {
                    Operand::Gpr(_) => r(3),
                    _ if signed => u64lit(imm(3)),
                    _ => format!("0x{:x}ull", imm(3)),
                };
                let a = r(2);
                let (ta, tb, func) = match (signed, l) {
                    (true, true) => ("(int64_t)", "(int64_t)", "ppc_cmp_s"),
                    (true, false) => ("(int32_t)", "(int32_t)", "ppc_cmp_s"),
                    (false, true) => ("(uint64_t)", "(uint64_t)", "ppc_cmp_u"),
                    (false, false) => ("(uint32_t)", "(uint32_t)", "ppc_cmp_u"),
                };
                w!(self, "    {func}(c, {f}, {ta}{a}, {tb}{b});");
            }
            Crand | Crandc | Creqv | Crnand | Crnor | Cror | Crorc | Crxor => {
                let (d, a, b) = (imm(0), imm(1), imm(2));
                let (x, y) = (format!("c->cr[{a}]"), format!("c->cr[{b}]"));
                let e = match insn.op {
                    Crand => format!("{x} & {y}"),
                    Crandc => format!("{x} & !{y}"),
                    Creqv => format!("!({x} ^ {y})"),
                    Crnand => format!("!({x} & {y})"),
                    Crnor => format!("!({x} | {y})"),
                    Cror => format!("{x} | {y}"),
                    Crorc => format!("{x} | !{y}"),
                    _ => format!("{x} ^ {y}"),
                };
                w!(self, "    c->cr[{d}] = (uint8_t)({e});");
            }
            Mcrf => {
                let (d, s) = (imm(0), imm(1));
                w!(self, "    for (int i = 0; i < 4; i++) c->cr[{}] = c->cr[{}];", format!("{} + i", d * 4), format!("{} + i", s * 4));
            }
            Mcrxr => w!(self, "    ppc_mcrxr(c, {});", imm(0)),
            Mfcr => w!(self, "    {} = ppc_mfcr(c);", r(0)),
            Mtcrf => w!(self, "    ppc_mtcrf(c, 0x{:x}u, (uint32_t){});", imm(0), r(1)),
            Mfspr => match imm(1) {
                8 => w!(self, "    {} = c->lr;", r(0)),
                9 => w!(self, "    {} = c->ctr;", r(0)),
                1 => w!(self, "    {} = ppc_mfxer(c);", r(0)),
                _ => return false,
            },
            Mtspr => match imm(0) {
                8 => w!(self, "    c->lr = {};", r(1)),
                9 => w!(self, "    c->ctr = {};", r(1)),
                1 => w!(self, "    ppc_mtxer(c, {});", r(1)),
                _ => return false,
            },
            Mftb => match imm(1) {
                268 => w!(self, "    {} = rt_mftb(c);", r(0)),
                269 => w!(self, "    {} = rt_mftb(c) >> 32;", r(0)),
                _ => return false,
            },
            Dcbt | Dcbtst | Dcbf | Dcbst | Dcbi | Icbi | Isync | Eieio => w!(self, "    // no-op"),
            Sync => {
                if imm(0) == 1 {
                    w!(self, "    __atomic_signal_fence(__ATOMIC_SEQ_CST); // lwsync");
                } else {
                    w!(self, "    __atomic_thread_fence(__ATOMIC_SEQ_CST); // sync");
                }
            }
            Dcbz | Dcbz128 => {
                let size = if insn.op == Dcbz { 32 } else { 128 };
                let ea = match (ops[0], ops[1]) {
                    (Operand::Gpr0(0), b) => Self::reg(b),
                    (a, b) => format!("{} + {}", Self::reg(a), Self::reg(b)),
                };
                w!(self, "    ppc_dcbz({ea}, {size});");
            }
            Tw | Twi | Td | Tdi => {
                let to = imm(0);
                if to != 0 {
                    let wide = matches!(insn.op, Td | Tdi);
                    let b = match ops[2] {
                        Operand::Gpr(_) => r(2),
                        _ => u64lit(imm(2)),
                    };
                    let (ta, tu) = if wide { ("(int64_t)", "(uint64_t)") } else { ("(int32_t)", "(uint32_t)") };
                    if to == 31 {
                        w!(self, "    rt_trap(c, 0x{:08X}u, 0x{:08X}u);", insn.addr, insn.word);
                    } else {
                        let a = r(1);
                        w!(
                            self,
                            "    if (ppc_trap_cond({to}, {ta}{a}, {ta}{b}, {tu}{a}, {tu}{b})) rt_trap(c, 0x{:08X}u, 0x{:08X}u);",
                            insn.addr,
                            insn.word
                        );
                    }
                }
            }
            Sc => w!(self, "    rt_syscall(c, 0x{:08X}u);", insn.addr),
            Mfmsr | Mtmsr | Mtmsrd => w!(self, "    rt_privileged(c, 0x{:08X}u, 0x{:08X}u);", insn.addr, insn.word),
            _ => return false,
        }
        true
    }
}

/// Number of functions per emitted C file.
pub const FUNCS_PER_FILE: usize = 400;

/// Identifier-safe library stem: `xam.xex` becomes `xam`.
fn lib_stem(library: &str) -> String {
    let stem = library.split('.').next().unwrap_or(library);
    stem.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect()
}

/// Native implementation symbol of an import (kernel layer), declared weak.
fn native_name(library: &str, ordinal: u32) -> String {
    format!("{}_{ordinal:04x}", lib_stem(library))
}

/// Symbol under which a recompiled module exports its function with `ordinal`.
fn export_name(module: &str, ordinal: u32) -> String {
    format!("export_{module}_{ordinal:04x}")
}

/// Emits `funcs` as C files: `(file name, contents)` pairs. Each file includes
/// `ppc.h` and declares what it calls.
///
/// * `function_table.c`: `<module>_function_table`, the `(address, function)` pairs
///   (recompiled functions and import thunks) the runtime loads into its indirect call table.
/// * `imports.c` (when the module has imports): `f_<thunk>` for every function thunk and
///   `<module>_import_slots`, the slot / thunk list the loader fills (spec section 11).
/// * `exports.c` (when the module exports code): `export_<module>_<ordinal>` entry points.
pub fn emit_files(img: &Image, funcs: &[&Function], stats: &mut Stats) -> Vec<(String, String)> {
    let mut files = Vec::new();
    let mut all_callees = BTreeSet::new();
    let jmp = setjmp::find(img, funcs.iter().copied());
    stats.jmp = jmp.clone();
    for (n, chunk) in funcs.chunks(FUNCS_PER_FILE).enumerate() {
        let mut body = String::new();
        let mut callees = BTreeSet::new();
        for f in chunk {
            emit_function_with(img, f, &mut body, stats, &mut callees, &jmp);
            body.push('\n');
        }
        let mut text = String::from("#include \"ppc.h\"\n\n");
        for t in &callees {
            let _ = writeln!(text, "void {}(PPCContext *restrict c);", func_name(*t));
        }
        text.push('\n');
        text.push_str(&body);
        all_callees.extend(callees);
        files.push((format!("recomp_{n:04}.c"), text));
    }
    let module = &img.module;
    let thunks: Vec<_> = img.imports.iter().filter(|i| i.thunk).collect();
    if !img.imports.is_empty() {
        let mut t = String::from("#include \"ppc.h\"\n\n");
        let mut natives = BTreeSet::new();
        for i in &thunks {
            natives.insert((native_name(&i.library, i.ordinal), export_name(&lib_stem(&i.library), i.ordinal)));
        }
        for (n, e) in &natives {
            let _ = writeln!(t, "extern PPCFunc {n} __attribute__((weak));");
            let _ = writeln!(t, "extern PPCFunc {e} __attribute__((weak));");
        }
        t.push('\n');
        for i in &thunks {
            let (n, e) = (native_name(&i.library, i.ordinal), export_name(&lib_stem(&i.library), i.ordinal));
            let _ = writeln!(t, "void {}(PPCContext *restrict c) {{", func_name(i.addr));
            let _ = writeln!(t, "    if ({n}) {{ {n}(c); return; }}");
            let _ = writeln!(t, "    if ({e}) {{ {e}(c); return; }}");
            let _ = writeln!(t, "    rt_import_missing(c, \"{}\", 0x{:x}u);", i.library, i.ordinal);
            t.push_str("}\n\n");
        }
        let thunk_of: BTreeMap<(&str, u32), u32> =
            thunks.iter().map(|i| ((i.library.as_str(), i.ordinal), i.addr)).collect();
        let _ = writeln!(t, "const PPCImportSlot {module}_import_slots[] = {{");
        for i in img.imports.iter().filter(|i| !i.thunk) {
            let th = thunk_of.get(&(i.library.as_str(), i.ordinal)).copied().unwrap_or(0);
            let _ = writeln!(t, "    {{ 0x{:08X}u, 0x{th:08X}u, \"{}\", 0x{:x}u }},", i.addr, i.library, i.ordinal);
        }
        t.push_str("    { 0, 0, 0, 0 }\n};\n");
        files.push(("imports.c".into(), t));
    }
    let known: BTreeSet<u32> = funcs.iter().map(|f| f.begin).collect();
    // A function that falls through a call that never returns ends at padding, not at a function: the
    // tail call to that address needs a target, which reports the address if it is ever reached.
    let dead_ends: Vec<u32> =
        all_callees.iter().copied().filter(|a| !known.contains(a) && !thunks.iter().any(|i| i.addr == *a)).collect();
    if !dead_ends.is_empty() {
        let mut t = String::from("#include \"ppc.h\"\n\n");
        for a in &dead_ends {
            let word = img.word(*a).unwrap_or(0);
            let _ = writeln!(t, "void {}(PPCContext *restrict c) {{ rt_unimplemented(c, 0x{a:08X}u, 0x{word:08X}u); }}", func_name(*a));
        }
        files.push(("dead_ends.c".into(), t));
    }
    let exports: Vec<_> = img.exports.iter().filter(|(_, a)| known.contains(a)).collect();
    if !exports.is_empty() {
        let mut t = String::from("#include \"ppc.h\"\n\n");
        for &&(_, a) in &exports {
            let _ = writeln!(t, "void {}(PPCContext *restrict c);", func_name(a));
        }
        t.push('\n');
        for &&(o, a) in &exports {
            let _ = writeln!(t, "void {}(PPCContext *restrict c) {{ {}(c); }}", export_name(module, o), func_name(a));
        }
        files.push(("exports.c".into(), t));
    }
    let mut t = String::from("#include \"ppc.h\"\n\n");
    let entries: Vec<u32> = funcs.iter().map(|f| f.begin).chain(thunks.iter().map(|i| i.addr)).collect();
    for a in &entries {
        let _ = writeln!(t, "void {}(PPCContext *restrict c);", func_name(*a));
    }
    let _ = writeln!(t, "\nconst PPCFuncEntry {module}_function_table[] = {{");
    for a in &entries {
        let _ = writeln!(t, "    {{ 0x{a:08X}u, {} }},", func_name(*a));
    }
    t.push_str("    { 0, 0 }\n};\n");
    files.push(("function_table.c".into(), t));
    files
}
