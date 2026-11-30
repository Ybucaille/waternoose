//! Finds the CRT's `setjmp` and `longjmp` in a module (spec section 13).
//!
//! Both are leaf-like routines that move the non-volatile state to / from a guest `jmp_buf` at fixed
//! offsets: f14-f31 at 0..144 (`stfd`/`lfd`), r13-r31 at 152..304 (`std`/`ld`), all based on one register.
//! A function whose body stores that whole set is `setjmp`, one that loads it is `longjmp`. Matching the
//! instruction pattern (not the addresses) keeps it working across CRT builds.

use crate::analyse::Function;
use crate::Image;

/// The guest functions that are `setjmp` / `longjmp` (every match; a module normally has one of each).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct JmpFuncs {
    pub setjmp: Vec<u32>,
    pub longjmp: Vec<u32>,
}

impl JmpFuncs {
    pub fn is_empty(&self) -> bool {
        self.setjmp.is_empty() && self.longjmp.is_empty()
    }
}

/// Which way a function moves the register set.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    Save,
    Load,
}

/// Direction of `f` when its body saves or restores f14-f31 and r13-r31 to one base register.
fn classify(img: &Image, f: &Function) -> Option<Dir> {
    // Functions this size are not a CRT jmp routine (setjmp is ~150 instructions with the VMX registers).
    if f.addrs.len() > 400 {
        return None;
    }
    for dir in [Dir::Save, Dir::Load] {
        let (fp, gp) = match dir {
            Dir::Save => (54u32, 62u32), // stfd, std
            Dir::Load => (50, 58),       // lfd, ld
        };
        let mut seen_f = 0u32;
        let mut seen_g = 0u32;
        let mut base = None;
        for &a in &f.addrs {
            let w = img.word(a)?;
            let (op, rt, ra, imm) = (w >> 26, (w >> 21) & 31, (w >> 16) & 31, w & 0xffff);
            let hit = if op == fp && (14..=31).contains(&rt) && imm == (rt - 14) * 8 {
                seen_f |= 1 << rt;
                true
            } else if op == gp && (13..=31).contains(&rt) && imm == 152 + (rt - 13) * 8 {
                // `ld`/`std` have the displacement in the top 14 bits and the extended opcode in the low 2 (0).
                seen_g |= 1 << rt;
                true
            } else {
                false
            };
            if hit {
                match base {
                    None => base = Some(ra),
                    Some(b) if b != ra => return None,
                    _ => {}
                }
            }
        }
        if seen_f == 0xffff_c000 && seen_g == 0xffff_e000 {
            return Some(dir);
        }
    }
    None
}

/// `setjmp` and `longjmp` among `funcs`.
pub fn find<'a>(img: &Image, funcs: impl IntoIterator<Item = &'a Function>) -> JmpFuncs {
    let mut r = JmpFuncs::default();
    for f in funcs {
        match classify(img, f) {
            Some(Dir::Save) => r.setjmp.push(f.begin),
            Some(Dir::Load) => r.longjmp.push(f.begin),
            None => {}
        }
    }
    r.setjmp.sort_unstable();
    r.longjmp.sort_unstable();
    r
}
