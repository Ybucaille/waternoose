//! Two watches on guest physical memory, both done with page protections in all three physical views.
//!
//! The one-shot read watch: the GPU uses it to learn whether the CPU ever reads a texture it renders into (the
//! console writes such memory, this runtime only does when somebody reads it). An armed range is made
//! inaccessible; the first access restores it.
//!
//! Write tracking, by granules of 16 KiB: the GPU keeps converted geometry for as long as its guest bytes do not
//! change. A tracked granule is read-only; the first write makes it writable again and bumps its generation and
//! the global [`epoch`]. Only CPU writes are seen: a system call writing into a tracked page would fail with
//! `EFAULT` instead. None writes guest memory today (files are read into host buffers and copied).
//!
//! An armed page stays inaccessible whatever its tracking says. All protection changes are made under one lock,
//! which the fault handler takes too: nothing may touch guest memory while holding it.

use crate::mem;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering::SeqCst};
use std::sync::{Mutex, MutexGuard};

pub const GRANULE: u32 = 1 << GRANULE_SHIFT;
const GRANULE_SHIFT: u32 = 14;
const GRANULES: usize = mem::PHYS_SIZE >> GRANULE_SHIFT;

/// Tracking state of a granule: never tracked, written since, read-only.
const NEVER: u8 = 0;
const WRITTEN: u8 = 1;
const PROTECTED: u8 = 2;

/// A granule written this many times, each within [`HOT_GAP`] ticks of the last, holds data that keeps
/// changing: it is left writable for [`HOT_TICKS`] ticks.
const HOT_WRITES: u32 = 4;
const HOT_GAP: u32 = 120;
const HOT_TICKS: u32 = 240;

struct Granule {
    state: AtomicU8,
    generation: AtomicU32,
    writes: AtomicU32,
    last_write: AtomicU32,
    hot_until: AtomicU32,
}

static TABLE: [Granule; GRANULES] = [const {
    Granule { state: AtomicU8::new(NEVER), generation: AtomicU32::new(0), writes: AtomicU32::new(0), last_write: AtomicU32::new(0), hot_until: AtomicU32::new(0) }
}; GRANULES];
static EPOCH: AtomicU64 = AtomicU64::new(0);
/// Coarse time (frames), for the hot granules.
static TICK: AtomicU32 = AtomicU32::new(0);
static WRITE_FAULTS: AtomicU64 = AtomicU64::new(0);

struct Watch {
    phys: u32,
    len: u32,
    armed: bool,
    read: bool,
}

/// Entries are kept once disarmed: a second thread may already be faulting on the same page.
static WATCHES: Mutex<Vec<Watch>> = Mutex::new(Vec::new());

fn watches() -> MutexGuard<'static, Vec<Watch>> {
    WATCHES.lock().unwrap_or_else(|e| e.into_inner())
}

fn protect(phys: u32, len: u32, prot: libc::c_int) {
    for view in 0..mem::PHYS_VIEWS.len() {
        // SAFETY: a page-aligned range inside a mapped physical view; only its protection changes.
        let r = unsafe { libc::mprotect(mem::ptr(mem::physical_to_view(phys, view)).cast(), len as usize, prot) };
        assert!(r == 0, "mprotect of physical {phys:#x}+{len:#x}: {}", std::io::Error::last_os_error());
    }
}

/// Gives the pages of `[phys, phys + len)` the protection their watches and tracking ask for.
fn apply(watches: &[Watch], phys: u32, len: u32) {
    let prot_of = |page: u32| {
        if watches.iter().any(|e| e.armed && page >= e.phys && page - e.phys < e.len) {
            libc::PROT_NONE
        } else if TABLE[(page >> GRANULE_SHIFT) as usize].state.load(SeqCst) == PROTECTED {
            libc::PROT_READ
        } else {
            libc::PROT_READ | libc::PROT_WRITE
        }
    };
    let end = phys + len;
    let mut start = phys;
    while start < end {
        let prot = prot_of(start);
        let mut next = start + mem::PAGE;
        while next < end && prot_of(next) == prot {
            next += mem::PAGE;
        }
        protect(start, next - start, prot);
        start = next;
    }
}

/// True when `len` bytes at physical address `phys` can be watched (whole pages, mapped in every view).
pub fn watchable(phys: u32, len: u32) -> bool {
    phys >= mem::E0_PHYS_OFFSET && phys.is_multiple_of(mem::PAGE) && len > 0 && u64::from(phys) + u64::from(len.next_multiple_of(mem::PAGE)) <= mem::PHYS_SIZE as u64
}

/// Watches `len` bytes at `phys` (see [`watchable`]) for the next access.
pub fn arm(phys: u32, len: u32) {
    let len = len.next_multiple_of(mem::PAGE);
    let mut w = watches();
    match w.iter_mut().find(|e| e.phys == phys && e.len == len) {
        Some(e) => e.armed = true,
        None => w.push(Watch { phys, len, armed: true, read: false }),
    }
    apply(&w, phys, len);
}

