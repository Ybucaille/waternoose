//! Guest memory (design spec section 4): one 4 GiB reservation at a fixed host address,
//! physical views backed by a `memfd`, and the allocators the kernel layer draws from.

use crate::alloc::RangeAlloc;
use std::sync::{Mutex, OnceLock};

/// Host address of guest address 0 (`GUEST_BASE` in `ppc.h`).
pub const GUEST_BASE: usize = 0x1_0000_0000;
pub const RESERVATION: usize = 1 << 32;
pub const PAGE: u32 = 0x1000;
/// The console has 512 MiB of physical memory.
pub const PHYS_SIZE: usize = 0x2000_0000;
/// Guest addresses of the three views of physical memory (64 KiB, 16 MiB and 4 KiB pages).
/// The 4 KiB view starts at physical address `E0_PHYS_OFFSET`: guest `0xE000_0000` is physical `0x1000`.
pub const PHYS_VIEWS: [u32; 3] = [0xA000_0000, 0xC000_0000, 0xE000_0000];
pub const E0_PHYS_OFFSET: u32 = 0x1000;
/// Memory-mapped register windows backed by plain memory (GPU registers, XMA).
pub const MMIO_WINDOWS: [(u32, u32); 2] = [(0x7FC8_0000, 0x8_0000), (0x7FEA_0000, 0x1_0000)];

/// Kernel structures (PCRs, thread objects, variables) live here.
const SYS_RANGE: (u32, u32) = (0x0001_0000, 0x0FFF_0000);
/// Guest virtual allocations and stacks with 4 KiB pages (Xenia's `v00000000` heap, below `0x4000_0000`).
const VMEM_RANGE: (u32, u32) = (0x1000_0000, 0x4000_0000);
/// Guest virtual allocations with 64 KiB pages (`v40000000`): a title tells the two heaps apart by address.
const VMEM64_RANGE: (u32, u32) = (0x4000_0000, 0x7C00_0000);
/// Physical pages (offsets in the memfd). The first 64 KiB stay unused.
const PHYS_RANGE: (u32, u32) = (0x0001_0000, (PHYS_SIZE as u32) - 0x0001_0000);

struct Allocators {
    sys: RangeAlloc,
    vmem: RangeAlloc,
    vmem64: RangeAlloc,
    phys: RangeAlloc,
}

static ALLOC: OnceLock<Mutex<Allocators>> = OnceLock::new();

fn allocs() -> std::sync::MutexGuard<'static, Allocators> {
    ALLOC.get().expect("guest memory not initialised").lock().unwrap()
}

/// Reserves the guest address space and maps the physical views. Idempotent.
pub fn init() -> Result<(), String> {
    let mut result = Ok(());
    ALLOC.get_or_init(|| {
        result = reserve();
        Mutex::new(Allocators {
            sys: RangeAlloc::new(SYS_RANGE.0, SYS_RANGE.1 - SYS_RANGE.0),
            vmem: RangeAlloc::new(VMEM_RANGE.0, VMEM_RANGE.1 - VMEM_RANGE.0),
            vmem64: RangeAlloc::new(VMEM64_RANGE.0, VMEM64_RANGE.1 - VMEM64_RANGE.0),
            phys: RangeAlloc::new(PHYS_RANGE.0, PHYS_RANGE.1),
        })
    });
    result
}

fn reserve() -> Result<(), String> {
    // SAFETY: plain mmap/memfd calls on addresses owned by this module.
    unsafe {
        let p = libc::mmap(
            GUEST_BASE as *mut libc::c_void,
            RESERVATION,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED_NOREPLACE,
            -1,
            0,
        );
        if p == libc::MAP_FAILED || p as usize != GUEST_BASE {
            return Err(format!("cannot reserve guest memory at {GUEST_BASE:#x}: {}", std::io::Error::last_os_error()));
        }
        let fd = libc::memfd_create(c"waternoose-physical".as_ptr(), 0);
        if fd < 0 || libc::ftruncate(fd, PHYS_SIZE as libc::off_t) != 0 {
            return Err(format!("memfd: {}", std::io::Error::last_os_error()));
        }
        for v in PHYS_VIEWS {
            let off = if v == PHYS_VIEWS[2] { E0_PHYS_OFFSET as usize } else { 0 };
            let p = libc::mmap(
                (GUEST_BASE + v as usize) as *mut libc::c_void,
                PHYS_SIZE - off,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_FIXED,
                fd,
                off as libc::off_t,
            );
            if p == libc::MAP_FAILED {
                return Err(format!("physical view {v:#x}: {}", std::io::Error::last_os_error()));
            }
        }
        for (addr, len) in MMIO_WINDOWS {
            commit(addr, len);
        }
    }
    Ok(())
}

