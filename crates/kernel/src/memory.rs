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
const STATUS_CONFLICTING_ADDRESSES: u32 = 0xC000_0018;
const STATUS_UNABLE_TO_FREE_VM: u32 = 0xC000_001A;

/// State of one page of a reservation.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Page {
    committed: bool,
    protect: u32,
}

const RESERVED_PAGE: Page = Page { committed: false, protect: 0 };

/// One guest virtual reservation with per-page bookkeeping (host memory stays mapped RW).
struct Reservation {
    size: u32,
    page_size: u32,
    pages: Vec<Page>,
}

impl Reservation {
    fn index(&self, base: u32, addr: u32) -> usize {
        ((addr - base) / self.page_size) as usize
    }
}

#[derive(Default)]
struct Regions {
    /// Guest virtual reservations by base address.
    virt: BTreeMap<u32, Reservation>,
    /// Physical allocations: guest address -> (physical offset, size).
    phys: BTreeMap<u32, (u32, u32)>,
}

static REGIONS: Mutex<Regions> = Mutex::new(Regions { virt: BTreeMap::new(), phys: BTreeMap::new() });

fn containing(r: &Regions, addr: u32) -> Option<(u32, &Reservation)> {
    r.virt.range(..=addr).next_back().filter(|(&b, v)| u64::from(addr) < u64::from(b) + u64::from(v.size)).map(|(&b, v)| (b, v))
}

fn vmtrace() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("WN_VMTRACE").is_some())
}

/// NtAllocateVirtualMemory(base*, size*, type, protect).
pub fn allocate_virtual(base_ptr: u32, size_ptr: u32, alloc_type: u32, protect: u32) -> u32 {
    let (b0, s0) = (mem::r32(base_ptr), mem::r32(size_ptr));
    let r = allocate_virtual_inner(base_ptr, size_ptr, alloc_type, protect);
    if vmtrace() {
        eprintln!(
            "[vm] alloc {b0:#x}+{s0:#x} type={alloc_type:#x} prot={protect:#x} -> {:#x}+{:#x} status={r:#x}",
            mem::r32(base_ptr),
            mem::r32(size_ptr)
        );
    }
    r
}

fn allocate_virtual_inner(base_ptr: u32, size_ptr: u32, alloc_type: u32, protect: u32) -> u32 {
    let (base, size) = (mem::r32(base_ptr), mem::r32(size_ptr));
    if size == 0 || alloc_type & (MEM_COMMIT | MEM_RESERVE) == 0 {
        return STATUS_INVALID_PARAMETER;
    }
    let page_size = if alloc_type & X_MEM_LARGE_PAGES != 0 { 0x10000 } else { 0x1000 };
    let prot = if protect & 0xFF == 0 { PAGE_READWRITE } else { protect & 0xFFF };
    let commit = alloc_type & MEM_COMMIT != 0;
    let mut r = REGIONS.lock().unwrap();
    if base != 0 {
        let start = base & !(page_size - 1);
        let Some(end) = base.checked_add(size).and_then(|e| e.checked_add(page_size - 1)).map(|e| e & !(page_size - 1)) else {
            return STATUS_INVALID_PARAMETER;
        };
        if let Some((b, res)) = containing(&r, start) {
            // Inside an existing reservation: only a pure commit is allowed, and it must fit.
            if alloc_type & MEM_RESERVE != 0 || u64::from(end) > u64::from(b) + u64::from(res.size) {
                return STATUS_CONFLICTING_ADDRESSES;
            }
            let (first, last) = (res.index(b, start), res.index(b, end - 1) + 1);
            let res = r.virt.get_mut(&b).unwrap();
            for p in &mut res.pages[first..last] {
                *p = Page { committed: true, protect: prot };
            }
            mem::w32(base_ptr, start);
            mem::w32(size_ptr, end - start);
            return STATUS_SUCCESS;
        }
        let size = end - start;
        return match mem::vmem_alloc(start, size, 0x1000) {
            Some(a) => insert(&mut r, a, size, page_size, commit.then_some(prot), base_ptr, size_ptr),
            None => STATUS_CONFLICTING_ADDRESSES,
        };
    }
    let size = size.div_ceil(page_size) * page_size;
    match mem::vmem_alloc_pages(0, size, 0x10000.max(page_size), page_size >= 0x10000) {
        Some(a) => insert(&mut r, a, size, page_size, commit.then_some(prot), base_ptr, size_ptr),
        None => STATUS_NO_MEMORY,
    }
}

