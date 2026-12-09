//! Guest threads: a host thread with its own `PPCContext`, guest stack, PCR and kernel thread block.

use crate::ctx::PPCContext;
use crate::mem;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

/// Size of the host stack that carries the recompiled call chain of a guest thread.
pub const HOST_STACK: usize = 32 << 20;
pub const KTHREAD_SIZE: u32 = 0xB00;
pub const PCR_SIZE: u32 = 0x2D8;
/// Private field of our KTHREAD blocks: the guest address of the thread's PCR.
pub const KTHREAD_PCR: u32 = 0x1D8;
/// Offset of the current CPU number (0..5) in the PCR.
pub const PCR_CURRENT_CPU: u32 = 0x10C;

/// The guest-memory blocks of one thread.
#[derive(Debug, Clone, Copy)]
pub struct Blocks {
    pub kthread: u32,
    pub pcr: u32,
    pub tls: u32,
    pub stack_base: u32,
    pub stack_limit: u32,
    pub thread_id: u32,
}

/// Static TLS template of the main module (`tls_info` of the XEX).
#[derive(Debug, Clone, Copy, Default)]
pub struct TlsTemplate {
    pub raw_address: u32,
    pub raw_size: u32,
    pub data_size: u32,
    pub slot_count: u32,
}

static TLS: Mutex<TlsTemplate> = Mutex::new(TlsTemplate { raw_address: 0, raw_size: 0, data_size: 0, slot_count: 0 });
static NEXT_ID: AtomicU32 = AtomicU32::new(0x100);

pub fn set_tls_template(t: TlsTemplate) {
    *TLS.lock().unwrap() = t;
}

static KTHREADS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Guest addresses of the kernel thread blocks created so far.
pub fn kthreads() -> Vec<u32> {
    KTHREADS.lock().unwrap().clone()
}

static TIDS: Mutex<Vec<(i32, String)>> = Mutex::new(Vec::new());

/// Host thread ids and names of the guest threads started so far.
pub fn thread_ids() -> Vec<(i32, String)> {
    TIDS.lock().unwrap().clone()
}

thread_local! {
    static CURRENT: RefCell<Option<Blocks>> = const { RefCell::new(None) };
}

thread_local! {
    static CTX: std::cell::Cell<*const PPCContext> = const { std::cell::Cell::new(std::ptr::null()) };
}

/// Records the calling thread's guest context so the fault handler can print its registers.
pub fn set_context(c: &PPCContext) {
    CTX.with(|p| p.set(c));
}

/// One-line dump of the calling thread's guest registers (best effort, read from a signal handler).
pub fn register_dump() -> Option<String> {
    let p = CTX.with(|p| p.get());
    if p.is_null() {
        return None;
    }
    // SAFETY: the pointer is the live context of this thread (set at thread start; the context outlives it).
    let c = unsafe { &*p };
    let mut s = format!("r1={:#x}", c.r[1]);
    for (i, v) in c.r.iter().enumerate().take(11).skip(3) {
        s += &format!(" r{i}={v:#x}");
    }
    s += &format!(" lr={:#x} ctr={:#x}", c.lr, c.ctr);
    Some(s)
}

/// Register `n` of the calling guest thread (diagnosis aid).
pub fn register(n: usize) -> Option<u64> {
    let p = CTX.with(|p| p.get());
    // SAFETY: the pointer is the live context of this thread when non-null.
    (!p.is_null()).then(|| unsafe { (*p).r[n] })
}

/// The blocks of the calling guest thread.
pub fn current() -> Option<Blocks> {
    CURRENT.with(|c| *c.borrow())
}

