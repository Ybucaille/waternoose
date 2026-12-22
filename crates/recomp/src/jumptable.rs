//! Jump table recovery (design spec section 10).
//!
//! At an unconditional `bctr`, a short backward symbolic evaluation over the
//! straight-line instructions before it rebuilds the expression that produced
//! CTR as a function of one *index* register, then enumerates it for every
//! index the bound check (`cmplwi rI, N` + `bgt`/`bge` to the default case)
//! lets through. This covers the shapes MSVC emits for Xbox 360 switches:
//!
//! * absolute entries: `lis`/`addi` base, `slwi`, `lwzx`, `mtctr`;
//! * offset entries: `lbzx`/`lhzx` from a byte or half table, a shift, `add` of a
//!   code base, `mtctr`.
//!
//! The expression is evaluated, not pattern matched, so extra moves, `addi`
//! index adjustments and the order of the base computation do not matter.

use crate::Image;
use ppc::{decode, Insn, Opcode, Operand};

/// Instructions examined before the `bctr`.
const WINDOW: u32 = 128;
/// Largest table accepted.
const MAX_ENTRIES: u32 = 4096;

/// Value of a register as a function of the index register.
#[derive(Debug, Clone)]
enum Expr {
    Const(u32),
    /// The index register, as it was at the bound check.
    Leaf,
    Add(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    /// `rotl32(e, sh) & mask`.
    Rlw(Box<Expr>, u32, u32),
    /// Big-endian load of 1, 2 or 4 bytes from the address expression.
    Load(usize, Box<Expr>),
}

impl Expr {
    fn has_leaf(&self) -> bool {
        match self {
            Expr::Const(_) => false,
            Expr::Leaf => true,
            Expr::Add(a, b) | Expr::Or(a, b) => a.has_leaf() || b.has_leaf(),
            Expr::Rlw(a, ..) | Expr::Load(_, a) => a.has_leaf(),
        }
    }

    fn eval(&self, img: &Image, i: u32) -> Option<u32> {
        Some(match self {
            Expr::Const(c) => *c,
            Expr::Leaf => i,
            Expr::Add(a, b) => a.eval(img, i)?.wrapping_add(b.eval(img, i)?),
            Expr::Or(a, b) => a.eval(img, i)? | b.eval(img, i)?,
            Expr::Rlw(a, sh, mask) => a.eval(img, i)?.rotate_left(*sh) & mask,
            Expr::Load(n, a) => img.read(a.eval(img, i)?, *n)?,
        })
    }
}

/// `MASK(mb, me)` on 32 bits (IBM numbering).
fn mask32(mb: u32, me: u32) -> u32 {
    let (a, b) = (!0u32 >> mb, !0u32 << (31 - me));
    if mb <= me {
        a & b
    } else {
        a | b
    }
}

fn add(a: Expr, b: Expr) -> Expr {
    match (&a, &b) {
        (Expr::Const(x), Expr::Const(y)) => Expr::Const(x.wrapping_add(*y)),
        _ => Expr::Add(Box::new(a), Box::new(b)),
    }
}

fn gpr_of(o: &Operand) -> Option<u8> {
    match o {
        Operand::Gpr(n) | Operand::Gpr0(n) => Some(*n),
        _ => None,
    }
}

fn imm_of(o: &Operand) -> Option<i64> {
    match o {
        Operand::Simm(v) => Some(i64::from(*v)),
        Operand::Uimm(v) => Some(i64::from(*v)),
        _ => None,
    }
}

/// GPRs overwritten by `insn` (conservative: anything that is not a store, compare
/// or branch and has a GPR first operand, plus the base of update forms).
fn writes(insn: &Insn) -> [Option<u8>; 2] {
    let m = insn.op.mnemonic();
    let ops = insn.operands();
    let mut r = [None, None];
    if matches!(insn.op, Opcode::B | Opcode::Bc | Opcode::Bclr | Opcode::Bcctr) {
        return r;
    }
    if !m.starts_with("st") {
        if let Some(Operand::Gpr(n)) = ops.first() {
            r[0] = Some(*n);
        }
    }
    if m.starts_with(['l', 's']) && (m.ends_with("ux") || m.ends_with('u')) {
        match ops.get(1) {
            Some(Operand::Mem { base, ra0: false, .. }) => r[1] = Some(*base),
            Some(Operand::Gpr(n)) if m.ends_with("ux") => r[1] = Some(*n),
            _ => {}
        }
    }
    r
}

struct Ctx<'a> {
    w: &'a [Insn],
    /// Position and register of the bound check; the register holds the index there.
    cmp: (usize, u8),
}

