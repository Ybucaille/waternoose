//! C emission (design spec sections 3, 4, 6 and 12).
//!
//! Every guest instruction becomes a few C statements over `PPCContext *c`
//! (see `crates/runtime/include/ppc.h`). Instructions not handled here are
//! emitted as `rt_unimplemented(c, addr, word)` and counted in [`Stats`].

use crate::analyse::{bo_always, falls_through, branch_target, Function};
use crate::Image;
use ppc::{decode, Insn, Opcode, Operand};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// Counters filled while emitting.
#[derive(Debug, Default)]
pub struct Stats {
    /// Instructions emitted.
    pub insns: u64,
    /// Instructions replaced by `rt_unimplemented`, by mnemonic.
    pub unimplemented: BTreeMap<String, u64>,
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

struct Em<'a> {
    out: &'a mut String,
    f: &'a Function,
    labels: BTreeSet<u32>,
    callees: &'a mut BTreeSet<u32>,
}

macro_rules! w {
    ($s:expr, $($a:tt)*) => {{ let _ = writeln!($s.out, $($a)*); }};
}

/// Emits `f` as a C function into `out`. Called and tail-called functions are
/// added to `callees` (the caller declares them).
pub fn emit_function(img: &Image, f: &Function, out: &mut String, stats: &mut Stats, callees: &mut BTreeSet<u32>) {
    let insns: Vec<Insn> = f.addrs.iter().map(|&a| decode(img.word(a).unwrap_or(0), a)).collect();
    let in_body = |a: u32| f.addrs.binary_search(&a).is_ok();
    let labels = insns
        .iter()
        .filter(|i| matches!(i.op, Opcode::B | Opcode::Bc) && !i.lk)
        .filter_map(branch_target)
        .filter(|&t| in_body(t))
        .collect();
    let mut em = Em { out, f, labels, callees };
    w!(em, "void {}(PPCContext *restrict c) {{", func_name(f.begin));
    w!(em, "    (void)c;");
    for (k, insn) in insns.iter().enumerate() {
        let a = insn.addr;
        if em.labels.contains(&a) {
            w!(em, "L_{a:08X}:;");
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
}

fn mnemonic(insn: &Insn) -> String {
    format!("{}{}", insn.op.mnemonic(), if insn.oe { "o" } else { "" })
}

impl Em<'_> {
    fn tail_call(&mut self, t: u32) -> String {
        self.callees.insert(t);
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

    /// Writes `rd = expr` and updates CR0 for record forms. `cmp32` compares
    /// the low word instead of the whole register.
    fn set(&mut self, rd: Operand, expr: &str, rc: bool, cmp32: bool) {
        let d = Self::reg(rd);
        if rc {
            let cast = if cmp32 { "int32_t" } else { "int64_t" };
            w!(self, "    {{ uint64_t t = {expr}; {d} = t; ppc_cr0(c, ({cast})t); }}");
        } else {
            w!(self, "    {d} = {expr};");
        }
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
        // Full 64-bit sum (for the update register) and the 32-bit access address.
        let (full, base_reg) = if idx {
            let (Operand::Gpr0(ra) | Operand::Gpr(ra), Operand::Gpr(rb)) = (ops[1], ops[2]) else { return false };
            let a = if ra == 0 && matches!(ops[1], Operand::Gpr0(_)) { "0".to_string() } else { gpr(ra) };
            (format!("{a} + {}", gpr(rb)), ra)
        } else {
            let Operand::Mem { base, disp, ra0 } = ops[1] else { return false };
            let a = if ra0 && base == 0 { "0".to_string() } else { gpr(base) };
            (format!("{a} + {}", u64lit(i64::from(disp))), base)
        };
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

    /// Translates one instruction; false means "not supported".
    fn insn(&mut self, insn: &Insn, in_body: &dyn Fn(u32) -> bool) -> bool {
        use Opcode::*;
        if self.branch(insn, in_body) || self.memory(insn) {
            return true;
        }
        let ops = insn.operands();
        let rc = insn.rc;
        if insn.oe {
            return false;
        }
        let r = |i: usize| Self::reg(ops[i]);
        let imm = |i: usize| Self::imm(ops[i]);
        match insn.op {
            Add => self.set(ops[0], &format!("{} + {}", r(1), r(2)), rc, false),
            Addi | Addis => {
                let v = if insn.op == Addi { imm(2) } else { imm(2) << 16 };
                if matches!(ops[1], Operand::Gpr0(0)) {
                    self.set(ops[0], &u64lit(v), false, false)
                } else {
                    self.set(ops[0], &format!("{} + {}", r(1), u64lit(v)), false, false)
                }
            }
            Addc => self.set(ops[0], &format!("ppc_addc(c, {}, {})", r(1), r(2)), rc, false),
            Adde => self.set(ops[0], &format!("ppc_adde(c, {}, {})", r(1), r(2)), rc, false),
            Addze => self.set(ops[0], &format!("ppc_adde(c, {}, 0)", r(1)), rc, false),
            Addme => self.set(ops[0], &format!("ppc_adde(c, {}, ~0ull)", r(1)), rc, false),
            Addic | AddicRc => {
                self.set(ops[0], &format!("ppc_addc(c, {}, {})", r(1), u64lit(imm(2))), rc, false)
            }
            Subf => self.set(ops[0], &format!("{} - {}", r(2), r(1)), rc, false),
            Subfc => self.set(ops[0], &format!("ppc_subfc(c, {}, {})", r(1), r(2)), rc, false),
            Subfe => self.set(ops[0], &format!("ppc_adde(c, ~{}, {})", r(1), r(2)), rc, false),
            Subfze => self.set(ops[0], &format!("ppc_adde(c, ~{}, 0)", r(1)), rc, false),
            Subfme => self.set(ops[0], &format!("ppc_adde(c, ~{}, ~0ull)", r(1)), rc, false),
            Subfic => self.set(ops[0], &format!("ppc_subfc(c, {}, {})", r(1), u64lit(imm(2))), false, false),
            Neg => self.set(ops[0], &format!("0 - {}", r(1)), rc, false),
            Mulli => self.set(ops[0], &format!("(uint64_t)((int64_t){} * {}ll)", r(1), imm(2)), false, false),
            Mullw => self.set(
                ops[0],
                &format!("(uint64_t)((int64_t)(int32_t){} * (int64_t)(int32_t){})", r(1), r(2)),
                rc,
                false,
            ),
            Mulhw => self.set(
                ops[0],
                &format!("(uint64_t)(uint32_t)((uint64_t)((int64_t)(int32_t){} * (int64_t)(int32_t){}) >> 32)", r(1), r(2)),
                rc,
                true,
            ),
            Mulhwu => self.set(
                ops[0],
                &format!("(uint64_t)(uint32_t)(((uint64_t)(uint32_t){} * (uint64_t)(uint32_t){}) >> 32)", r(1), r(2)),
                rc,
                true,
            ),
            Mulld => self.set(ops[0], &format!("{} * {}", r(1), r(2)), rc, false),
            Mulhd => self.set(ops[0], &format!("(uint64_t)(((__int128)(int64_t){} * (int64_t){}) >> 64)", r(1), r(2)), rc, false),
            Mulhdu => self.set(
                ops[0],
                &format!("(uint64_t)(((unsigned __int128){} * {}) >> 64)", r(1), r(2)),
                rc,
                false,
            ),
            Divw => self.set(ops[0], &format!("ppc_divw({}, {})", r(1), r(2)), rc, true),
            Divwu => self.set(ops[0], &format!("ppc_divwu({}, {})", r(1), r(2)), rc, true),
            Divd => self.set(ops[0], &format!("ppc_divd({}, {})", r(1), r(2)), rc, false),
            Divdu => self.set(ops[0], &format!("ppc_divdu({}, {})", r(1), r(2)), rc, false),
            And => self.set(ops[0], &format!("{} & {}", r(1), r(2)), rc, false),
            Andc => self.set(ops[0], &format!("{} & ~{}", r(1), r(2)), rc, false),
            Or => {
                // `or rN,rN,rN` is a priority hint (nop).
                if ops[0] == ops[1] && ops[1] == ops[2] && !rc {
                    w!(self, "    // nop hint");
                } else {
                    self.set(ops[0], &format!("{} | {}", r(1), r(2)), rc, false)
                }
            }
            Orc => self.set(ops[0], &format!("{} | ~{}", r(1), r(2)), rc, false),
            Xor => self.set(ops[0], &format!("{} ^ {}", r(1), r(2)), rc, false),
            Nor => self.set(ops[0], &format!("~({} | {})", r(1), r(2)), rc, false),
            Nand => self.set(ops[0], &format!("~({} & {})", r(1), r(2)), rc, false),
            Eqv => self.set(ops[0], &format!("~({} ^ {})", r(1), r(2)), rc, false),
            Ori => self.set(ops[0], &format!("{} | 0x{:x}ull", r(1), imm(2)), false, false),
            Oris => self.set(ops[0], &format!("{} | 0x{:x}ull", r(1), imm(2) << 16), false, false),
            Xori => self.set(ops[0], &format!("{} ^ 0x{:x}ull", r(1), imm(2)), false, false),
            Xoris => self.set(ops[0], &format!("{} ^ 0x{:x}ull", r(1), imm(2) << 16), false, false),
            AndiRc => self.set(ops[0], &format!("{} & 0x{:x}ull", r(1), imm(2)), true, false),
            AndisRc => self.set(ops[0], &format!("{} & 0x{:x}ull", r(1), imm(2) << 16), true, false),
            Extsb => self.set(ops[0], &format!("(uint64_t)(int64_t)(int8_t){}", r(1)), rc, false),
            Extsh => self.set(ops[0], &format!("(uint64_t)(int64_t)(int16_t){}", r(1)), rc, false),
            Extsw => self.set(ops[0], &format!("(uint64_t)(int64_t)(int32_t){}", r(1)), rc, false),
            Cntlzw => {
                self.set(ops[0], &format!("(uint32_t){0} ? (uint64_t)__builtin_clz((uint32_t){0}) : 32ull", r(1)), rc, false)
            }
            Cntlzd => self.set(ops[0], &format!("{0} ? (uint64_t)__builtin_clzll({0}) : 64ull", r(1)), rc, false),
            Slw => self.set(ops[0], &format!("ppc_slw({}, {})", r(1), r(2)), rc, false),
            Srw => self.set(ops[0], &format!("ppc_srw({}, {})", r(1), r(2)), rc, false),
            Sraw => self.set(ops[0], &format!("ppc_sraw(c, {}, {})", r(1), r(2)), rc, false),
            Srawi => self.set(ops[0], &format!("ppc_sraw(c, {}, {})", r(1), imm(2)), rc, false),
            Sld => self.set(ops[0], &format!("ppc_sld({}, {})", r(1), r(2)), rc, false),
            Srd => self.set(ops[0], &format!("ppc_srd({}, {})", r(1), r(2)), rc, false),
            Srad => self.set(ops[0], &format!("ppc_srad(c, {}, {})", r(1), r(2)), rc, false),
            Sradi => self.set(ops[0], &format!("ppc_srad(c, {}, {})", r(1), imm(2)), rc, false),
            Rlwinm | Rlwimi | Rlwnm => {
                let (mb, me) = (imm(3) as u32, imm(4) as u32);
                let m = mask64(mb + 32, me + 32);
                let sh = if insn.op == Rlwnm { format!("({} & 31)", r(2)) } else { imm(2).to_string() };
                let rot = format!("ppc_rotl32({}, {sh})", r(1));
                if insn.op == Rlwimi {
                    let d = r(0);
                    self.set(ops[0], &format!("({rot} & 0x{m:x}ull) | ({d} & 0x{:x}ull)", !m), rc, false)
                } else {
                    self.set(ops[0], &format!("{rot} & 0x{m:x}ull"), rc, false)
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
                    self.set(ops[0], &format!("({rot} & 0x{m:x}ull) | ({d} & 0x{:x}ull)", !m), rc, false)
                } else {
                    self.set(ops[0], &format!("{rot} & 0x{m:x}ull"), rc, false)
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
            Dcbt | Dcbtst | Dcbf | Dcbst | Icbi | Isync | Eieio => w!(self, "    // no-op"),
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

/// Emits `funcs` as C files: `(file name, contents)` pairs. Each file includes
/// `ppc.h` and declares what it calls; `function_table.c` lists
/// `(address, function)` pairs for the runtime's indirect call table.
pub fn emit_files(img: &Image, funcs: &[&Function], stats: &mut Stats) -> Vec<(String, String)> {
    let mut files = Vec::new();
    for (n, chunk) in funcs.chunks(FUNCS_PER_FILE).enumerate() {
        let mut body = String::new();
        let mut callees = BTreeSet::new();
        for f in chunk {
            emit_function(img, f, &mut body, stats, &mut callees);
            body.push('\n');
        }
        let mut text = String::from("#include \"ppc.h\"\n\n");
        for t in &callees {
            let _ = writeln!(text, "void {}(PPCContext *restrict c);", func_name(*t));
        }
        text.push('\n');
        text.push_str(&body);
        files.push((format!("recomp_{n:04}.c"), text));
    }
    let mut t = String::from("#include \"ppc.h\"\n\n");
    for f in funcs {
        let _ = writeln!(t, "void {}(PPCContext *restrict c);", func_name(f.begin));
    }
    t.push_str("\nconst struct { uint32_t addr; PPCFunc *fn; } recomp_function_table[] = {\n");
    for f in funcs {
        let _ = writeln!(t, "    {{ 0x{:08X}u, {} }},", f.begin, func_name(f.begin));
    }
    t.push_str("    { 0, 0 }\n};\n");
    files.push(("function_table.c".into(), t));
    files
}
