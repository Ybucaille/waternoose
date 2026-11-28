//! Word to [`Insn`]: opcode lookup, flags and typed operands.

use crate::lookup::lookup;
use crate::opcode::{Form, Opcode};

/// One decoded operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand {
    /// General purpose register `r0..r31`.
    Gpr(u8),
    /// `rA|0` operand: the value 0 (not `r0`) when the field is 0.
    Gpr0(u8),
    /// Floating point register `f0..f31`.
    Fpr(u8),
    /// Vector register `v0..v127` (VMX128 uses all 128).
    Vr(u8),
    /// Condition register field `cr0..cr7`.
    Cr(u8),
    /// Condition register bit `0..31`.
    CrBit(u8),
    /// Sign-extended immediate.
    Simm(i32),
    /// Unsigned immediate or small field (shift, mask bound, BO, BI, TO...).
    Uimm(u32),
    /// Absolute branch target address.
    Target(u32),
    /// Special purpose (or time base) register number.
    Spr(u16),
    /// `disp(base)`; when `ra0` is set a base field of 0 means the value 0.
    Mem { base: u8, disp: i32, ra0: bool },
}

/// A decoded instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    /// Address the word was fetched from.
    pub addr: u32,
    /// The raw instruction word.
    pub word: u32,
    pub op: Opcode,
    /// Record bit: updates CR0 (CR6 for vector compares).
    pub rc: bool,
    /// Overflow enable (`addo` and friends).
    pub oe: bool,
    /// Absolute address (branches).
    pub aa: bool,
    /// Link: the branch stores the return address in LR.
    pub lk: bool,
    ops: [Operand; 5],
    n: u8,
}

impl Insn {
    /// The operands, in assembly order.
    pub fn operands(&self) -> &[Operand] {
        &self.ops[..self.n as usize]
    }
    /// True unless the word is not a known instruction.
    pub fn is_valid(&self) -> bool {
        self.op != Opcode::Invalid
    }
    /// Primary opcode, bits 0..5 (IBM numbering) of the word.
    pub fn primary(&self) -> u32 {
        self.word >> 26
    }
}

macro_rules! o {
    ($($x:expr),*) => {{
        let v: &[Operand] = &[$($x),*];
        let mut a = [Operand::Uimm(0); 5];
        a[..v.len()].copy_from_slice(v);
        (a, v.len() as u8)
    }};
}

fn sext(v: u32, bits: u32) -> i32 {
    ((v << (32 - bits)) as i32) >> (32 - bits)
}