impl Ctx<'_> {
    /// Value of `reg` just before instruction `pos`.
    fn reg(&self, reg: u8, pos: usize, depth: u32) -> Option<Expr> {
        if depth > 12 {
            return None;
        }
        for p in (0..pos).rev() {
            if p == self.cmp.0 && reg == self.cmp.1 {
                return Some(Expr::Leaf);
            }
            let i = &self.w[p];
            if !writes(i).contains(&Some(reg)) {
                continue;
            }
            // A copy of the compared register made before the compare, which has not changed
            // since, holds the index too.
            if p < self.cmp.0 && i.op == Opcode::Or && i.operands().get(1) == i.operands().get(2) {
                let src = gpr_of(&i.operands()[1])?;
                if src == self.cmp.1 && !self.w[p + 1..self.cmp.0].iter().any(|x| writes(x).contains(&Some(src))) {
                    return Some(Expr::Leaf);
                }
            }
            return self.def(i, p, depth);
        }
        None
    }

    /// Value of an `(ra|0)` operand.
    fn ra0(&self, o: &Operand, pos: usize, depth: u32) -> Option<Expr> {
        match o {
            Operand::Gpr0(0) => Some(Expr::Const(0)),
            _ => self.reg(gpr_of(o)?, pos, depth + 1),
        }
    }

    fn def(&self, i: &Insn, p: usize, depth: u32) -> Option<Expr> {
        use Opcode::*;
        let o = i.operands();
        let d = depth + 1;
        let size = |op| match op {
            Lbz | Lbzx => 1,
            Lhz | Lhzx => 2,
            _ => 4,
        };
        Some(match i.op {
            Addi => add(self.ra0(&o[1], p, d)?, Expr::Const(imm_of(&o[2])? as u32)),
            Addis => add(self.ra0(&o[1], p, d)?, Expr::Const((imm_of(&o[2])? as u32) << 16)),
            Ori => Expr::Or(Box::new(self.reg(gpr_of(&o[1])?, p, d)?), Box::new(Expr::Const(imm_of(&o[2])? as u32))),
            Oris => Expr::Or(Box::new(self.reg(gpr_of(&o[1])?, p, d)?), Box::new(Expr::Const((imm_of(&o[2])? as u32) << 16))),
            Or if o[1] == o[2] => self.reg(gpr_of(&o[1])?, p, d)?,
            Add if !i.oe => add(self.reg(gpr_of(&o[1])?, p, d)?, self.reg(gpr_of(&o[2])?, p, d)?),
            Rlwinm => {
                let (sh, mb, me) = (imm_of(&o[2])? as u32, imm_of(&o[3])? as u32, imm_of(&o[4])? as u32);
                Expr::Rlw(Box::new(self.reg(gpr_of(&o[1])?, p, d)?), sh, mask32(mb, me))
            }
            Lwzx | Lhzx | Lbzx => {
                let addr = add(self.ra0(&o[1], p, d)?, self.reg(gpr_of(&o[2])?, p, d)?);
                Expr::Load(size(i.op), Box::new(addr))
            }
            Lwz | Lhz | Lbz => {
                let Operand::Mem { base, disp, ra0 } = o[1] else { return None };
                let b = if ra0 && base == 0 { Expr::Const(0) } else { self.reg(base, p, d)? };
                Expr::Load(size(i.op), Box::new(add(b, Expr::Const(disp as u32))))
            }
            _ => return None,
        })
    }
}

