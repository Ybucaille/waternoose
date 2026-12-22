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
pub const SEED_EXPORT: u8 = 32;
/// Aligned word in `.rdata`/`.data` that points to code (vtables, callbacks).
pub const SEED_DATA: u8 = 64;
/// `lis` + `addi`/`ori` pair that builds a code address.
pub const SEED_CODE: u8 = 128;
/// No origin bit: code that nothing names, found between two functions (see [`gap_starts`]).
pub const SEED_GAP: u8 = 0;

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
    /// Resolved jump tables: `bctr` address to its targets in index order.
    pub tables: BTreeMap<u32, Vec<u32>>,
    /// `bctr` (and conditional `bcctr` without link) whose table was not recovered.
    pub unresolved: Vec<u32>,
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

struct State<'a> {
    img: &'a Image,
    an: Analysis,
    queue: Vec<u32>,
    pdata: BTreeMap<u32, u32>,
    /// Import thunk records, sorted.
    thunks: Vec<u32>,
}

impl State<'_> {
    fn add(&mut self, a: u32, bit: u8) {
        // The loader patches import thunks (16 bytes); their words are not code of the module.
        let i = self.thunks.partition_point(|&t| t <= a);
        if i > 0 && a < self.thunks[i - 1] + 16 {
            self.an.rejected.insert(a);
            return;
        }
        let new = !self.an.seeds.contains_key(&a);
        *self.an.seeds.entry(a).or_insert(0) |= bit;
        if new {
            self.queue.push(a);
        }
    }

    /// Walks every queued seed, adding the targets they reveal, to a fixed point.
    fn drain(&mut self) {
        let img = self.img;
        while let Some(s) = self.queue.pop() {
            let sec_end = img.exec_range(s).map_or(s, |r| r.1);
            let end = match self.pdata.get(&s) {
                Some(&e) => e.min(sec_end),
                None => self.an.seeds.range(s + 4..).next().map_or(sec_end, |(&n, _)| n.min(sec_end)),
            };
            let (func, targets) = walk(img, s, end, self.pdata.contains_key(&s));
            self.an.functions.insert(s, func);
            for t in targets {
                if !img.plausible_start(t) {
                    self.an.rejected.insert(t);
                    continue;
                }
                let fresh = !self.an.seeds.contains_key(&t);
                self.add(t, SEED_TAIL);
                if fresh {
                    // A new seed shrinks the range of the function without .pdata containing it.
                    if let Some((&pb, pf)) = self.an.functions.range(..t).next_back() {
                        if !pf.pdata && pf.end > t {
                            self.queue.push(pb);
                        }
                    }
                }
            }
        }
    }
}

/// Candidate code addresses found in data (aligned words of the data sections) and in
/// code (`lis` + `addi`/`ori` pairs), with the seed bit that found them.
fn data_candidates(img: &Image) -> BTreeMap<u32, u8> {
    let mut c: BTreeMap<u32, u8> = BTreeMap::new();
    for &(s, e) in &img.data_ranges {
        let mut a = s;
        while a < e {
            if let Some(v) = img.word(a).filter(|&v| img.plausible_start(v)) {
                *c.entry(v).or_default() |= SEED_DATA;
            }
            a += 4;
        }
    }
    for &(s, e) in &img.exec {
        let mut a = s;
        while a < e {
            let w = img.word(a).unwrap_or(0);
            // lis rD, hi (addis rD, 0, hi)
            if w >> 26 == 15 && (w >> 16) & 31 == 0 {
                let (rd, hi) = ((w >> 21) & 31, w << 16);
                // The constant may be used far from its `lis` (a compiler hoists the high halves of a table of
                // addresses to the top of the function): follow the register to the end of the basic block or its
                // redefinition, 96 instructions at most.
                for k in 1..=96u32 {
                    let Some(n) = img.word(a + 4 * k) else { break };
                    let (op, rs, ra) = (n >> 26, (n >> 21) & 31, (n >> 16) & 31);
                    // addi rX, rD, lo (source in RA) / ori rX, rD, lo (source in RS)
                    let v = match op {
                        14 if ra == rd => Some(hi.wrapping_add(i32::from(n as u16 as i16) as u32)),
                        24 if rs == rd => Some(hi | (n & 0xffff)),
                        _ => None,
                    };
                    if let Some(v) = v.filter(|&v| img.plausible_start(v)) {
                        *c.entry(v).or_default() |= SEED_CODE;
                    }
                    // Only certain redefinitions stop the search: a stale register adds a bogus candidate at worst,
                    // which `plausible_start` and the body checks reject.
                    let redefined = match op {
                        14 | 15 | 32..=35 | 40..=43 => rs == rd, // addi, addis, loads: RT is bits 21..25
                        24 => ra == rd,                          // ori: RA is the destination
                        _ => false,
                    };
                    // An unconditional branch ends the block; a call too, except for the non-volatile registers.
                    let ends = (op == 18 && (n & 1 == 0 || rd < 14)) || (op == 19 && matches!((n >> 1) & 0x3ff, 16 | 528) && n & 1 == 0);
                    if redefined || ends {
                        break;
                    }
                }
            }
            a += 4;
        }
    }
    c
}

