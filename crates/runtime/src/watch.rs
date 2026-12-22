//! One-shot read watch on guest physical memory. The GPU uses it to learn whether the CPU ever reads a
//! texture it renders into: the console writes such memory, this runtime only does when somebody reads it.
//! An armed range is made inaccessible in all three physical views; the first access restores it.

use crate::mem;
use std::sync::{Mutex, MutexGuard};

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
    protect(phys, len, libc::PROT_NONE);
}

/// Stops watching the range starting at `phys`.
pub fn disarm(phys: u32) {
    for e in watches().iter_mut().filter(|e| e.phys == phys && e.armed) {
        e.armed = false;
        protect(e.phys, e.len, libc::PROT_READ | libc::PROT_WRITE);
    }
}

/// True when the range starting at `phys` has been read while it was watched.
pub fn was_read(phys: u32) -> bool {
    watches().iter().any(|e| e.phys == phys && e.read)
}

/// Called on a fault at guest address `ea`: true when it was a watched access, to be retried.
pub(crate) fn fault(ea: u32, write: bool) -> bool {
    if ea < mem::PHYS_VIEWS[0] {
        return false;
    }
    let p = mem::physical_address(ea);
    let mut known = false;
    for e in watches().iter_mut().filter(|e| p >= e.phys && p - e.phys < e.len) {
        known = true;
        if e.armed {
            e.armed = false;
            e.read |= !write;
            protect(e.phys, e.len, libc::PROT_READ | libc::PROT_WRITE);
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
}