/// Entry count `N` that a `cmpli`/`cmpi rI, N` followed by a conditional branch
/// to the default case lets through, if the branch has the expected shape.
fn bound(cmp: &Insn, bc: &Insn) -> Option<u32> {
    let n = u32::try_from(imm_of(cmp.operands().get(3)?)?).ok()?;
    let (Some(Operand::Uimm(bo)), Some(Operand::Uimm(bi))) = (bc.operands().first(), bc.operands().get(1)) else {
        return None;
    };
    // Plain condition test (no CTR), branch to the default case when:
    if bc.lk || bo & 0x14 != 0x04 {
        return None;
    }
    match (bo & 8 != 0, bi & 3) {
        (true, 1) => n.checked_add(1), // bgt: index > N goes to default
        (false, 0) => Some(n),         // bge: index >= N goes to default
        _ => None,
    }
}

/// Straight-line window before the `bctr` (stops after a jump, return or call), ending
/// with the `bctr` itself.
fn window(img: &Image, bctr: u32, begin: u32) -> Option<Vec<Insn>> {
    let mut w: Vec<Insn> = Vec::new();
    let mut a = bctr;
    while a.checked_sub(begin).is_some_and(|d| d >= 4) && (bctr - a) / 4 < WINDOW {
        a -= 4;
        let insn = decode(img.word(a)?, a);
        if !insn.is_valid() || !crate::analyse::falls_through(&insn) || insn.lk {
            break;
        }
        w.push(insn);
    }
    w.reverse();
    w.push(decode(img.word(bctr)?, bctr));
    Some(w)
}

/// Index of the `mtctr` before the last instruction of `w`, and its source register.
fn mtctr(w: &[Insn]) -> Option<(usize, u8)> {
    let mt = (0..w.len() - 1).rev().find(|&j| {
        w[j].op == Opcode::Mtspr && matches!(w[j].operands().first(), Some(Operand::Spr(9)))
    })?;
    Some((mt, gpr_of(w[mt].operands().get(1)?)?))
}

/// True when the straight-line code before an unresolved `bctr` indexes a table (`lwzx`,
/// `lhzx`, `lbzx`): a jump table the resolver missed, as opposed to a call through a
/// vtable or function pointer.
pub fn looks_like_table(img: &Image, bctr: u32, begin: u32) -> bool {
    window(img, bctr, begin).is_some_and(|w| {
        w.iter().any(|i| matches!(i.op, Opcode::Lwzx | Opcode::Lhzx | Opcode::Lbzx))
            && w.iter().any(|i| matches!(i.op, Opcode::Cmpli | Opcode::Cmpi))
    })
}

/// Recovers the targets of the `bctr` at `bctr`, for a function `[begin, end)`.
/// Table entries are returned in index order (duplicates kept).
pub fn resolve(img: &Image, bctr: u32, begin: u32, end: u32) -> Option<Vec<u32>> {
    // A function without `.pdata` can start between the bound check and the table lookup (another
    // function branches to the shared lookup): the window then reaches back through the fall-through
    // code before `begin`, which is straight-line code leading here all the same.
    resolve_in(img, bctr, begin, begin, end)
        .or_else(|| resolve_in(img, bctr, begin.saturating_sub(4 * WINDOW), begin, end))
}

fn resolve_in(img: &Image, bctr: u32, lo: u32, begin: u32, end: u32) -> Option<Vec<u32>> {
    let w = window(img, bctr, lo)?;
    let (mt, rx) = mtctr(&w)?;
    for j in (0..mt).rev() {
        if !matches!(w[j].op, Opcode::Cmpli | Opcode::Cmpi) {
            continue;
        }
        let ops = w[j].operands();
        let (Some(Operand::Cr(crf)), Some(idx)) = (ops.first(), ops.get(2).and_then(gpr_of)) else { continue };
        // The first branch on the same CR field after the compare guards the table. Some code
        // (Xenia's `seq_jumptable_constants`) branches on another field: then take a branch
        // that follows the compare closely. A wrong guess only gives a short table (the
        // default case calls through the runtime) or implausible entries (rejected below).
        let is_branch = |b: &usize| matches!(w[*b].op, Opcode::Bc | Opcode::Bclr);
        let same_cr = |b: &usize| matches!(w[*b].operands().get(1), Some(Operand::Uimm(bi)) if bi / 4 == u32::from(*crf));
        let guard = (j + 1..mt).take(24).find(|b| is_branch(b) && same_cr(b)).or_else(|| (j + 1..mt).take(3).find(is_branch));
        let Some(n) = guard.and_then(|b| bound(&w[j], &w[b])) else { continue };
        if n == 0 || n > MAX_ENTRIES {
            continue;
        }
        if let Some(t) = targets_of(img, &w, mt, rx, (j, idx), n, begin, end) {
            return Some(t);
        }
    }
    resolve_loop_shape(img, &w, bctr, mt, rx, lo, begin, end)
}