/// Runs the analysis. `extra` addresses are added as seeds.
pub fn analyse(img: &Image, extra: &[u32]) -> Analysis {
    let mut st = State {
        img,
        an: Analysis::default(),
        queue: Vec::new(),
        pdata: img.pdata.iter().copied().collect(),
        thunks: img.thunk_addrs(),
    };
    if let Some(e) = img.entry.filter(|&e| img.plausible_start(e)) {
        st.add(e, SEED_ENTRY);
    }
    for &(b, _) in &img.pdata {
        if img.plausible_start(b) {
            st.add(b, SEED_PDATA);
        }
    }
    for &a in extra {
        if img.plausible_start(a) {
            st.add(a, SEED_EXTRA);
        }
    }
    for &(_, a) in &img.exports {
        if img.plausible_start(a) {
            st.add(a, SEED_EXPORT);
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
                        st.add(t, SEED_SWEEP);
                    } else {
                        st.an.rejected.insert(t);
                    }
                }
            }
            a += 4;
        }
    }
    st.drain();
    // Code addresses found in data and in code. Jump table entries and other addresses inside
    // known bodies are not function starts, so a candidate is kept only when it is not inside a
    // `.pdata` range or a discovered body. New functions can cover more candidates: repeat.
    let cands = data_candidates(img);
    loop {
        let covered: HashSet<u32> = st.an.functions.values().flat_map(|f| f.addrs.iter().copied()).collect();
        let inside_pdata = |a: u32| {
            let i = img.pdata.partition_point(|&(b, _)| b <= a);
            i > 0 && img.pdata[i - 1].0 != a && a < img.pdata[i - 1].1
        };
        let fresh: Vec<(u32, u8)> = cands
            .iter()
            .filter(|&(a, _)| {
                !st.an.seeds.contains_key(a) && !st.an.rejected.contains(a) && !inside_pdata(*a) && !covered.contains(a)
            })
            .map(|(&a, &b)| (a, b))
            .collect();
        if fresh.is_empty() {
            break;
        }
        for (a, bit) in fresh {
            st.add(a, bit);
        }
        st.drain();
    }
    // What is left uncovered after a terminator is code only reached through computed addresses, such as
    // the cases of a switch whose table has no bound check: a function each, so an indirect call finds it.
    // Walking one start usually covers its neighbours: repeat until nothing is left.
    loop {
        let fresh = gap_starts(&st);
        if fresh.is_empty() {
            break;
        }
        for a in fresh {
            st.add(a, SEED_GAP);
        }
        st.drain();
    }
    st.an
}

/// The first possible function start of every uncovered run of code outside `.pdata`: it follows padding or
/// an instruction that does not fall through, and it is not itself a code address (a table inside the code).
fn gap_starts(st: &State) -> Vec<u32> {
    let img = st.img;
    let covered: HashSet<u32> = st.an.functions.values().flat_map(|f| f.addrs.iter().copied()).collect();
    let mut out = Vec::new();
    for &(s, e) in &img.exec {
        let mut taken = false;
        for a in (s + 4..e).step_by(4) {
            let i = img.pdata.partition_point(|&(b, _)| b <= a);
            if covered.contains(&a) || (i > 0 && a < img.pdata[i - 1].1) {
                taken = false;
                continue;
            }
            if taken || st.an.seeds.contains_key(&a) || !img.plausible_start(a) || img.word(a).is_some_and(|w| img.plausible_start(w)) {
                continue;
            }
            let prev = img.word(a - 4).unwrap_or(0);
            let insn = decode(prev, a - 4);
            if prev != 0 && (!insn.is_valid() || falls_through(&insn)) {
                continue;
            }
            let t = st.thunks.partition_point(|&t| t <= a);
            if t > 0 && a < st.thunks[t - 1] + 16 {
                continue;
            }
            out.push(a);
            taken = true;
        }
    }
    out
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
                    } else if bo_always(bo_of(&insn)) {
                        match crate::jumptable::resolve(img, a, begin, end) {
                            Some(ts) => {
                                for &t in &ts {
                                    if t >= begin && t < end {
                                        work.push(t);
                                    } else {
                                        targets.push(t);
                                    }
                                }
                                f.tables.insert(a, ts);
                            }
                            None => f.unresolved.push(a),
                        }
                    } else {
                        f.unresolved.push(a);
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