fn insert(r: &mut Regions, base: u32, size: u32, page_size: u32, commit: Option<u32>, base_ptr: u32, size_ptr: u32) -> u32 {
    let page = commit.map_or(RESERVED_PAGE, |protect| Page { committed: true, protect });
    r.virt.insert(base, Reservation { size, page_size, pages: vec![page; (size / page_size) as usize] });
    mem::w32(base_ptr, base);
    mem::w32(size_ptr, size);
    STATUS_SUCCESS
}

/// NtFreeVirtualMemory(base*, size*, type).
pub fn free_virtual(base_ptr: u32, size_ptr: u32, free_type: u32) -> u32 {
    let (b0, s0) = (mem::r32(base_ptr), if size_ptr != 0 { mem::r32(size_ptr) } else { 0 });
    let r = free_virtual_inner(base_ptr, size_ptr, free_type);
    if vmtrace() {
        eprintln!("[vm] free {b0:#x}+{s0:#x} type={free_type:#x} -> {:#x} status={r:#x}", mem::r32(base_ptr));
    }
    r
}

fn free_virtual_inner(base_ptr: u32, size_ptr: u32, free_type: u32) -> u32 {
    let (base, size) = (mem::r32(base_ptr), if size_ptr != 0 { mem::r32(size_ptr) } else { 0 });
    let mut r = REGIONS.lock().unwrap();
    if free_type & MEM_RELEASE != 0 {
        if size != 0 {
            return STATUS_INVALID_PARAMETER;
        }
        return match r.virt.remove(&base) {
            Some(res) => {
                mem::vmem_free(base, res.size);
                if size_ptr != 0 {
                    mem::w32(size_ptr, res.size);
                }
                STATUS_SUCCESS
            }
            None => STATUS_UNABLE_TO_FREE_VM,
        };
    }
    if free_type & MEM_DECOMMIT == 0 {
        return STATUS_INVALID_PARAMETER;
    }
    let Some((rb, res)) = containing(&r, base) else {
        return STATUS_UNABLE_TO_FREE_VM;
    };
    let (ps, rsize) = (res.page_size, res.size);
    let start = base & !(ps - 1);
    let end = if size == 0 {
        rb + rsize
    } else {
        match base.checked_add(size).and_then(|e| e.checked_add(ps - 1)) {
            Some(e) => e & !(ps - 1),
            None => return STATUS_INVALID_PARAMETER,
        }
    };
    if u64::from(end) > u64::from(rb) + u64::from(rsize) {
        return STATUS_UNABLE_TO_FREE_VM;
    }
    let (first, last) = (res.index(rb, start), res.index(rb, end - 1) + 1);
    let res = r.virt.get_mut(&rb).unwrap();
    for (i, p) in res.pages[first..last].iter_mut().enumerate() {
        if p.committed {
            *p = RESERVED_PAGE;
            mem::fill(start + i as u32 * ps, 0, ps as usize);
        }
    }
    mem::w32(base_ptr, start);
    if size_ptr != 0 {
        mem::w32(size_ptr, end - start);
    }
    STATUS_SUCCESS
}

/// NtQueryVirtualMemory(base, MEMORY_BASIC_INFORMATION*).
pub fn query_virtual(addr: u32, out: u32) -> u32 {
    let r = query_virtual_inner(addr, out);
    if vmtrace() {
        eprintln!(
            "[vm] query {addr:#x} -> base={:#x} alloc={:#x} size={:#x} state={:#x} prot={:#x}",
            mem::r32(out),
            mem::r32(out + 4),
            mem::r32(out + 12),
            mem::r32(out + 16),
            mem::r32(out + 20)
        );
    }
    r
}

fn query_virtual_inner(addr: u32, out: u32) -> u32 {
    let r = REGIONS.lock().unwrap();
    // (base, allocation base, allocation protect, size, state, protect, type)
    let info = match containing(&r, addr) {
        Some((b, res)) => {
            let ps = res.page_size;
            let start = addr & !(ps - 1);
            let first = res.index(b, start);
            let cur = res.pages[first];
            let run = res.pages[first..].iter().take_while(|p| **p == cur).count() as u32;
            let (state, protect) = if cur.committed { (MEM_COMMIT, cur.protect) } else { (MEM_RESERVE, 0) };
            (start, b, PAGE_READWRITE, run * ps, state, protect, MEM_PRIVATE)
        }
        None => {
            let start = addr & !0xFFF;
            let size = match r.virt.range(addr..).next() {
                Some((&next, _)) => next - start,
                None => 0u32.wrapping_sub(start),
            };
            (start, 0, 0, size, MEM_FREE, 1, 0)
        }
    };
    for (i, v) in [info.0, info.1, info.2, info.3, info.4, info.5, info.6].into_iter().enumerate() {
        mem::w32(out + 4 * i as u32, v);
    }
    STATUS_SUCCESS
}