/// Evaluates the table for `n` entries and validates the targets.
#[allow(clippy::too_many_arguments)]
fn targets_of(img: &Image, w: &[Insn], mt: usize, rx: u8, cmp: (usize, u8), n: u32, begin: u32, end: u32) -> Option<Vec<u32>> {
    let ctx = Ctx { w, cmp };
    let e = ctx.reg(rx, mt, 0)?;
    if !e.has_leaf() {
        return None;
    }
    let targets: Vec<u32> = (0..n).map(|i| e.eval(img, i)).collect::<Option<_>>()?;
    let ok = targets.iter().all(|&t| {
        if t >= begin && t < end {
            t % 4 == 0 && img.word(t).is_some_and(|w| w != 0 && decode(w, t).is_valid())
        } else {
            img.plausible_start(t)
        }
    });
    ok.then_some(targets)
}

/// Entry count when the compare's branch is *taken* for in-range indexes (`ble`/`blt` into
/// the table block, loop shape: the bound check sits after the table code in memory).
fn bound_taken(cmp: &Insn, bc: &Insn) -> Option<u32> {
    let n = u32::try_from(imm_of(cmp.operands().get(3)?)?).ok()?;
    let (Some(Operand::Uimm(bo)), Some(Operand::Uimm(bi))) = (bc.operands().first(), bc.operands().get(1)) else {
        return None;
    };
    if bc.lk || bo & 0x14 != 0x04 {
        return None;
    }
    match (bo & 8 != 0, bi & 3) {
        (false, 1) => n.checked_add(1), // ble: index <= N enters the table
        (true, 0) => Some(n),           // blt: index < N enters the table
        _ => None,
    }
}

/// The table block (start of `w`) is entered by exactly one branch, a conditional `bc` inside
/// the function, and falls from nowhere: the bound check is the compare feeding that branch.
#[allow(clippy::too_many_arguments)]
fn resolve_loop_shape(img: &Image, w: &[Insn], bctr: u32, mt: usize, rx: u8, lo: u32, begin: u32, end: u32) -> Option<Vec<u32>> {
    let start = bctr - 4 * (w.len() as u32 - 1);
    // The block must really begin here: the instruction before does not fall through.
    let prev = decode(img.word(start.checked_sub(4)?)?, start - 4);
    if start <= lo || !prev.is_valid() || crate::analyse::falls_through(&prev) {
        return None;
    }
    let mut from = None;
    for a in (begin..end).step_by(4) {
        let i = decode(img.word(a)?, a);
        if i.is_valid() && matches!(i.op, Opcode::B | Opcode::Bc) && !i.lk && crate::analyse::branch_target(&i) == Some(start) {
            if from.is_some() || i.op != Opcode::Bc {
                return None;
            }
            from = Some(a);
        }
    }
    let from = from?;
    let pre = window(img, from, begin)?; // ends with the bc
    let bci = pre.len() - 1;
    let cr = match pre[bci].operands().get(1) {
        Some(Operand::Uimm(bi)) => bi / 4,
        _ => return None,
    };
    // The compare must be the last one on that CR field before the branch.
    let j = (0..bci).rev().find(|&j| {
        matches!(pre[j].op, Opcode::Cmpli | Opcode::Cmpi | Opcode::Cmp | Opcode::Cmpl)
            && matches!(pre[j].operands().first(), Some(Operand::Cr(c)) if u32::from(*c) == cr)
    })?;
    if !matches!(pre[j].op, Opcode::Cmpli | Opcode::Cmpi) {
        return None;
    }
    let idx = pre[j].operands().get(2).and_then(gpr_of)?;
    let n = bound_taken(&pre[j], &pre[bci])?;
    if n == 0 || n > MAX_ENTRIES {
        return None;
    }
    let off = pre.len();
    let mut all = pre;
    all.extend_from_slice(w);
    targets_of(img, &all, mt + off, rx, (j, idx), n, begin, end)
}