/// Host pointer of a guest address.
#[inline]
pub fn ptr(ea: u32) -> *mut u8 {
    (GUEST_BASE + ea as usize) as *mut u8
}

/// Makes `[ea, ea + len)` readable and writable (zero-filled when fresh).
pub fn commit(ea: u32, len: u32) {
    let start = ea & !(PAGE - 1);
    let end = (u64::from(ea) + u64::from(len)).div_ceil(u64::from(PAGE)) * u64::from(PAGE);
    // SAFETY: the range lies inside the reservation.
    let r = unsafe { libc::mprotect(ptr(start).cast(), (end - u64::from(start)) as usize, libc::PROT_READ | libc::PROT_WRITE) };
    assert!(r == 0, "mprotect {ea:#x}+{len:#x}: {}", std::io::Error::last_os_error());
}

fn decommit(ea: u32, len: u32) {
    let start = ea & !(PAGE - 1);
    let end = (u64::from(ea) + u64::from(len)).div_ceil(u64::from(PAGE)) * u64::from(PAGE);
    let n = (end - u64::from(start)) as usize;
    // SAFETY: the range lies inside the reservation; DONTNEED on private anonymous pages zeroes them.
    unsafe {
        libc::madvise(ptr(start).cast(), n, libc::MADV_DONTNEED);
        libc::mprotect(ptr(start).cast(), n, libc::PROT_NONE);
    }
}

pub fn r8(ea: u32) -> u8 {
    unsafe { std::ptr::read_volatile(ptr(ea)) }
}
pub fn r16(ea: u32) -> u16 {
    u16::from_be(unsafe { std::ptr::read_unaligned(ptr(ea).cast::<u16>()) })
}
pub fn r32(ea: u32) -> u32 {
    u32::from_be(unsafe { std::ptr::read_unaligned(ptr(ea).cast::<u32>()) })
}
pub fn r64(ea: u32) -> u64 {
    u64::from_be(unsafe { std::ptr::read_unaligned(ptr(ea).cast::<u64>()) })
}
pub fn w8(ea: u32, v: u8) {
    unsafe { std::ptr::write_volatile(ptr(ea), v) }
}
pub fn w16(ea: u32, v: u16) {
    unsafe { std::ptr::write_unaligned(ptr(ea).cast::<u16>(), v.to_be()) }
}
pub fn w32(ea: u32, v: u32) {
    unsafe { std::ptr::write_unaligned(ptr(ea).cast::<u32>(), v.to_be()) }
}
pub fn w64(ea: u32, v: u64) {
    unsafe { std::ptr::write_unaligned(ptr(ea).cast::<u64>(), v.to_be()) }
}

/// Atomic view of the big-endian word at `ea` (raw, not byte-swapped).
pub fn atomic32(ea: u32) -> &'static std::sync::atomic::AtomicU32 {
    unsafe { &*ptr(ea).cast::<std::sync::atomic::AtomicU32>() }
}

pub fn read_bytes(ea: u32, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len];
    unsafe { std::ptr::copy_nonoverlapping(ptr(ea), v.as_mut_ptr(), len) };
    v
}

/// Like [`read_bytes`], but `None` instead of a fault when part of the range is not mapped (a pointer read from
/// guest data that may be stale).
pub fn try_read_bytes(ea: u32, len: usize) -> Option<Vec<u8>> {
    let mut v = vec![0u8; len];
    let local = libc::iovec { iov_base: v.as_mut_ptr().cast(), iov_len: len };
    let remote = libc::iovec { iov_base: ptr(ea).cast(), iov_len: len };
    // SAFETY: process_vm_readv on our own process reports bad ranges as an error.
    let n = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) };
    (n == len as isize).then_some(v)
}