/// MmAllocatePhysicalMemoryEx(type, size, protect, min, max, alignment): returns a guest address.
pub fn allocate_physical(size: u32, protect: u32, alignment: u32) -> u32 {
    allocate_physical_between(size, protect, alignment, 0, u32::MAX)
}

/// As [`allocate_physical`], at a physical address in `[min, max]`.
pub fn allocate_physical_between(size: u32, protect: u32, alignment: u32, min: u32, max: u32) -> u32 {
    let (page, view) = if protect & X_MEM_LARGE_PAGES != 0 {
        (0x10000, 0)
    } else if protect & X_MEM_16MB_PAGES != 0 {
        (0x100_0000, 1)
    } else {
        (0x1000, 2)
    };
    let size = size.div_ceil(page) * page;
    let align = alignment.max(page);
    // The window is honoured (a title that asks for `[a, a + size)` takes its next pages from there).
    match mem::phys_alloc_between(size, align, min, max) {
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

/// MmCreateKernelStack(size, 0): a guest stack of `size` bytes; returns its top (the initial stack pointer side).
pub fn create_kernel_stack(size: u32) -> u32 {
    let size = (size + 0xFFF) & !0xFFF;
    let align = if size & 0xF000 != 0 { 0x1000 } else { 0x10000 };
    match mem::vmem_alloc_pages(0, size, align, true) {
        Some(low) => low + size,
        None => 0,
    }
}

/// MmDeleteKernelStack(base, limit): releases the stack whose low end is `limit`.
pub fn delete_kernel_stack(base: u32, limit: u32) -> u32 {
    let size = (base.wrapping_sub(limit) + 0xFFF) & !0xFFF;
    if limit == 0 || base <= limit || !mem::in_vmem(limit) {
        return 0xC000_0001;
    }
    crate::fibers::release(base);
    mem::vmem_free(limit, size);
    STATUS_SUCCESS
}

crate::exports! { EXPORTS;
    0x00bb, xboxkrnl_00bb, "MmCreateKernelStack", |c| { let r = create_kernel_stack(c.arg(3)); c.ret(r) };
    0x00bc, xboxkrnl_00bc, "MmDeleteKernelStack", |c| { let r = delete_kernel_stack(c.arg(3), c.arg(4)); c.ret(r) };
    0x00cc, xboxkrnl_00cc, "NtAllocateVirtualMemory", |c| { let r = allocate_virtual(c.arg(3), c.arg(4), c.arg(5), c.arg(6)); c.ret(r) };
    0x00dc, xboxkrnl_00dc, "NtFreeVirtualMemory", |c| { let r = free_virtual(c.arg(3), c.arg(4), c.arg(5)); c.ret(r) };
    0x00ee, xboxkrnl_00ee, "NtQueryVirtualMemory", |c| { let r = query_virtual(c.arg(3), c.arg(4)); c.ret(r) };
    0x00b9, xboxkrnl_00b9, "MmAllocatePhysicalMemory", |c| { let r = allocate_physical_between(c.arg(4), c.arg(5), 0, 0, u32::MAX); c.ret(r) };
    0x00ba, xboxkrnl_00ba, "MmAllocatePhysicalMemoryEx", |c| { let r = allocate_physical_between(c.arg(4), c.arg(5), c.arg(8), c.arg(6), c.arg(7)); c.ret(r) };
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
        assert_eq!(allocate_virtual(p, p + 4, MEM_RESERVE | MEM_COMMIT, 4), 0);
        let base = mem::r32(p);
        assert_eq!(mem::r32(p + 4), 0x3000);
        assert_eq!(base % 0x10000, 0);
        mem::w32(base + 0x2000, 7);
        // commit a subrange of the reservation
        mem::w32(p, base + 0x1000);
        mem::w32(p + 4, 0x1000);
        assert_eq!(allocate_virtual(p, p + 4, MEM_COMMIT, 4), 0);
        let q = mem::sys_alloc(32, 8);
        assert_eq!(query_virtual(base + 0x10, q), 0);
        assert_eq!(mem::r32(q + 16), MEM_COMMIT);
        mem::w32(p, base);
        mem::w32(p + 4, 0);
        assert_eq!(free_virtual(p, p + 4, MEM_RELEASE), 0);
        assert_eq!(query_virtual(base, q), 0);
        assert_eq!(mem::r32(q + 16), MEM_FREE);
    }

    #[test]
    fn large_page_reservations_live_in_the_64k_heap() {
        mem::init().unwrap();
        let (_, small, _) = call_alloc(0, 0x1000, MEM_RESERVE | MEM_COMMIT);
        let (_, large, _) = call_alloc(0, 0x1000, MEM_RESERVE | MEM_COMMIT | X_MEM_LARGE_PAGES);
        assert!((0x1000_0000..0x4000_0000).contains(&small), "{small:#x}");
        assert!((0x4000_0000..0x7C00_0000).contains(&large) && large.is_multiple_of(0x10000), "{large:#x}");
    }

    #[test]
    fn kernel_stacks_are_allocated_and_released() {
        mem::init().unwrap();
        let top = create_kernel_stack(0x10000);
        assert!(top >= 0x4001_0000 && top.is_multiple_of(0x1000));
        mem::w32(top - 4, 7);
        assert_eq!(delete_kernel_stack(top, top - 0x10000), 0);
        assert_eq!(delete_kernel_stack(top, 0), 0xC000_0001);
    }

    fn call_alloc(base: u32, size: u32, ty: u32) -> (u32, u32, u32) {
        let p = mem::sys_alloc(8, 8);
        mem::w32(p, base);
        mem::w32(p + 4, size);
        let st = allocate_virtual(p, p + 4, ty, 4);
        (st, mem::r32(p), mem::r32(p + 4))
    }

    fn call_free(base: u32, size: u32, ty: u32) -> (u32, u32, u32) {
        let p = mem::sys_alloc(8, 8);
        mem::w32(p, base);
        mem::w32(p + 4, size);
        let st = free_virtual(p, p + 4, ty);
        (st, mem::r32(p), mem::r32(p + 4))
    }

    /// (region base, size, state) of the run containing .
    fn q(addr: u32) -> (u32, u32, u32) {
        let o = mem::sys_alloc(32, 8);
        assert_eq!(query_virtual(addr, o), 0);
        (mem::r32(o), mem::r32(o + 12), mem::r32(o + 16))
    }

    #[test]
    fn heap_segment_commit_decommit_query() {
        mem::init().unwrap();
        let (st, base, size) = call_alloc(0, 0x40_0000, MEM_RESERVE);
        assert_eq!((st, size), (0, 0x40_0000));
        assert_eq!(q(base), (base, 0x40_0000, MEM_RESERVE));
        for off in [0xC000, 0x1C000, 0x2C000] {
            assert_eq!(call_alloc(base + off, 0x10000, MEM_COMMIT), (0, base + off, 0x10000));
        }
        mem::w32(base + 0x1C010, 0xDEAD);
        assert_eq!(q(base + 0x1C000), (base + 0x1C000, 0x20000, MEM_COMMIT));
        assert_eq!(q(base + 0x2C000), (base + 0x2C000, 0x10000, MEM_COMMIT));
        assert_eq!(q(base + 0x3C000), (base + 0x3C000, 0x40_0000 - 0x3C000, MEM_RESERVE));
        // recommit keeps contents
        assert_eq!(call_alloc(base + 0x1C000, 0x1000, MEM_COMMIT).0, 0);
        assert_eq!(mem::r32(base + 0x1C010), 0xDEAD);
        // decommit with unaligned base and size writes back rounded values
        assert_eq!(call_free(base + 0x1C800, 0x800, MEM_DECOMMIT), (0, base + 0x1C000, 0x1000));
        assert_eq!(mem::r32(base + 0x1C010), 0);
        assert_eq!(q(base + 0x1C000).2, MEM_RESERVE);
        assert_eq!(q(base + 0x1D000), (base + 0x1D000, 0x1F000, MEM_COMMIT));
        // size 0 decommits to the end of the reservation
        assert_eq!(call_free(base + 0x20000, 0, MEM_DECOMMIT), (0, base + 0x20000, 0x40_0000 - 0x20000));
        assert_eq!(q(base + 0x2C000).2, MEM_RESERVE);
        // commit outside the reservation end fails, release needs size 0 at the base
        assert_eq!(call_alloc(base + 0x3F_0000, 0x20000, MEM_COMMIT).0, STATUS_CONFLICTING_ADDRESSES);
        assert_eq!(call_alloc(base, 0x1000, MEM_RESERVE).0, STATUS_CONFLICTING_ADDRESSES);
        assert_eq!(call_free(base, 0x1000, MEM_RELEASE).0, STATUS_INVALID_PARAMETER);
        assert_eq!(call_free(base + 0x1000, 0, MEM_RELEASE).0, STATUS_UNABLE_TO_FREE_VM);
        assert_eq!(call_free(base, 0, MEM_RELEASE), (0, base, 0x40_0000));
        assert_eq!(q(base).2, MEM_FREE);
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