#[cfg(test)]
mod tests {
    use crate::{analyse, Image};

    const BASE: u32 = 0x8200_0000;
    const CASES: usize = 0x12; // word index of the first case block (default first, at 0x10)
    const TABLE: usize = 0x40; // word index of the table

    fn d(op: u32, rt: u32, ra: u32, imm: i32) -> u32 {
        op << 26 | rt << 21 | ra << 16 | (imm as u32 & 0xffff)
    }
    fn x(rt: u32, ra: u32, rb: u32, xo: u32) -> u32 {
        31 << 26 | rt << 21 | ra << 16 | rb << 11 | xo << 1
    }
    fn lis(rt: u32, v: u32) -> u32 {
        d(15, rt, 0, (v >> 16) as i32)
    }
    /// `addi rt, rt, lo(v)`, with the high half of `lis` compensated by the caller.
    fn addi(rt: u32, ra: u32, v: u32) -> u32 {
        d(14, rt, ra, v as u16 as i16 as i32)
    }
    /// `lis`+`addi` pair loading `v` into `rt`.
    fn load_addr(rt: u32, v: u32) -> [u32; 2] {
        [lis(rt, v.wrapping_sub(v as u16 as i16 as i32 as u32)), addi(rt, rt, v)]
    }
    fn cmplwi(cr: u32, ra: u32, n: i32) -> u32 {
        d(10, cr << 2, ra, n)
    }
    fn bc(bo: u32, bi: u32, from: u32, to: u32) -> u32 {
        16 << 26 | bo << 21 | bi << 16 | (to.wrapping_sub(from) & 0xfffc)
    }
    fn bclr(bo: u32, bi: u32) -> u32 {
        19 << 26 | bo << 21 | bi << 16 | 16 << 1
    }
    fn slwi(ra: u32, rs: u32, n: u32) -> u32 {
        21 << 26 | rs << 21 | ra << 16 | n << 11 | (31 - n) << 1
    }
    fn mr(ra: u32, rs: u32) -> u32 {
        x(rs, ra, rs, 444)
    }
    const MTCTR_R0: u32 = 0x7c09_03a6;
    const BCTR: u32 = 0x4e80_0420;
    const BLR: u32 = 0x4e80_0020;

    /// Default block at word 0x10, `n` case blocks (`li r3, k; blr`) from word 0x12.
    fn blocks(words: &mut [u32], n: usize) {
        words[0x10] = d(14, 3, 0, 99);
        words[0x11] = BLR;
        for k in 0..n {
            words[CASES + 2 * k] = d(14, 3, 0, k as i32);
            words[CASES + 2 * k + 1] = BLR;
        }
    }
    fn case_addr(k: usize) -> u32 {
        BASE + 4 * (CASES + 2 * k) as u32
    }

    /// Runs the analysis and returns (resolved targets of the only table, unresolved count).
    fn resolved(words: &[u32]) -> (Option<Vec<u32>>, usize) {
        let img = Image::from_words(BASE, words);
        let an = analyse(&img, &[]);
        let f = &an.functions[&BASE];
        (f.tables.values().next().cloned(), f.unresolved.len())
    }