/// [`try_read_bytes`] of several ranges in one system call: their bytes follow each other in `out`, whose length is the
/// sum of theirs. False when any of them is not mapped. At most 1024 ranges.
pub fn try_read_ranges(ranges: &[(u32, usize)], out: &mut [u8]) -> bool {
    assert_eq!(ranges.iter().map(|r| r.1).sum::<usize>(), out.len());
    let local = libc::iovec { iov_base: out.as_mut_ptr().cast(), iov_len: out.len() };
    let remote: Vec<libc::iovec> = ranges.iter().map(|&(ea, len)| libc::iovec { iov_base: ptr(ea).cast(), iov_len: len }).collect();
    // SAFETY: process_vm_readv on our own process reports bad ranges as an error.
    let n = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, remote.as_ptr(), remote.len() as libc::c_ulong, 0) };
    n == out.len() as isize
}

/// True when the whole range lies in the views of physical memory, which are always mapped.
pub fn in_physical_views(ea: u32, len: usize) -> bool {
    let end = PHYS_VIEWS[2] as usize + PHYS_SIZE - E0_PHYS_OFFSET as usize;
    ea >= PHYS_VIEWS[0] && ea as usize + len <= end
}

pub fn write_bytes(ea: u32, data: &[u8]) {
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr(ea), data.len()) };
}

pub fn fill(ea: u32, byte: u8, len: usize) {
    unsafe { std::ptr::write_bytes(ptr(ea), byte, len) };
}

