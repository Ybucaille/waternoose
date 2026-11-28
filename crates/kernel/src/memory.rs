//! Virtual and physical memory services (`Nt*VirtualMemory`, `Mm*`).

use crate::sync::{STATUS_INVALID_PARAMETER, STATUS_SUCCESS};
use runtime::mem;
use std::collections::BTreeMap;
use std::sync::Mutex;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const MEM_FREE: u32 = 0x10000;
const MEM_PRIVATE: u32 = 0x20000;
const PAGE_READWRITE: u32 = 4;
const X_MEM_LARGE_PAGES: u32 = 0x2000_0000;
const X_MEM_16MB_PAGES: u32 = 0x4000_0000;
const STATUS_NO_MEMORY: u32 = 0xC000_0017;

#[derive(Default)]
struct Regions {
    /// Guest virtual reservations: base -> size.
    virt: BTreeMap<u32, u32>,
    /// Physical allocations: guest address -> (physical offset, size).
    phys: BTreeMap<u32, (u32, u32)>,
}

static REGIONS: Mutex<Regions> = Mutex::new(Regions { virt: BTreeMap::new(), phys: BTreeMap::new() });

fn containing(r: &Regions, addr: u32) -> Option<(u32, u32)> {
    r.virt.range(..=addr).next_back().filter(|(&b, &s)| addr < b + s).map(|(&b, &s)| (b, s))
}

/// NtAllocateVirtualMemory(base*, size*, type, protect).
pub fn allocate_virtual(base_ptr: u32, size_ptr: u32, alloc_type: u32) -> u32 {
    let (base, size) = (mem::r32(base_ptr), mem::r32(size_ptr));
    if size == 0 || alloc_type & (MEM_COMMIT | MEM_RESERVE) == 0 {
        return STATUS_INVALID_PARAMETER;
    }
    let mut r = REGIONS.lock().unwrap();
    let size = (size + 0xFFF) & !0xFFF;
    if base != 0 {
        if let Some((b, s)) = containing(&r, base) {
            // Committing inside a reservation: everything is already committed.
            if u64::from(base) + u64::from(size) > u64::from(b) + u64::from(s) {
                return STATUS_INVALID_PARAMETER;
            }
            mem::w32(size_ptr, size);
            return STATUS_SUCCESS;
        }
        let base = base & !0xFFF;
        return match mem::vmem_alloc(base, size, 0x1000) {
            Some(a) => {
                r.virt.insert(a, size);
                mem::w32(base_ptr, a);
                mem::w32(size_ptr, size);
                STATUS_SUCCESS
            }
            None => STATUS_NO_MEMORY,
        };
    }
    match mem::vmem_alloc(0, size, 0x10000) {
        Some(a) => {
            r.virt.insert(a, size);
            mem::w32(base_ptr, a);
            mem::w32(size_ptr, size);
            STATUS_SUCCESS
        }
        None => STATUS_NO_MEMORY,
    }
}

/// NtFreeVirtualMemory(base*, size*, type).
pub fn free_virtual(base_ptr: u32, size_ptr: u32, free_type: u32) -> u32 {
    let base = mem::r32(base_ptr);
    let mut r = REGIONS.lock().unwrap();
    if free_type & MEM_RELEASE != 0 {
        return match r.virt.remove(&base) {
            Some(size) => {
                mem::vmem_free(base, size);
                if size_ptr != 0 {
                    mem::w32(size_ptr, size);
                }
                STATUS_SUCCESS
            }
            None => STATUS_INVALID_PARAMETER,
        };
    }
    // MEM_DECOMMIT: pages stay committed, which is invisible to the guest.
    let _ = MEM_DECOMMIT;
    STATUS_SUCCESS
}

/// NtQueryVirtualMemory(base, MEMORY_BASIC_INFORMATION*).
pub fn query_virtual(addr: u32, out: u32) -> u32 {
    let r = REGIONS.lock().unwrap();
    let (base, size, state) = match containing(&r, addr) {
        Some((b, s)) => (b, s, MEM_COMMIT),
        None => (addr & !0xFFF, 0x1000, MEM_FREE),
    };
    mem::w32(out, addr & !0xFFF);
    mem::w32(out + 4, if state == MEM_FREE { 0 } else { base });
    mem::w32(out + 8, if state == MEM_FREE { 0 } else { PAGE_READWRITE });
    mem::w32(out + 12, if state == MEM_FREE { size } else { base + size - (addr & !0xFFF) });
    mem::w32(out + 16, state);
    mem::w32(out + 20, if state == MEM_FREE { 1 } else { PAGE_READWRITE });
    mem::w32(out + 24, if state == MEM_FREE { 0 } else { MEM_PRIVATE });
    STATUS_SUCCESS
}

