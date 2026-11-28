//! VMX and VMX128 instructions (design spec sections 5 and 7).
//!
//! Every instruction becomes one statement over the `ppc_v*` helpers of `ppc.h`, which work on
//! the fully byte-reversed register layout. Floating point instructions first make sure MXCSR is
//! in the VMX mode (flush denormals, round to nearest).

use super::{Em, Mx};
use ppc::{Insn, Opcode, Operand};
use std::fmt::Write;

macro_rules! w {
    ($s:expr, $($a:tt)*) => {{ let _ = writeln!($s.out, $($a)*); }};
}

impl Em<'_> {
    /// Vector loads and stores, VSCR access, arithmetic, compares and permutes.
    /// Returns false when `insn` is not one (or not supported).
    pub(super) fn vmx(&mut self, insn: &Insn) -> bool {
        use Opcode::*;
        let ops = insn.operands();
        let vr = |i: usize| match ops[i] {
            Operand::Vr(n) => n,
            _ => unreachable!("not a vector register"),
        };
        let vi = |i: usize| format!("c->v[{}].i", vr(i));
        let vm = |i: usize| format!("c->v[{}].m", vr(i));
        let imm = |i: usize| Self::imm(ops[i]);
        let op = insn.op;

        // Loads and stores.
        let (store, helper) = match op {
            Lvx | Lvxl | Lvx128 | Lvxl128 | Lvebx | Lvehx | Lvewx | Lvewx128 => (false, "ppc_lvx"),
            Lvlx | Lvlxl | Lvlx128 | Lvlxl128 => (false, "ppc_lvlx"),
            Lvrx | Lvrxl | Lvrx128 | Lvrxl128 => (false, "ppc_lvrx"),
            Lvsl | Lvsl128 => (false, "ppc_lvsl"),
            Lvsr | Lvsr128 => (false, "ppc_lvsr"),
            Stvx | Stvxl | Stvx128 | Stvxl128 => (true, "ppc_stvx"),
            Stvebx => (true, "ppc_stvebx"),
            Stvehx => (true, "ppc_stvehx"),
            Stvewx | Stvewx128 => (true, "ppc_stvewx"),
            Stvlx | Stvlxl | Stvlx128 | Stvlxl128 => (true, "ppc_stvlx"),
            Stvrx | Stvrxl | Stvrx128 | Stvrxl128 => (true, "ppc_stvrx"),
            _ => (false, ""),
        };
        if !helper.is_empty() {
            let Some((full, _)) = Self::address(ops, true) else { return false };
            let ea = format!("(uint32_t)({full})");
            if store {
                w!(self, "    {helper}({ea}, {});", vi(0));
            } else {
                w!(self, "    {} = {helper}({ea});", vi(0));
            }
            return true;
        }
        match op {
            Mfvscr => {
                w!(self, "    {} = ppc_mfvscr(c);", vi(0));
                return true;
            }
            Mtvscr => {
                w!(self, "    ppc_mtvscr(c, {});", vi(0));
                return true;
            }
            _ => {}
        }

        // The mnemonic without the VMX128 suffix names the helper.
        let name = format!("ppc_{}", op.mnemonic().trim_end_matches("128"));
        let float = matches!(
            op,
            Vaddfp | Vaddfp128 | Vsubfp | Vsubfp128 | Vmulfp128 | Vmaxfp | Vmaxfp128 | Vminfp | Vminfp128 | Vmaddfp | Vmaddfp128
                | Vmaddcfp128 | Vnmsubfp | Vnmsubfp128 | Vmsum3fp128 | Vmsum4fp128 | Vcmpeqfp | Vcmpeqfp128 | Vcmpgefp
                | Vcmpgefp128 | Vcmpgtfp | Vcmpgtfp128 | Vcmpbfp | Vcmpbfp128 | Vrefp | Vrefp128 | Vrsqrtefp | Vrsqrtefp128
                | Vexptefp | Vexptefp128 | Vlogefp | Vlogefp128 | Vrfim | Vrfim128 | Vrfin | Vrfin128 | Vrfip | Vrfip128
                | Vrfiz | Vrfiz128 | Vcfsx | Vcfux | Vcsxwfp128 | Vcuxwfp128 | Vctsxs | Vctuxs | Vcfpsxws128 | Vcfpuxws128
        );
        let stmt: String = match op {
            // Logic: the 128 forms differ only in the register numbers.
            Vand | Vand128 => format!("{} = _mm_and_si128({}, {});", vi(0), vi(1), vi(2)),
            Vandc | Vandc128 => format!("{} = _mm_andnot_si128({}, {});", vi(0), vi(2), vi(1)),
            Vor | Vor128 => format!("{} = _mm_or_si128({}, {});", vi(0), vi(1), vi(2)),
            Vxor | Vxor128 if vr(1) == vr(2) => format!("{} = _mm_setzero_si128();", vi(0)),
            Vxor | Vxor128 => format!("{} = _mm_xor_si128({}, {});", vi(0), vi(1), vi(2)),
            Vnor | Vnor128 => format!("{} = _mm_xor_si128(_mm_or_si128({}, {}), _mm_set1_epi32(-1));", vi(0), vi(1), vi(2)),
            // Integer binary operations.
            Vaddubm | Vadduhm | Vadduwm | Vaddubs | Vadduhs | Vadduws | Vaddsbs | Vaddshs | Vaddsws | Vaddcuw | Vsububm
            | Vsubuhm | Vsubuwm | Vsububs | Vsubuhs | Vsubuws | Vsubsbs | Vsubshs | Vsubsws | Vsubcuw | Vavgub | Vavguh
            | Vavguw | Vavgsb | Vavgsh | Vavgsw | Vmaxub | Vmaxuh | Vmaxuw | Vmaxsb | Vmaxsh | Vmaxsw | Vminub | Vminuh
            | Vminuw | Vminsb | Vminsh | Vminsw | Vslb | Vslh | Vslw | Vslw128 | Vsrb | Vsrh | Vsrw | Vsrw128 | Vsrab | Vsrah
            | Vsraw | Vsraw128 | Vrlb | Vrlh | Vrlw | Vrlw128 | Vsl | Vsr | Vslo | Vslo128 | Vsro | Vsro128 | Vmulesb | Vmulesh
            | Vmuleub | Vmuleuh | Vmulosb | Vmulosh | Vmuloub | Vmulouh | Vmrghb | Vmrghh | Vmrghw | Vmrghw128 | Vmrglb
            | Vmrglh | Vmrglw | Vmrglw128 | Vpkuhum | Vpkuhum128 | Vpkuwum | Vpkuwum128 | Vpkshss | Vpkshss128 | Vpkshus
            | Vpkshus128 | Vpkswss | Vpkswss128 | Vpkswus | Vpkswus128 | Vpkuhus | Vpkuhus128 | Vpkuwus | Vpkuwus128 | Vpkpx
            | Vsum4ubs | Vsum4sbs | Vsum4shs | Vsum2sws | Vsumsws => {
                format!("{} = {name}({}, {});", vi(0), vi(1), vi(2))
            }
            // Integer compares, with CR6 for the record forms.
            Vcmpequb | Vcmpequh | Vcmpequw | Vcmpequw128 | Vcmpgtub | Vcmpgtuh | Vcmpgtuw | Vcmpgtsb | Vcmpgtsh | Vcmpgtsw => {
                let mut s = format!("{} = {name}({}, {});", vi(0), vi(1), vi(2));
                if insn.rc {
                    s.push_str(&format!(" ppc_vcr6(c, {});", vi(0)));
                }
                s
            }
            Vcmpeqfp | Vcmpeqfp128 | Vcmpgefp | Vcmpgefp128 | Vcmpgtfp | Vcmpgtfp128 => {
                let mut s = format!("{} = {name}({}, {});", vm(0), vm(1), vm(2));
                if insn.rc {
                    s.push_str(&format!(" ppc_vcr6(c, {});", vi(0)));
                }
                s
            }
            Vcmpbfp | Vcmpbfp128 => {
                let mut s = format!("{} = ppc_vcmpbfp({}, {});", vi(0), vm(1), vm(2));
                if insn.rc {
                    s.push_str(&format!(" ppc_vcr6_bfp(c, {});", vi(0)));
                }
                s
            }
            // Floating point binary operations.
            Vaddfp | Vaddfp128 | Vsubfp | Vsubfp128 | Vmaxfp | Vmaxfp128 | Vminfp | Vminfp128 | Vmulfp128 | Vmsum3fp128
            | Vmsum4fp128 => {
                format!("{} = {name}({}, {});", vm(0), vm(1), vm(2))
            }
            // [vD, vA, vC, vB]: vA * vC + vB.
            Vmaddfp | Vnmsubfp => format!("{} = {name}({}, {}, {});", vm(0), vm(1), vm(2), vm(3)),
            // vD is the third source: vA * vB + vD, vA * vD + vB, -(vA * vB - vD).
            Vmaddfp128 => format!("{} = ppc_vmaddfp({}, {}, {});", vm(0), vm(1), vm(2), vm(0)),
            Vmaddcfp128 => format!("{} = ppc_vmaddfp({}, {}, {});", vm(0), vm(1), vm(0), vm(2)),
            Vnmsubfp128 => format!("{} = ppc_vnmsubfp({}, {}, {});", vm(0), vm(1), vm(2), vm(0)),
            Vrefp | Vrefp128 | Vrsqrtefp | Vrsqrtefp128 | Vexptefp | Vexptefp128 | Vlogefp | Vlogefp128 | Vrfim | Vrfim128
            | Vrfin | Vrfin128 | Vrfip | Vrfip128 | Vrfiz | Vrfiz128 => format!("{} = {name}({});", vm(0), vm(1)),
            // Conversions with a power of two scale.
            Vcfsx | Vcsxwfp128 => format!("{} = ppc_vcfsx({}, {});", vm(0), vi(1), imm(2)),
            Vcfux | Vcuxwfp128 => format!("{} = ppc_vcfux({}, {});", vm(0), vi(1), imm(2)),
            Vctsxs | Vcfpsxws128 => format!("{} = ppc_vctsxs({}, {});", vi(0), vm(1), imm(2)),
            Vctuxs | Vcfpuxws128 => format!("{} = ppc_vctuxs({}, {});", vi(0), vm(1), imm(2)),
            // Three integer sources [vD, vA, vB, vC].
            Vperm | Vperm128 | Vsel | Vmhaddshs | Vmhraddshs | Vmladduhm | Vmsumubm | Vmsummbm | Vmsumuhm | Vmsumuhs
            | Vmsumshm | Vmsumshs => format!("{} = {name}({}, {}, {});", vi(0), vi(1), vi(2), vi(3)),
            // vsel128: vD is the selector.
            Vsel128 => format!("{} = ppc_vsel({}, {}, {});", vi(0), vi(1), vi(2), vi(0)),
            Vupkhsb | Vupklsb | Vupkhsh | Vupklsh | Vupkhpx | Vupklpx | Vupkhsb128 | Vupklsb128 => {
                // The halfword unpacks of VMX128 reuse the byte opcodes with 0x60 in the (unused) vA field.
                let w = insn.word;
                let va = ((w >> 16) & 31) | (((w >> 5) & 1) << 5) | (((w >> 10) & 1) << 6);
                let name = match op {
                    Vupkhsb128 if va == 0x60 => "ppc_vupkhsh".to_string(),
                    Vupklsb128 if va == 0x60 => "ppc_vupklsh".to_string(),
                    _ => name,
                };
                format!("{} = {name}({});", vi(0), vi(1))
            }
            Vspltb | Vsplth | Vspltw | Vspltw128 => format!("{} = {name}({}, {});", vi(0), vi(1), imm(2)),
            Vspltisb => format!("{} = _mm_set1_epi8((char){});", vi(0), imm(1)),
            Vspltish => format!("{} = _mm_set1_epi16((short){});", vi(0), imm(1)),
            Vspltisw | Vspltisw128 => format!("{} = _mm_set1_epi32({});", vi(0), imm(1)),
            Vsldoi | Vsldoi128 => {
                if imm(3) == 0 {
                    format!("{} = {};", vi(0), vi(1))
                } else {
                    format!("{} = ppc_vsldoi({}, {}, {});", vi(0), vi(1), vi(2), imm(3))
                }
            }
            Vpermwi128 => format!("{} = ppc_vpermwi({}, {});", vi(0), vi(1), imm(2)),
            Vrlimi128 => format!("{} = ppc_vrlimi({}, {}, {}, {});", vi(0), vi(0), vi(1), imm(2), imm(3)),
            Vpkd3d128 => format!("{} = ppc_vpkd3d({}, {}, {}, {}, {});", vi(0), vi(0), vi(1), imm(2) >> 2, imm(2) & 3, imm(3)),
            Vupkd3d128 => format!("{} = ppc_vupkd3d({}, {});", vi(0), vi(1), imm(2) >> 2),
            _ => return false,
        };
        if float {
            self.need(Mx::Vmx);
        }
        w!(self, "    {stmt}");
        true
    }
}
