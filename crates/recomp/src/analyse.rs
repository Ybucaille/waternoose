//! Function discovery (design spec section 9, steps 1-3 and 5).
//!
//! Seeds are the entry point, `.pdata` begin addresses, `bl` targets of a
//! linear sweep of the executable sections, targets of calls and tail calls
//! found while walking bodies, and caller supplied extras. Each seed becomes
//! a function whose body is the set of blocks reachable from its first
//! instruction inside its range. Branches leaving the range are tail calls
//! and their targets become seeds; discovering a seed can shrink the range
//! of a function without `.pdata`, so the walk is repeated to a fixed point.

use crate::Image;
use ppc::{decode, Insn, Opcode, Operand};
use std::collections::{BTreeMap, HashSet};

pub const SEED_ENTRY: u8 = 1;
pub const SEED_PDATA: u8 = 2;
pub const SEED_SWEEP: u8 = 4;
pub const SEED_TAIL: u8 = 8;
pub const SEED_EXTRA: u8 = 16;

/// A discovered function.
#[derive(Debug, Clone, Default)]
pub struct Function {
    pub begin: u32,
    /// End of the range (exclusive).
    pub end: u32,
    /// The range comes from `.pdata`.
    pub pdata: bool,
    /// Addresses of the reachable instructions, sorted.
    pub addrs: Vec<u32>,
    /// Reachable words that are not instructions (address, word); zero words excluded.
    pub bad: Vec<(u32, u32)>,
    /// Reachable zero words (padding or data), each ends a block.
    pub zero_stops: u32,
    /// `bctr` (and conditional `bcctr` without link): jump tables not resolved yet.
    pub unresolved_bctr: u32,
    /// `bctrl` and `blrl`: indirect calls through the runtime table.
    pub indirect_calls: u32,
}

/// Result of [`analyse`].
#[derive(Debug, Default)]
pub struct Analysis {
    pub functions: BTreeMap<u32, Function>,
    /// Seed address to the `SEED_*` bits that produced it.
    pub seeds: BTreeMap<u32, u8>,
    /// Distinct call/branch targets rejected because they do not look like code
    /// (mostly import thunks, whose first word is an import record).
    pub rejected: std::collections::BTreeSet<u32>,
}

/// `BO` field: branch always (ignores both CR and CTR).
pub fn bo_always(bo: u32) -> bool {
    bo & 0x14 == 0x14
}

fn bo_of(insn: &Insn) -> u32 {
    match insn.operands().first() {
        Some(Operand::Uimm(v)) => v & 0x1f,
        _ => 0,
    }
}

/// Absolute target of `b` / `bc`.
pub fn branch_target(insn: &Insn) -> Option<u32> {
    match insn.op {
        Opcode::B | Opcode::Bc => insn.operands().iter().find_map(|o| match o {
            Operand::Target(t) => Some(*t),
            _ => None,
        }),
        _ => None,
    }
}

/// True when execution can continue at the next instruction.
pub fn falls_through(insn: &Insn) -> bool {
    match insn.op {
        Opcode::B => insn.lk,
        Opcode::Bc => insn.lk || !bo_always(bo_of(insn)),
        Opcode::Bclr | Opcode::Bcctr => insn.lk || !bo_always(bo_of(insn)),
        _ => true,
    }
}

/// Runs the analysis. `extra` addresses are added as seeds.
pub fn analyse(img: &Image, extra: &[u32]) -> Analysis {
    let mut an = Analysis::default();
    let add = |an: &mut Analysis, a: u32, bit: u8, queue: &mut Vec<u32>| {
        let new = !an.seeds.contains_key(&a);
        *an.seeds.entry(a).or_insert(0) |= bit;
        if new {
            queue.push(a);
        }
    };
    let mut queue = Vec::new();
    if let Some(e) = img.entry.filter(|&e| img.plausible_start(e)) {
        add(&mut an, e, SEED_ENTRY, &mut queue);
    }
    for &(b, _) in &img.pdata {
        if img.plausible_start(b) {
            add(&mut an, b, SEED_PDATA, &mut queue);
        }
    }
    for &a in extra {
        if img.plausible_start(a) {
            add(&mut an, a, SEED_EXTRA, &mut queue);
        }
    }
    // Linear sweep for bl targets.
    for &(s, e) in &img.exec {
        let mut a = s;
        while a < e {
            let w = img.word(a).unwrap_or(0);
            if w >> 26 == 18 && w & 1 == 1 {
                if let Some(t) = branch_target(&decode(w, a)) {
                    if img.plausible_start(t) {
                        add(&mut an, t, SEED_SWEEP, &mut queue);
                    } else {
                        an.rejected.insert(t);
                    }
                }
            }
            a += 4;
        }
    }
    let pdata: BTreeMap<u32, u32> = img.pdata.iter().copied().collect();
    while let Some(s) = queue.pop() {
        let sec_end = img.exec_range(s).map_or(s, |r| r.1);
        let end = match pdata.get(&s) {
            Some(&e) => e.min(sec_end),
            None => an.seeds.range(s + 4..).next().map_or(sec_end, |(&n, _)| n.min(sec_end)),
        };
        let (func, targets) = walk(img, s, end, pdata.contains_key(&s));
        an.functions.insert(s, func);
        for t in targets {
            if !img.plausible_start(t) {
                an.rejected.insert(t);
                continue;
            }
            let fresh = !an.seeds.contains_key(&t);
            add(&mut an, t, SEED_TAIL, &mut queue);
            if fresh {
                // A new seed shrinks the range of the function without .pdata containing it.
                if let Some((&pb, pf)) = an.functions.range(..t).next_back() {
                    if !pf.pdata && pf.end > t {
                        queue.push(pb);
                    }
                }
            }
        }
    }
    an
}

/// Walks the blocks reachable from `begin` inside `[begin, end)`.
/// Returns the function and the call / tail-call targets found.
fn walk(img: &Image, begin: u32, end: u32, pdata: bool) -> (Function, Vec<u32>) {
    let mut f = Function { begin, end, pdata, ..Default::default() };
    let mut targets = Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();
    let mut work = vec![begin];
    while let Some(mut a) = work.pop() {
        loop {
            if a < begin || a >= end || seen.contains(&a) {
                break;
            }
            let Some(w) = img.word(a) else { break };
            if w == 0 {
                f.zero_stops += 1;
                break;
            }
            let insn = decode(w, a);
            if !insn.is_valid() {
                f.bad.push((a, w));
                break;
            }
            seen.insert(a);
            let next = a.wrapping_add(4);
            match insn.op {
                Opcode::B | Opcode::Bc => {
                    let t = branch_target(&insn).unwrap();
                    if insn.lk {
                        if t != next {
                            targets.push(t);
                        }
                    } else if t >= begin && t < end {
                        work.push(t);
                    } else {
                        targets.push(t);
                    }
                }
                Opcode::Bcctr => {
                    if insn.lk {
                        f.indirect_calls += 1;
                    } else {
                        f.unresolved_bctr += 1;
                    }
                }
                Opcode::Bclr if insn.lk => f.indirect_calls += 1,
                _ => {}
            }
            if !falls_through(&insn) {
                break;
            }
            if next >= end {
                targets.push(next);
                break;
            }
            a = next;
        }
    }
    f.addrs = seen.into_iter().collect();
    f.addrs.sort_unstable();
    (f, targets)
}