/// MmAllocatePhysicalMemoryEx(type, size, protect, min, max, alignment): returns a guest address.
pub fn allocate_physical(size: u32, protect: u32, alignment: u32) -> u32 {
    let (page, view) = if protect & X_MEM_LARGE_PAGES != 0 {
        (0x10000, 0)
    } else if protect & X_MEM_16MB_PAGES != 0 {
        (0x100_0000, 1)
    } else {
        (0x1000, 2)
    };
    let size = size.div_ceil(page) * page;
    let align = alignment.max(page);
    match mem::phys_alloc(size, align) {
        Some(p) => {
            let addr = mem::physical_to_view(p, view);
            REGIONS.lock().unwrap().phys.insert(addr, (p, size));
            addr
        }
        None => 0,
    }
}

pub fn free_physical(addr: u32) {
    if let Some((p, size)) = REGIONS.lock().unwrap().phys.remove(&addr) {
        mem::phys_free(p, size);
    }
}

crate::exports! { EXPORTS;
    0x00cc, xboxkrnl_00cc, "NtAllocateVirtualMemory", |c| { let r = allocate_virtual(c.arg(3), c.arg(4), c.arg(5)); c.ret(r) };
    0x00dc, xboxkrnl_00dc, "NtFreeVirtualMemory", |c| { let r = free_virtual(c.arg(3), c.arg(4), c.arg(5)); c.ret(r) };
    0x00ee, xboxkrnl_00ee, "NtQueryVirtualMemory", |c| { let r = query_virtual(c.arg(3), c.arg(4)); c.ret(r) };
    0x00ba, xboxkrnl_00ba, "MmAllocatePhysicalMemoryEx", |c| { let r = allocate_physical(c.arg(4), c.arg(5), c.arg(8)); c.ret(r) };
    0x00bd, xboxkrnl_00bd, "MmFreePhysicalMemory", |c| free_physical(c.arg(4));
    0x00be, xboxkrnl_00be, "MmGetPhysicalAddress", |c| { let r = mem::physical_address(c.arg(3)); c.ret(r) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_reserve_commit_free() {
        mem::init().unwrap();
        let p = mem::sys_alloc(16, 8);
        mem::w32(p, 0);
        mem::w32(p + 4, 0x2345);
        assert_eq!(allocate_virtual(p, p + 4, MEM_RESERVE | MEM_COMMIT), 0);
        let base = mem::r32(p);
        assert_eq!(mem::r32(p + 4), 0x3000);
        assert_eq!(base % 0x10000, 0);
        mem::w32(base + 0x2000, 7);
        // commit a subrange of the reservation
        mem::w32(p, base + 0x1000);
        mem::w32(p + 4, 0x1000);
        assert_eq!(allocate_virtual(p, p + 4, MEM_COMMIT), 0);
        let q = mem::sys_alloc(32, 8);
        assert_eq!(query_virtual(base + 0x10, q), 0);
        assert_eq!(mem::r32(q + 16), MEM_COMMIT);
        mem::w32(p, base);
        assert_eq!(free_virtual(p, p + 4, MEM_RELEASE), 0);
        assert_eq!(query_virtual(base, q), 0);
        assert_eq!(mem::r32(q + 16), MEM_FREE);
    }

    #[test]
    fn physical_views_and_address() {
        mem::init().unwrap();
        let a = allocate_physical(0x2000, X_MEM_LARGE_PAGES | 4, 0);
        assert!((0xA000_0000..0xC000_0000).contains(&a));
        mem::w32(a, 0xCAFE_F00D);
        let phys = mem::physical_address(a);
        assert_eq!(mem::r32(mem::physical_to_view(phys, 2)), 0xCAFE_F00D);
        free_physical(a);
        let b = allocate_physical(0x1000, 4, 0x4000);
        assert!(b >= 0xE000_0000 && mem::physical_address(b).is_multiple_of(0x4000));
    }
}