/// Allocates and fills the guest-memory blocks of a new thread (minimal `X_KTHREAD` and `X_KPCR`).
pub fn new_blocks(stack_size: u32, start_address: u32) -> Blocks {
    let stack_size = stack_size.max(0x10000);
    let stack_limit = mem::vmem_alloc(0, stack_size, 0x10000).expect("guest stack");
    let stack_base = stack_limit + stack_size;
    let kthread = mem::sys_alloc(KTHREAD_SIZE, 0x100);
    let pcr = mem::sys_alloc(PCR_SIZE, 0x100);
    let t = *TLS.lock().unwrap();
    let tls_size = (t.data_size + t.slot_count * 4).max(0x100);
    let tls = mem::sys_alloc(tls_size, 0x10);
    if t.raw_size != 0 {
        let src = mem::read_bytes(t.raw_address, t.raw_size.min(tls_size) as usize);
        mem::write_bytes(tls, &src);
    }
    let thread_id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    mem::w32(pcr, tls);
    mem::w32(pcr + 0x30, pcr);
    mem::w32(pcr + 0x70, stack_base);
    mem::w32(pcr + 0x74, stack_limit);
    mem::w32(pcr + 0x100, kthread);
    mem::w8(pcr + 0x10C, current().map_or(0, |c| mem::r8(c.pcr + 0x10C))); // inherits the creator's CPU

    // Layout of X_KTHREAD as far as the guest is known to read it (after Xenia's initialisation).
    mem::w8(kthread, 6); // DISPATCHER_HEADER type: thread object
    mem::w32(kthread + 0x08, kthread + 0x08); // wait list head
    mem::w32(kthread + 0x0C, kthread + 0x08);
    mem::w32(kthread + 0x10, kthread + 0x10);
    mem::w32(kthread + 0x14, kthread + 0x10);
    mem::w32(kthread + 0x5C, stack_base);
    mem::w32(kthread + 0x60, stack_limit);
    mem::w32(kthread + 0x68, tls);
    mem::w32(kthread + 0x0D0, stack_base);
    mem::w32(kthread + 0x14C, thread_id);
    mem::w32(kthread + 0x150, start_address);
    mem::w32(kthread + 0x17C, 1);
    mem::w32(kthread + KTHREAD_PCR, pcr);
    KTHREADS.lock().unwrap().push(kthread);
    Blocks { kthread, pcr, tls, stack_base, stack_limit, thread_id }
}

/// Moves the thread whose KTHREAD is `kthread` to hardware thread `cpu`; returns the previous one.
pub fn set_cpu(kthread: u32, cpu: u8) -> u8 {
    let pcr = mem::r32(kthread + KTHREAD_PCR);
    let old = mem::r8(pcr + PCR_CURRENT_CPU);
    mem::w8(pcr + PCR_CURRENT_CPU, cpu);
    old
}

/// A context ready to run on `b`: `r1` near the top of the guest stack, `r13` = PCR.
pub fn make_context(b: &Blocks) -> Box<PPCContext> {
    let mut c = PPCContext::new();
    c.r[1] = u64::from(b.stack_base - 0x100);
    c.r[13] = u64::from(b.pcr);
    c
}

/// Runs `f` on a new host thread bound to the guest blocks `b`.
pub fn spawn<F>(name: &str, b: Blocks, f: F) -> std::io::Result<std::thread::JoinHandle<()>>
where
    F: FnOnce(&mut PPCContext) + Send + 'static,
{
    std::thread::Builder::new().name(name.to_string()).stack_size(HOST_STACK).spawn(move || {
        CURRENT.with(|c| *c.borrow_mut() = Some(b));
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
        TIDS.lock().unwrap().push((tid, std::thread::current().name().unwrap_or("?").to_string()));
        let mut ctx = make_context(&b);
        set_context(&ctx);
        f(&mut ctx);
    })
}

/// Marks the calling (main) host thread as a guest thread, for host-side callers such as tests.
pub fn adopt_current(b: Blocks) {
    CURRENT.with(|c| *c.borrow_mut() = Some(b));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_filled() {
        mem::init().unwrap();
        let b = new_blocks(0x20000, 0x1234);
        assert_eq!(mem::r32(b.pcr + 0x100), b.kthread);
        assert_eq!(mem::r32(b.pcr + 0x70), b.stack_base);
        assert_eq!(mem::r8(b.kthread), 6);
        assert_eq!(mem::r32(b.kthread + 0x150), 0x1234);
        let c = make_context(&b);
        assert_eq!(c.r[13], u64::from(b.pcr));
        assert!(c.r[1] < u64::from(b.stack_base) && c.r[1] > u64::from(b.stack_limit));
    }
}