/// A NUL-terminated guest string (lossy), at most 4 KiB.
pub fn cstr(ea: u32) -> String {
    let mut out = Vec::new();
    while out.len() < 4096 {
        let b = r8(ea + out.len() as u32);
        if b == 0 {
            break;
        }
        out.push(b);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Allocates zeroed kernel memory (never freed by the guest).
pub fn sys_alloc(size: u32, align: u32) -> u32 {
    let a = allocs().sys.alloc(size, align.max(16)).expect("kernel heap exhausted");
    commit(a, size);
    a
}

/// Guest virtual allocation from the 4 KiB-page heap: `at = 0` picks an address. Returns the base.
pub fn vmem_alloc(at: u32, size: u32, align: u32) -> Option<u32> {
    vmem_alloc_pages(at, size, align, false)
}

/// As [`vmem_alloc`]; `large` picks the 64 KiB-page heap (addresses from `0x4000_0000`). A fixed `at`
/// selects the heap it lies in.
pub fn vmem_alloc_pages(at: u32, size: u32, align: u32, large: bool) -> Option<u32> {
    let size = (size + PAGE - 1) & !(PAGE - 1);
    let a = {
        let mut g = allocs();
        if at != 0 {
            let heap = if at >= VMEM64_RANGE.0 { &mut g.vmem64 } else { &mut g.vmem };
            heap.alloc_at(at, size).then_some(at)?
        } else {
            let heap = if large { &mut g.vmem64 } else { &mut g.vmem };
            heap.alloc(size, align.max(0x10000))?
        }
    };
    commit(a, size);
    Some(a)
}

pub fn vmem_free(at: u32, size: u32) {
    let size = (size + PAGE - 1) & !(PAGE - 1);
    decommit(at, size);
    let mut g = allocs();
    if at >= VMEM64_RANGE.0 { g.vmem64.free(at, size) } else { g.vmem.free(at, size) }
}

/// True when `ea` lies in a range handed out by [`vmem_alloc`] (approximation: inside the range).
pub fn in_vmem(ea: u32) -> bool {
    (VMEM_RANGE.0..VMEM64_RANGE.1).contains(&ea)
}

/// Allocates physical memory; returns `(physical offset)`. The caller picks a view.
pub fn phys_alloc(size: u32, align: u32) -> Option<u32> {
    let size = (size + PAGE - 1) & !(PAGE - 1);
    allocs().phys.alloc(size, align.max(PAGE))
}

/// As [`phys_alloc`], with the physical address in `[min, max]` (inclusive).
pub fn phys_alloc_between(size: u32, align: u32, min: u32, max: u32) -> Option<u32> {
    let size = (size + PAGE - 1) & !(PAGE - 1);
    allocs().phys.alloc_between(size, align.max(PAGE), min, max)
}

pub fn phys_free(phys: u32, size: u32) {
    let size = (size + PAGE - 1) & !(PAGE - 1);
    unsafe { std::ptr::write_bytes(ptr(PHYS_VIEWS[0] + phys), 0, size as usize) };
    allocs().phys.free(phys, size);
}

/// Physical address behind a guest address of one of the physical views.
pub fn physical_address(ea: u32) -> u32 {
    if ea >= PHYS_VIEWS[2] {
        (ea & 0x1FFF_FFFF) + E0_PHYS_OFFSET
    } else if ea >= PHYS_VIEWS[0] {
        ea & 0x1FFF_FFFF
    } else {
        ea
    }
}

/// Guest address of physical address `phys` in the given view (0: 64 KiB, 1: 16 MiB, 2: 4 KiB pages).
pub fn physical_to_view(phys: u32, view: usize) -> u32 {
    if view == 2 {
        PHYS_VIEWS[2] + phys - E0_PHYS_OFFSET
    } else {
        PHYS_VIEWS[view] + phys
    }
}

/// Copies an image into guest memory at `base` (rounded up to `size`).
pub fn map_image(base: u32, size: u32, data: &[u8]) {
    commit(base, size);
    let n = data.len().min(size as usize);
    write_bytes(base, &data[..n]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_alias_and_big_endian() {
        init().unwrap();
        let p = phys_alloc(0x1000, 0x1000).unwrap();
        w32(PHYS_VIEWS[0] + p, 0x1122_3344);
        assert_eq!(r32(PHYS_VIEWS[1] + p), 0x1122_3344);
        assert_eq!(r32(physical_to_view(p, 2)), 0x1122_3344);
        assert_eq!(physical_address(physical_to_view(p, 2)), p);
        assert_eq!(r8(PHYS_VIEWS[0] + p), 0x11);
        assert_eq!(physical_address(PHYS_VIEWS[1] + p), p);
        phys_free(p, 0x1000);
        assert_eq!(r32(PHYS_VIEWS[0] + p), 0);
    }

    #[test]
    fn large_pages_come_from_the_64k_heap() {
        init().unwrap();
        let small = vmem_alloc(0, 0x2000, 0x1000).unwrap();
        let large = vmem_alloc_pages(0, 0x20000, 0x10000, true).unwrap();
        assert!((0x1000_0000..0x4000_0000).contains(&small));
        assert!((0x4000_0000..0x7C00_0000).contains(&large) && large.is_multiple_of(0x10000));
        vmem_free(small, 0x2000);
        vmem_free(large, 0x20000);
        assert_eq!(vmem_alloc_pages(large, 0x20000, 0x10000, false), Some(large));
        vmem_free(large, 0x20000);
    }

    #[test]
    fn vmem_commit_free_zeroes() {
        init().unwrap();
        let a = vmem_alloc(0, 0x3000, 0x10000).unwrap();
        w64(a + 8, 0xdead_beef_0102_0304);
        assert_eq!(r64(a + 8), 0xdead_beef_0102_0304);
        assert_eq!(r8(a + 8), 0xde);
        vmem_free(a, 0x3000);
        let b = vmem_alloc(a, 0x3000, 0x10000).unwrap();
        assert_eq!(b, a);
        assert_eq!(r64(a + 8), 0);
    }

    #[test]
    fn sys_alloc_is_aligned_and_zeroed() {
        init().unwrap();
        let a = sys_alloc(0x40, 0x80);
        assert_eq!(a % 0x80, 0);
        assert_eq!(r64(a), 0);
        assert_eq!(cstr(a), "");
    }

    #[test]
    fn mmio_window_is_plain_memory() {
        init().unwrap();
        w32(0x7FC8_0010, 7);
        assert_eq!(r32(0x7FC8_0010), 7);
    }
}