/// Stops watching the range starting at `phys`.
pub fn disarm(phys: u32) {
    let mut w = watches();
    for i in 0..w.len() {
        if w[i].phys == phys && w[i].armed {
            w[i].armed = false;
            apply(&w, phys, w[i].len);
        }
    }
}

/// True when the range starting at `phys` has been read while it was watched.
pub fn was_read(phys: u32) -> bool {
    watches().iter().any(|e| e.phys == phys && e.read)
}

/// The granules covering `len` bytes at physical address `phys`, `None` when they cannot be tracked.
pub fn granules(phys: u32, len: u32) -> Option<std::ops::RangeInclusive<u16>> {
    // The first granule is never allocated, and the third view does not map its first page.
    if phys < GRANULE || len == 0 || u64::from(phys) + u64::from(len) > mem::PHYS_SIZE as u64 {
        return None;
    }
    Some((phys >> GRANULE_SHIFT) as u16..=((phys + len - 1) >> GRANULE_SHIFT) as u16)
}

/// Makes the granules read-only and appends each one's generation to `out`: bytes copied afterwards are those
/// of that generation. False, with nothing appended, when one of them is being written too often to be worth it.
pub fn track(list: &[u16], out: &mut Vec<(u16, u32)>) -> bool {
    let tick = TICK.load(SeqCst);
    if list.iter().any(|&g| TABLE[usize::from(g)].hot_until.load(SeqCst) > tick) {
        return false;
    }
    let w = watches();
    // Consecutive granules are protected together: one system call per view and run.
    let protect_run = |run: std::ops::Range<u32>| {
        if !run.is_empty() {
            apply(&w, run.start << GRANULE_SHIFT, (run.end - run.start) << GRANULE_SHIFT);
        }
    };
    let mut run = 0..0;
    for &g in list {
        let t = &TABLE[usize::from(g)];
        if t.state.load(SeqCst) != PROTECTED {
            t.state.store(PROTECTED, SeqCst);
            let g = u32::from(g);
            if g != run.end || run.is_empty() {
                protect_run(run);
                run = g..g;
            }
            run.end = g + 1;
        }
        out.push((g, t.generation.load(SeqCst)));
    }
    protect_run(run);
    true
}

/// Changes whenever a tracked granule is written: while it has not, every generation is what it was.
#[inline]
pub fn epoch() -> u64 {
    EPOCH.load(SeqCst)
}

/// True when none of the granules has been written since [`track`] gave these generations.
pub fn unchanged(list: &[(u16, u32)]) -> bool {
    list.iter().all(|&(g, generation)| TABLE[usize::from(g)].generation.load(SeqCst) == generation)
}

/// Advances the coarse clock of the hot granules (once per frame).
pub fn tick() {
    TICK.fetch_add(1, SeqCst);
}

/// Writes caught in tracked granules since the last call.
pub fn take_write_faults() -> u64 {
    WRITE_FAULTS.swap(0, SeqCst)
}

/// A write reached a protected granule (the caller holds the lock and restores the protection).
fn written(g: usize) {
    let t = &TABLE[g];
    t.state.store(WRITTEN, SeqCst);
    t.generation.fetch_add(1, SeqCst);
    EPOCH.fetch_add(1, SeqCst);
    WRITE_FAULTS.fetch_add(1, SeqCst);
    let tick = TICK.load(SeqCst);
    let close = tick.wrapping_sub(t.last_write.swap(tick, SeqCst)) <= HOT_GAP;
    let writes = if close { t.writes.load(SeqCst) + 1 } else { 1 };
    t.writes.store(writes, SeqCst);
    if writes >= HOT_WRITES {
        t.writes.store(0, SeqCst);
        t.hot_until.store(tick.saturating_add(HOT_TICKS), SeqCst);
    }
}