/// Decodes one instruction word fetched at `addr`. Never panics; words that
/// are not instructions give [`Opcode::Invalid`].
pub fn decode(word: u32, addr: u32) -> Insn {
    use Operand::*;
    let op = lookup(word);
    let w = word;
    let mut insn = Insn { addr, word, op, rc: false, oe: false, aa: false, lk: false, ops: [Uimm(0); 5], n: 0 };
    if op == Opcode::Invalid {
        return insn;
    }
    for f in op.flags().chars() {
        match f {
            'R' => insn.rc = w & 1 != 0,
            'O' => insn.oe = (w >> 10) & 1 != 0,
            'F' => insn.rc = true,
            'V' => insn.rc = (w >> 10) & 1 != 0,
            'W' => insn.rc = (w >> 6) & 1 != 0,
            'A' => insn.aa = (w >> 1) & 1 != 0,
            'L' => insn.lk = w & 1 != 0,
            _ => {}
        }
    }
    let rt = ((w >> 21) & 31) as u8;
    let ra = ((w >> 16) & 31) as u8;
    let rb = ((w >> 11) & 31) as u8;
    let rc5 = ((w >> 6) & 31) as u8;
    let crfd = ((w >> 23) & 7) as u8;
    let d16 = i32::from(w as u16 as i16);
    let d14 = i32::from((w & 0xfffc) as u16 as i16);
    let vd128 = ((w >> 21) & 31) as u8 | ((((w >> 2) & 3) as u8) << 5);
    let va128 = ((w >> 16) & 31) as u8 | ((((w >> 5) & 1) as u8) << 5) | ((((w >> 10) & 1) as u8) << 6);
    let vb128 = ((w >> 11) & 31) as u8 | (((w & 3) as u8) << 5);
    let mb5 = (w >> 6) & 31;
    let me5 = (w >> 1) & 31;
    let sh6 = u32::from(rb) | (((w >> 1) & 1) << 5);
    let mb6 = ((w >> 6) & 31) | (((w >> 5) & 1) << 5);
    let spr = (u16::from(ra) | (u16::from(rb) << 5)) & 0x3ff;

    let (ops, n) = match op.form() {
        Form::NoOps => o![],
        Form::Sync => o![Uimm((w >> 21) & 3)],
        Form::Sc => o![Uimm((w >> 5) & 0x7f)],
        Form::DArith => {
            let a = if matches!(op, Opcode::Addi | Opcode::Addis) { Gpr0(ra) } else { Gpr(ra) };
            o![Gpr(rt), a, Simm(d16)]
        }
        Form::DLogic => o![Gpr(ra), Gpr(rt), Uimm(w & 0xffff)],
        Form::DCmpi => o![Cr(crfd), Uimm((w >> 21) & 1), Gpr(ra), Simm(d16)],
        Form::DCmpli => o![Cr(crfd), Uimm((w >> 21) & 1), Gpr(ra), Uimm(w & 0xffff)],
        Form::DTrap => o![Uimm(u32::from(rt)), Gpr(ra), Simm(d16)],
        Form::DMem => o![Gpr(rt), Mem { base: ra, disp: d16, ra0: true }],
        Form::DMemU => o![Gpr(rt), Mem { base: ra, disp: d16, ra0: false }],
        Form::DFMem => o![Fpr(rt), Mem { base: ra, disp: d16, ra0: true }],
        Form::DFMemU => o![Fpr(rt), Mem { base: ra, disp: d16, ra0: false }],
        Form::DsMem => o![Gpr(rt), Mem { base: ra, disp: d14, ra0: true }],
        Form::DsMemU => o![Gpr(rt), Mem { base: ra, disp: d14, ra0: false }],
        Form::XIdx => o![Gpr(rt), Gpr0(ra), Gpr(rb)],
        Form::XIdxU => o![Gpr(rt), Gpr(ra), Gpr(rb)],
        Form::XFIdx => o![Fpr(rt), Gpr0(ra), Gpr(rb)],
        Form::XFIdxU => o![Fpr(rt), Gpr(ra), Gpr(rb)],
        Form::XVIdx => o![Vr(rt), Gpr0(ra), Gpr(rb)],
        Form::XSwi => o![Gpr(rt), Gpr0(ra), Uimm(u32::from(rb))],
        Form::XLogic => o![Gpr(ra), Gpr(rt), Gpr(rb)],
        Form::XUnary => o![Gpr(ra), Gpr(rt)],
        Form::XSrawi => o![Gpr(ra), Gpr(rt), Uimm(u32::from(rb))],
        Form::XSradi => o![Gpr(ra), Gpr(rt), Uimm(sh6)],
        Form::XCmp => o![Cr(crfd), Uimm((w >> 21) & 1), Gpr(ra), Gpr(rb)],
        Form::XTrap => o![Uimm(u32::from(rt)), Gpr(ra), Gpr(rb)],
        Form::XCache => o![Gpr0(ra), Gpr(rb)],
        Form::XRt => o![Gpr(rt)],
        Form::XRsL => o![Gpr(rt), Uimm((w >> 16) & 1)],
        Form::XCrfd => o![Cr(crfd)],
        Form::MfSpr => o![Gpr(rt), Spr(spr)],
        Form::MtSpr => o![Spr(spr), Gpr(rt)],
        Form::MtCrf => o![Uimm((w >> 12) & 0xff), Gpr(rt)],
        Form::XoBin => o![Gpr(rt), Gpr(ra), Gpr(rb)],
        Form::XoUn => o![Gpr(rt), Gpr(ra)],
        Form::Rlw => o![Gpr(ra), Gpr(rt), Uimm(u32::from(rb)), Uimm(mb5), Uimm(me5)],
        Form::Rlwn => o![Gpr(ra), Gpr(rt), Gpr(rb), Uimm(mb5), Uimm(me5)],
        Form::Rld => o![Gpr(ra), Gpr(rt), Uimm(sh6), Uimm(mb6)],
        Form::Rldc => o![Gpr(ra), Gpr(rt), Gpr(rb), Uimm(mb6)],
        Form::BrI => {
            let li = sext(w & 0x03ff_fffc, 26);
            let t = if insn.aa { li as u32 } else { addr.wrapping_add(li as u32) };
            o![Target(t)]
        }
        Form::BrB => {
            let t = if insn.aa { d14 as u32 } else { addr.wrapping_add(d14 as u32) };
            o![Uimm(u32::from(rt)), Uimm(u32::from(ra)), Target(t)]
        }
        Form::BrLr => o![Uimm(u32::from(rt)), Uimm(u32::from(ra))],
        Form::CrLogic => o![CrBit(rt), CrBit(ra), CrBit(rb)],
        Form::Mcrf => o![Cr(crfd), Cr((ra >> 2) & 7)],
        Form::FArith => o![Fpr(rt), Fpr(ra), Fpr(rb)],
        Form::FMul => o![Fpr(rt), Fpr(ra), Fpr(rc5)],
        Form::FFused => o![Fpr(rt), Fpr(ra), Fpr(rc5), Fpr(rb)],
        Form::FUnary => o![Fpr(rt), Fpr(rb)],
        Form::FCmp => o![Cr(crfd), Fpr(ra), Fpr(rb)],
        Form::FRt => o![Fpr(rt)],
        Form::Mtfsf => o![Uimm((w >> 17) & 0xff), Fpr(rb)],
        Form::Mtfsfi => o![Cr(crfd), Uimm((w >> 12) & 0xf)],
        Form::Mtfsb => o![CrBit(rt)],
        Form::Mcrfs => o![Cr(crfd), Cr((ra >> 2) & 7)],
        Form::VBin | Form::VCmp => o![Vr(rt), Vr(ra), Vr(rb)],
        Form::VUnary => o![Vr(rt), Vr(rb)],
        Form::VUimm => o![Vr(rt), Vr(rb), Uimm(u32::from(ra))],
        Form::VSimm => o![Vr(rt), Simm(sext(u32::from(ra), 5))],
        Form::VRd => o![Vr(rt)],
        Form::VRb => o![Vr(rb)],
        Form::VFour => o![Vr(rt), Vr(ra), Vr(rb), Vr(rc5)],
        Form::VFourAcb => o![Vr(rt), Vr(ra), Vr(rc5), Vr(rb)],
        Form::VSldoi => o![Vr(rt), Vr(ra), Vr(rb), Uimm((w >> 6) & 0xf)],
        Form::V128Idx => o![Vr(vd128), Gpr0(ra), Gpr(rb)],
        Form::V128Bin => o![Vr(vd128), Vr(va128), Vr(vb128)],
        Form::V128Un => o![Vr(vd128), Vr(vb128)],
        Form::V128Perm => o![Vr(vd128), Vr(va128), Vr(vb128), Vr(((w >> 6) & 7) as u8)],
        Form::V128Sldoi => o![Vr(vd128), Vr(va128), Vr(vb128), Uimm((w >> 6) & 0xf)],
        Form::V128Uimm => o![Vr(vd128), Vr(vb128), Uimm(u32::from(ra))],
        Form::V128Simm => o![Vr(vd128), Simm(sext(u32::from(ra), 5))],
        Form::V128Imm => o![Vr(vd128), Vr(vb128), Uimm(u32::from(ra)), Uimm((w >> 6) & 3)],
        Form::V128Pw => o![Vr(vd128), Vr(vb128), Uimm(u32::from(ra) | (((w >> 6) & 7) << 5))],
    };
    insn.ops = ops;
    insn.n = n;
    insn
}
