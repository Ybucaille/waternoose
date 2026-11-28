//! Disassembly text with the common simplified mnemonics.

use crate::decode::{Insn, Operand};
use crate::opcode::Opcode as O;
use std::fmt::{self, Display, Formatter};

impl Display for Operand {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match *self {
            Operand::Gpr(n) => write!(f, "r{n}"),
            Operand::Gpr0(0) => write!(f, "0"),
            Operand::Gpr0(n) => write!(f, "r{n}"),
            Operand::Fpr(n) => write!(f, "f{n}"),
            Operand::Vr(n) => write!(f, "v{n}"),
            Operand::Cr(n) => write!(f, "cr{n}"),
            Operand::CrBit(n) => write!(f, "{n}"),
            Operand::Simm(v) => write!(f, "{v}"),
            Operand::Uimm(v) if v < 256 => write!(f, "{v}"),
            Operand::Uimm(v) => write!(f, "{v:#x}"),
            Operand::Target(t) => write!(f, "{t:#010x}"),
            Operand::Spr(n) => write!(f, "{n}"),
            Operand::Mem { base: 0, disp, ra0: true } => write!(f, "{disp}(0)"),
            Operand::Mem { base, disp, .. } => write!(f, "{disp}(r{base})"),
        }
    }
}

fn join(ops: &[Operand]) -> String {
    ops.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

fn with(name: &str, ops: &[Operand]) -> String {
    if ops.is_empty() {
        name.to_string()
    } else {
        format!("{name} {}", join(ops))
    }
}

/// `b<cond>[lr|ctr][l][a]` name for the unhinted BO values with a plain
/// condition test, plus the CR field of BI.
fn cond_branch(bo: u32, bi: u32, tail: &str, insn: &Insn) -> Option<(String, u32)> {
    let (cond, hint) = match bo {
        16 if tail != "ctr" => ("dnz", ""),
        18 if tail != "ctr" => ("dz", ""),
        4..=7 | 12..=15 => {
            let hint = match bo & 3 {
                0 => "",
                2 => "-",
                3 => "+",
                _ => return None,
            };
            let names = if bo < 8 { ["ge", "le", "ne", "ns"] } else { ["lt", "gt", "eq", "so"] };
            (names[(bi & 3) as usize], hint)
        }
        _ => return None,
    };
    let l = if insn.lk { "l" } else { "" };
    let a = if insn.aa { "a" } else { "" };
    Some((format!("b{cond}{tail}{l}{a}{hint}"), bi >> 2))
}

fn simplified(i: &Insn) -> Option<String> {
    use Operand::*;
    let o = i.operands();
    let dot = if i.rc { "." } else { "" };
    let u = |k: usize| match o[k] {
        Uimm(v) => v,
        _ => 0,
    };
    Some(match i.op {
        O::Addi if matches!(o[1], Gpr0(0)) => format!("li {}, {}", o[0], o[2]),
        O::Addis if matches!(o[1], Gpr0(0)) => format!("lis {}, {}", o[0], o[2]),
        O::Ori if i.word == 0x6000_0000 => "nop".to_string(),
        O::Or if o[1] == o[2] => format!("mr{dot} {}, {}", o[0], o[1]),
        O::Nor if o[1] == o[2] => format!("not{dot} {}, {}", o[0], o[1]),
        O::Bclr | O::Bcctr => {
            let (bo, bi) = (u(0), u(1));
            let (tail, base) = if i.op == O::Bclr { ("lr", "blr") } else { ("ctr", "bctr") };
            let l = if i.lk { "l" } else { "" };
            if bo == 20 {
                format!("{}{l}", if tail == "lr" { "blr" } else { base })
            } else {
                let (name, cr) = cond_branch(bo, bi, tail, i)?;
                if cr == 0 {
                    name
                } else {
                    format!("{name} cr{cr}")
                }
            }
        }
        O::Bc => {
            let (name, cr) = cond_branch(u(0), u(1), "", i)?;
            if cr == 0 || u(0) == 16 || u(0) == 18 {
                format!("{name} {}", o[2])
            } else {
                format!("{name} cr{cr}, {}", o[2])
            }
        }
        O::Mfspr => {
            let Spr(n) = o[1] else { return None };
            let name = match n {
                1 => "mfxer",
                8 => "mflr",
                9 => "mfctr",
                _ => return None,
            };
            format!("{name} {}", o[0])
        }
        O::Mtspr => {
            let Spr(n) = o[0] else { return None };
            let name = match n {
                1 => "mtxer",
                8 => "mtlr",
                9 => "mtctr",
                _ => return None,
            };
            format!("{name} {}", o[1])
        }
        O::Mftb => {
            let Spr(n) = o[1] else { return None };
            match n {
                268 => format!("mftb {}", o[0]),
                269 => format!("mftbu {}", o[0]),
                _ => return None,
            }
        }
        O::Mtmsr if u(1) == 0 => format!("mtmsr {}", o[0]),
        O::Mtcrf if u(0) == 0xff => format!("mtcr {}", o[1]),
        O::Cmpi | O::Cmpli | O::Cmp | O::Cmpl => {
            let name = match (i.op, u(1)) {
                (O::Cmpi, 0) => "cmpwi",
                (O::Cmpi, _) => "cmpdi",
                (O::Cmpli, 0) => "cmplwi",
                (O::Cmpli, _) => "cmpldi",
                (O::Cmp, 0) => "cmpw",
                (O::Cmp, _) => "cmpd",
                (_, 0) => "cmplw",
                _ => "cmpld",
            };
            if matches!(o[0], Cr(0)) {
                format!("{name} {}, {}", o[2], o[3])
            } else {
                format!("{name} {}, {}, {}", o[0], o[2], o[3])
            }
        }
        O::Tw if u(0) == 31 && matches!(o[1], Gpr(0)) && matches!(o[2], Gpr(0)) => "trap".to_string(),
        O::Sync => match u(0) {
            0 => "sync".to_string(),
            1 => "lwsync".to_string(),
            2 => "ptesync".to_string(),
            _ => return None,
        },
        O::Sc if u(0) == 0 => "sc".to_string(),
        O::Creqv if o[0] == o[1] && o[1] == o[2] => format!("crset {}", o[0]),
        O::Crxor if o[0] == o[1] && o[1] == o[2] => format!("crclr {}", o[0]),
        O::Cror if o[1] == o[2] => format!("crmove {}, {}", o[0], o[1]),
        O::Crnor if o[1] == o[2] => format!("crnot {}, {}", o[0], o[1]),
        O::Rlwinm => {
            let (sh, mb, me) = (u(2), u(3), u(4));
            if sh == 0 && me == 31 && mb > 0 {
                format!("clrlwi{dot} {}, {}, {mb}", o[0], o[1])
            } else if mb == 0 && me == 31 - sh && sh > 0 {
                format!("slwi{dot} {}, {}, {sh}", o[0], o[1])
            } else if me == 31 && sh == 32 - mb && mb > 0 {
                format!("srwi{dot} {}, {}, {mb}", o[0], o[1])
            } else if sh == 0 && mb == 0 && me < 31 {
                format!("clrrwi{dot} {}, {}, {}", o[0], o[1], 31 - me)
            } else if mb == 0 && me == 31 {
                format!("rotlwi{dot} {}, {}, {sh}", o[0], o[1])
            } else {
                return None;
            }
        }
        O::Rlwnm if u(3) == 0 && u(4) == 31 => format!("rotlw{dot} {}, {}, {}", o[0], o[1], o[2]),
        O::Rldicl => {
            let (sh, mb) = (u(2), u(3));
            if sh == 0 {
                format!("clrldi{dot} {}, {}, {mb}", o[0], o[1])
            } else if mb == 0 {
                format!("rotldi{dot} {}, {}, {sh}", o[0], o[1])
            } else if mb == 64 - sh {
                format!("srdi{dot} {}, {}, {mb}", o[0], o[1])
            } else {
                return None;
            }
        }
        O::Rldicr => {
            let (sh, me) = (u(2), u(3));
            if me == 63 - sh {
                format!("sldi{dot} {}, {}, {sh}", o[0], o[1])
            } else if sh == 0 {
                format!("clrrdi{dot} {}, {}, {}", o[0], o[1], 63 - me)
            } else {
                return None;
            }
        }
        _ => return None,
    })
}

impl Display for Insn {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.op == O::Invalid {
            return write!(f, ".long {:#010x}", self.word);
        }
        if let Some(s) = simplified(self) {
            return f.write_str(&s);
        }
        let mut name = self.op.mnemonic().to_string();
        if self.oe {
            name.push('o');
        }
        if self.rc {
            name.push('.');
        }
        if self.lk {
            name.push('l');
        }
        if self.aa {
            name.push('a');
        }
        f.write_str(&with(&name, self.operands()))
    }
}