/// Called on a fault at guest address `ea`: true when it was a watched or tracked access, to be retried.
pub(crate) fn fault(ea: u32, write: bool) -> bool {
    if ea < mem::PHYS_VIEWS[0] {
        return false;
    }
    let p = mem::physical_address(ea);
    if p as usize >= mem::PHYS_SIZE {
        return false;
    }
    let mut w = watches();
    let mut known = false;
    let g = (p >> GRANULE_SHIFT) as usize;
    // Another thread may have released the granule between this fault and the lock: retry all the same.
    if TABLE[g].state.load(SeqCst) != NEVER {
        known = true;
        if write && TABLE[g].state.load(SeqCst) == PROTECTED {
            written(g);
            apply(&w, (g as u32) << GRANULE_SHIFT, GRANULE);
        }
    }
    for i in 0..w.len() {
        if p < w[i].phys || p - w[i].phys >= w[i].len {
            continue;
        }
        known = true;
        if w[i].armed {
            w[i].armed = false;
            w[i].read |= !write;
            let (phys, len) = (w[i].phys, w[i].len);
            apply(&w, phys, len);
        }
    }
    known
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_read_through_any_view_is_seen_once() {
        mem::init().unwrap();
        crate::rt::install_fault_handler();
        let p = mem::phys_alloc(0x2000, 0x1000).unwrap();
        mem::w32(mem::physical_to_view(p, 0) + 0x1004, 7);
        arm(p, 0x1008);
        assert!(!was_read(p));
        assert_eq!(mem::r32(mem::physical_to_view(p, 1) + 0x1004), 7);
        assert!(was_read(p));
        assert_eq!(mem::r32(mem::physical_to_view(p, 2) + 0x1004), 7);
        mem::phys_free(p, 0x2000);
    }

    fn setup() {
        mem::init().unwrap();
        crate::rt::install_fault_handler();
    }

    fn generations(phys: u32, len: u32) -> Vec<(u16, u32)> {
        let mut out = Vec::new();
        assert!(track(&granules(phys, len).unwrap().collect::<Vec<_>>(), &mut out));
        out
    }

    #[test]
    fn a_write_through_any_view_changes_the_generation() {
        setup();
        let p = mem::phys_alloc(GRANULE, GRANULE).unwrap();
        for view in 0..3 {
            let seen = generations(p, GRANULE);
            let before = epoch();
            assert_eq!(mem::r32(mem::physical_to_view(p, view) + 8), if view == 0 { 0 } else { view as u32 - 1 });
            assert!(unchanged(&seen), "a read is not a write");
            mem::w32(mem::physical_to_view(p, view) + 8, view as u32);
            assert!(!unchanged(&seen));
            assert_ne!(epoch(), before);
        }
        mem::phys_free(p, GRANULE);
    }

    #[test]
    fn tracking_and_the_read_watch_share_pages() {
        setup();
        let p = mem::phys_alloc(2 * GRANULE, GRANULE).unwrap();
        let ea = mem::physical_to_view(p, 0);
        // Armed first: tracking must not make the pages readable again.
        arm(p, 0x2000);
        let seen = generations(p, GRANULE);
        assert_eq!(mem::r32(ea), 0);
        assert!(was_read(p), "the read watch survives tracking");
        assert!(unchanged(&seen));
        // Released by the read, the page is still read-only.
        mem::w32(ea, 1);
        assert!(!unchanged(&seen));
        // Tracked first, then armed and disarmed: the write is still seen.
        let seen = generations(p, GRANULE);
        arm(p, 0x2000);
        disarm(p);
        mem::w32(ea, 2);
        assert!(!unchanged(&seen));
        // A write that hits both.
        let seen = generations(p + GRANULE, 4);
        arm(p + GRANULE, 0x1000);
        mem::w32(ea + GRANULE, 3);
        assert!(!unchanged(&seen));
        assert!(!was_read(p + GRANULE));
        assert_eq!(mem::r32(ea + GRANULE), 3);
        mem::phys_free(p, 2 * GRANULE);
    }

    #[test]
    fn writes_from_several_threads_are_all_caught() {
        setup();
        let p = mem::phys_alloc(4 * GRANULE, GRANULE).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            let writers: Vec<_> = (0..3)
                .map(|view| {
                    s.spawn(move || {
                        for k in 0..20_000u32 {
                            mem::w32(mem::physical_to_view(p, view) + (k % 4) * GRANULE + 4 * view as u32, k);
                        }
                    })
                })
                .collect();
            let stop = &stop;
            s.spawn(move || {
                while !stop.load(SeqCst) {
                    let mut out = Vec::new();
                    track(&granules(p, 4 * GRANULE).unwrap().collect::<Vec<_>>(), &mut out);
                }
            });
            for w in writers {
                w.join().unwrap();
            }
            stop.store(true, SeqCst);
        });
        // Whatever the interleaving left, a tracked granule still catches the next write.
        for _ in 0..HOT_TICKS {
            tick();
        }
        let seen = generations(p, 4);
        mem::w32(mem::physical_to_view(p, 2), 9);
        assert!(!unchanged(&seen));
        mem::phys_free(p, 4 * GRANULE);
    }

    #[test]
    fn a_granule_written_over_and_over_is_given_up() {
        setup();
        let p = mem::phys_alloc(GRANULE, GRANULE).unwrap();
        let list: Vec<u16> = granules(p, GRANULE).unwrap().collect();
        let mut tries = 0;
        while track(&list, &mut Vec::new()) {
            mem::w32(mem::physical_to_view(p, 0), tries);
            tries += 1;
            assert!(tries < 100);
        }
        mem::phys_free(p, GRANULE);
    }
}