    #[test]
    fn bound_check_after_the_table_block() {
        // b L; T: lbzx/slwi/add/mtctr/bctr; L: lwz r11; addi r11,r11,-1; cmplwi cr6,r11,3; ble T
        let mut w = vec![0u32; 0x60];
        blocks(&mut w, 3);
        let table = BASE + 4 * TABLE as u32;
        let code = BASE + 4 * CASES as u32;
        w[0] = 18 << 26 | 0x30; // b +0x30 (word 0x0c)
        let [a, b] = load_addr(12, table);
        (w[1], w[2]) = (a, b);
        w[3] = x(0, 12, 11, 87); // lbzx r0, r12, r11
        w[4] = slwi(0, 0, 2);
        let [a, b] = load_addr(10, code);
        (w[5], w[6]) = (a, b);
        w[7] = x(0, 0, 10, 266); // add r0, r0, r10
        w[8] = MTCTR_R0;
        w[9] = BCTR;
        w[0x0c] = d(32, 11, 30, 12);
        w[0x0d] = d(14, 11, 11, -1);
        w[0x0e] = cmplwi(6, 11, 2);
        w[0x0f] = bc(4, 25, BASE + 0x3c, BASE + 4); // ble cr6, T
        let bytes = [0u8, 2, 4];
        for (i, &b) in bytes.iter().enumerate() {
            w[TABLE + i / 4] |= u32::from(b) << (24 - 8 * (i % 4));
        }
        let (t, un) = resolved(&w);
        assert_eq!(un, 0);
        let want: Vec<u32> = bytes.iter().map(|&b| code + 4 * u32::from(b)).collect();
        assert_eq!(t.unwrap(), want);
    }

    #[test]
    fn absolute_entries() {
        // cmplwi r4, 3; bgt default; lis/addi table; slwi; lwzx; mtctr; bctr  (5 entries, 4 distinct)
        let mut w = vec![0u32; 0x60];
        blocks(&mut w, 4);
        let t = BASE + 4 * TABLE as u32;
        w[0] = d(11, 6 << 2, 4, 4);
        w[1] = bc(12, 25, BASE + 4, BASE + 0x40);
        let [a, b] = load_addr(12, t);
        w[2] = a;
        w[3] = b;
        w[4] = slwi(0, 4, 2);
        w[5] = x(0, 12, 0, 23); // lwzx r0, r12, r0
        w[6] = MTCTR_R0;
        w[7] = BCTR;
        let order = [0usize, 1, 2, 3, 0];
        for (i, &k) in order.iter().enumerate() {
            w[TABLE + i] = case_addr(k);
        }
        let (t, un) = resolved(&w);
        assert_eq!(un, 0);
        assert_eq!(t.unwrap(), order.iter().map(|&k| case_addr(k)).collect::<Vec<_>>());
    }

    #[test]
    fn byte_offsets_from_a_code_base() {
        // lbzx r0, table, r4; slwi r0, r0, 2; add r0, r0, base; mtctr
        let mut w = vec![0u32; 0x60];
        blocks(&mut w, 3);
        let table = BASE + 4 * TABLE as u32;
        let code = BASE + 4 * CASES as u32;
        w[0] = cmplwi(6, 4, 5);
        w[1] = bc(12, 25, BASE + 4, BASE + 0x40);
        let [a, b] = load_addr(12, table);
        (w[2], w[3]) = (a, b);
        w[4] = x(0, 12, 4, 87); // lbzx r0, r12, r4
        w[5] = slwi(0, 0, 2);
        let [a, b] = load_addr(11, code);
        (w[6], w[7]) = (a, b);
        w[8] = x(0, 0, 11, 266); // add r0, r0, r11
        w[9] = MTCTR_R0;
        w[10] = BCTR;
        // Byte entries are offsets from the code base.
        let bytes = [0u8, 2, 4, 2, 0, 4];
        for (i, &b) in bytes.iter().enumerate() {
            w[TABLE + i / 4] |= u32::from(b) << (24 - 8 * (i % 4));
        }
        let (t, un) = resolved(&w);
        assert_eq!(un, 0);
        let want: Vec<u32> = bytes.iter().map(|&b| code + 4 * u32::from(b)).collect();
        assert_eq!(t.unwrap(), want);
    }

