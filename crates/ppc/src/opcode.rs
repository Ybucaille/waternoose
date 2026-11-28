//! The opcode enumeration, generated from `table.rs`.

/// Operand layout of an instruction (how the fields of the word map to operands).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    NoOps,
    Sync,
    Sc,
    // D / DS forms
    DArith,
    DLogic,
    DCmpi,
    DCmpli,
    DTrap,
    DMem,
    DMemU,
    DFMem,
    DFMemU,
    DsMem,
    DsMemU,
    // X-form loads and stores
    XIdx,
    XIdxU,
    XFIdx,
    XFIdxU,
    XVIdx,
    XSwi,
    // X-form ALU
    XLogic,
    XUnary,
    XSrawi,
    XSradi,
    XCmp,
    XTrap,
    XCache,
    XRt,
    XRsL,
    XCrfd,
    MfSpr,
    MtSpr,
    MtCrf,
    XoBin,
    XoUn,
    // Rotates
    Rlw,
    Rlwn,
    Rld,
    Rldc,
    // Branch and CR
    BrI,
    BrB,
    BrLr,
    CrLogic,
    Mcrf,
    // FPU
    FArith,
    FMul,
    FFused,
    FUnary,
    FCmp,
    FRt,
    Mtfsf,
    Mtfsfi,
    Mtfsb,
    Mcrfs,
    // VMX
    VBin,
    VUnary,
    VUimm,
    VSimm,
    VRd,
    VRb,
    VFour,
    VFourAcb,
    VSldoi,
    VCmp,
    // VMX128
    V128Idx,
    V128Bin,
    V128Un,
    V128Perm,
    V128Sldoi,
    V128Uimm,
    V128Simm,
    V128Imm,
    V128Pw,
}

macro_rules! opcodes {
    ($($v:ident, $m:literal, $f:ident, $fl:literal;)*) => {
        /// Every instruction known to the decoder. Variants carry no Rc, OE,
        /// AA or LK information: those are flags of [`Insn`](crate::Insn).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Opcode {
            /// Word that is not a known instruction.
            Invalid,
            $($v,)*
        }

        impl Opcode {
            /// Base mnemonic, without the `o`, `.`, `l` or `a` suffixes.
            pub fn mnemonic(self) -> &'static str {
                match self {
                    Opcode::Invalid => "?",
                    $(Opcode::$v => $m,)*
                }
            }
            pub(crate) fn form(self) -> Form {
                match self {
                    Opcode::Invalid => Form::NoOps,
                    $(Opcode::$v => Form::$f,)*
                }
            }
            pub(crate) fn flags(self) -> &'static str {
                match self {
                    Opcode::Invalid => "",
                    $(Opcode::$v => $fl,)*
                }
            }
            /// Every real opcode (all but `Invalid`).
            pub const ALL: &'static [Opcode] = &[$(Opcode::$v,)*];
        }
    };
}

include!("table.rs");
