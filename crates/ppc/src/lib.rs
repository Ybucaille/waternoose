//! Decoder and disassembler for the Xbox 360 "Xenon" CPU: 64-bit PowerPC
//! (used in 32-bit address mode), the FPU, Altivec/VMX and the VMX128
//! extensions (128 vector registers).
//!
//! ```
//! let insn = ppc::decode(0x4e80_0020, 0x8200_0000);
//! assert_eq!(insn.to_string(), "blr");
//! ```
//!
//! The opcode tables follow the Xenia project (BSD-3-Clause), see
//! `THIRD_PARTY.md`; the decoder and the printer are original code.

mod decode;
mod display;
mod lookup;
mod opcode;

pub use decode::{decode, Insn, Operand};
pub use opcode::Opcode;