    #[test]
    fn half_offsets_with_a_copy_and_a_return_guard() {
        // mr r31, r4; cmplwi r4, 2; bgtlr; lhzx r0, table, (r31 << 1); add base; mtctr
        let mut w = vec![0u32; 0x60];
        blocks(&mut w, 3);
        let table = BASE + 4 * TABLE as u32;
        let code = BASE + 4 * CASES as u32;
        w[0] = mr(31, 4);
        w[1] = cmplwi(6, 4, 2);
        w[2] = bclr(12, 25); // bgtlr cr6
        let [a, b] = load_addr(12, table);
        (w[3], w[4]) = (a, b);
        w[5] = slwi(0, 31, 1);
        w[6] = x(0, 12, 0, 279); // lhzx r0, r12, r0
        let [a, b] = load_addr(11, code);
        (w[7], w[8]) = (a, b);
        w[9] = x(0, 11, 0, 266); // add r0, r11, r0
        w[10] = MTCTR_R0;
        w[11] = BCTR;
        let offs = [8u16, 0, 4];
        for (i, &o) in offs.iter().enumerate() {
            w[TABLE + i / 2] |= u32::from(o) << (16 - 16 * (i % 2));
        }
        let (t, un) = resolved(&w);
        assert_eq!(un, 0);
        assert_eq!(t.unwrap(), offs.iter().map(|&o| code + u32::from(o)).collect::<Vec<_>>());
    }

    #[test]
    fn index_adjusted_before_the_bound_check() {
        // addi r11, r4, -2; cmplwi r11, 2; bge default (2 entries): the bge form of the guard.
        let mut w = vec![0u32; 0x60];
        blocks(&mut w, 2);
        let table = BASE + 4 * TABLE as u32;
        w[0] = d(14, 11, 4, -2);
        w[1] = cmplwi(6, 11, 2);
        w[2] = bc(4, 24, BASE + 8, BASE + 0x40); // bge cr6, default
        let [a, b] = load_addr(12, table);
        (w[3], w[4]) = (a, b);
        w[5] = slwi(0, 11, 2);
        w[6] = x(0, 12, 0, 23);
        w[7] = MTCTR_R0;
        w[8] = BCTR;
        w[TABLE] = case_addr(1);
        w[TABLE + 1] = case_addr(0);
        let (t, un) = resolved(&w);
        assert_eq!(un, 0);
        assert_eq!(t.unwrap(), vec![case_addr(1), case_addr(0)]);
    }

    #[test]
    fn cases_of_an_unbounded_table_are_still_found() {
        // Byte offsets with no bound check: the table is not resolved, but the case blocks nothing else
        // names become functions, which the indirect call finds.
        let mut w = vec![0u32; 0x18];
        blocks(&mut w, 3);
        let table = BASE + 4 * TABLE as u32;
        let code = BASE + 4 * CASES as u32;
        let [a, b] = load_addr(12, table);
        (w[0], w[1]) = (a, b);
        w[2] = x(0, 12, 4, 87); // lbzx r0, r12, r4
        w[3] = slwi(0, 0, 2);
        let [a, b] = load_addr(11, code);
        (w[4], w[5]) = (a, b);
        w[6] = x(0, 0, 11, 266); // add r0, r0, r11
        w[7] = MTCTR_R0;
        w[8] = BCTR;
        let an = analyse(&Image::from_words(BASE, &w), &[]);
        assert_eq!(an.functions[&BASE].unresolved.len(), 1);
        for k in 0..3 {
            assert!(an.functions.contains_key(&case_addr(k)), "case {k}");
        }
    }

    #[test]
    fn unbounded_or_invalid_tables_stay_unresolved() {
        // No bound check at all.
        let mut w = vec![0u32; 0x60];
        blocks(&mut w, 2);
        let table = BASE + 4 * TABLE as u32;
        let [a, b] = load_addr(12, table);
        (w[0], w[1]) = (a, b);
        w[2] = slwi(0, 4, 2);
        w[3] = x(0, 12, 0, 23);
        w[4] = MTCTR_R0;
        w[5] = BCTR;
        w[TABLE] = case_addr(0);
        assert_eq!(resolved(&w), (None, 1));
        // A bound check, but an entry points outside the function and the image.
        w[0] = cmplwi(6, 4, 1);
        w[1] = bc(12, 25, BASE + 4, BASE + 0x40);
        let [a, b] = load_addr(12, table);
        (w[2], w[3]) = (a, b);
        w[4] = slwi(0, 4, 2);
        w[5] = x(0, 12, 0, 23);
        w[6] = MTCTR_R0;
        w[7] = BCTR;
        w[TABLE] = case_addr(0);
        w[TABLE + 1] = 0x1234_5678;
        assert_eq!(resolved(&w), (None, 1));
    }
}
