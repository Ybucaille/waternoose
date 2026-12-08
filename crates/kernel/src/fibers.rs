//! Guest fibers: `KeSetCurrentStackPointers` switches a thread to another guest stack, and "resuming at lr" has no
//! meaning for recompiled code whose host frames are live on the host stack. Each guest stack that a thread has left
//! therefore keeps its host frames suspended in a host coroutine, keyed by the guest stack (its base address); the
//! call that moves to a stack either resumes the coroutine suspended under it (that coroutine returns from its own
//! `KeSetCurrentStackPointers` call, which is where its guest code left off) or, for a stack never run, starts a new
//! coroutine that enters the guest at `lr`.
//!
//! Mechanism: glibc `makecontext`/`swapcontext` through the `libc` crate. A crate such as `corosensei` is nicer to
//! use but would add a dependency for a handful of calls; the extra `sigprocmask` syscall per switch is irrelevant
//! at fiber-switch rates. The `PPCContext` is shared by all the coroutines of a thread (the switcher has loaded
//! the target's registers into it before the call), so the resumed side sees them without any copy.
//!
//! Suspended coroutines live in a process-wide table, so that a fiber resumed on another host thread than the one
//! that suspended it still finds its frames (set `WN_FIBER_TRACE` to log the host thread of each switch). The
//! thread-locals and the context the frames hold are those of the first thread: migration is only safe while the
//! runtime keeps one context per fiber pool thread, which the trace is there to confirm.

use runtime::{thread, PPCContext};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;

/// Host stack of a coroutine started by a switch.
const HOST_STACK: usize = 8 << 20;

/// How a new coroutine enters the guest: gets the shared context, with `lr` holding the guest entry point.
pub type StartFn = fn(&mut PPCContext);

struct Saved(Box<libc::ucontext_t>);
// SAFETY: a saved context is only used to swap into; the table serialises access.
unsafe impl Send for Saved {}

struct HostStack(*mut libc::c_void);
// SAFETY: an owned mapping.
unsafe impl Send for HostStack {}
impl Drop for HostStack {
    fn drop(&mut self) {
        // SAFETY: the mapping was made by `HostStack::new` with this size.
        unsafe { libc::munmap(self.0, HOST_STACK) };
    }
}
impl HostStack {
    fn new() -> HostStack {
        // SAFETY: anonymous private mapping, checked below.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                HOST_STACK,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_STACK,
                -1,
                0,
            )
        };
        assert!(p != libc::MAP_FAILED, "fiber host stack");
        HostStack(p)
    }
}

#[derive(Default)]
struct Table {
    /// Coroutines suspended in a switch, by the guest stack base they were running on.
    suspended: HashMap<u32, Saved>,
    /// Host stacks of the coroutines started by a switch, by guest stack base.
    stacks: HashMap<u32, HostStack>,
}

static TABLE: Mutex<Option<Table>> = Mutex::new(None);

fn table<R>(f: impl FnOnce(&mut Table) -> R) -> R {
    f(TABLE.lock().unwrap().get_or_insert_with(Table::default))
}

thread_local! {
    /// Guest stack base the calling host thread is running on (None until its first switch).
    static CURRENT: Cell<Option<u32>> = const { Cell::new(None) };
    static START: Cell<Option<(*mut PPCContext, StartFn)>> = const { Cell::new(None) };
}

fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("WN_FIBER_TRACE").is_some())
}

extern "C" fn trampoline() {
    let (c, start) = START.with(|s| s.take()).expect("fiber start");
    // SAFETY: the context of the thread that started this coroutine.
    start(unsafe { &mut *c });
    runtime::rt::fatal("a guest fiber returned from its entry point");
}

/// Moves the calling thread from the guest stack it runs on to the one whose base is `target`. `start` is how a
/// coroutine that does not exist yet enters the guest. Returns when something switches back to the caller's stack.
pub fn switch(c: &mut PPCContext, target: u32, start: StartFn) {
    let cur = CURRENT.with(|k| k.get()).or_else(|| thread::current().map(|b| b.stack_base)).unwrap_or(0);
    if trace() {
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        eprintln!("[fiber] host tid {tid}: stack {cur:#x} -> {target:#x}");
    }
    if cur == target {
        return;
    }
    let existing = table(|t| t.suspended.remove(&target));
    let mut me = Saved(Box::new(unsafe { std::mem::zeroed() }));
    let next = match existing {
        Some(s) => s,
        None => {
            let mut uc: Box<libc::ucontext_t> = Box::new(unsafe { std::mem::zeroed() });
            let stack = HostStack::new();
            // SAFETY: `uc` is a plain struct getcontext fills; the stack mapping outlives the coroutine (it is
            // dropped by `release` once the guest stack goes away).
            unsafe {
                libc::getcontext(&mut *uc);
                uc.uc_stack.ss_sp = stack.0;
                uc.uc_stack.ss_size = HOST_STACK;
                uc.uc_link = std::ptr::null_mut();
                libc::makecontext(&mut *uc, trampoline, 0);
            }
            START.with(|s| s.set(Some((c as *mut PPCContext, start))));
            table(|t| t.stacks.insert(target, stack));
            Saved(uc)
        }
    };
    CURRENT.with(|k| k.set(Some(target)));
    let me_ptr: *mut libc::ucontext_t = &mut *me.0;
    table(|t| t.suspended.insert(cur, me));
    // SAFETY: both contexts are valid; `next` stays alive in this frame until this coroutine is resumed.
    unsafe { libc::swapcontext(me_ptr, &*next.0) };
    drop(next);
}

/// The guest stack whose base is `base` is gone (`MmDeleteKernelStack`): frees its coroutine, if any.
pub fn release(base: u32) {
    table(|t| {
        t.suspended.remove(&base);
        t.stacks.remove(&base);
    });
}

/// KeSetCurrentStackPointers(stack_ptr, kthread, stack_alloc_base, stack_base, stack_limit).
fn set_current_stack_pointers(c: &mut PPCContext) {
    let (sp, kthread, base, limit) = (c.arg(3), c.arg(4), c.arg(6), c.arg(7));
    runtime::mem::w32(kthread + 0x5C, base);
    runtime::mem::w32(kthread + 0x60, limit);
    runtime::mem::w32(kthread + 0xD0, base);
    let pcr = c.r[13] as u32;
    runtime::mem::w32(pcr + 0x70, base);
    runtime::mem::w32(pcr + 0x74, limit);
    c.r[1] = u64::from(sp);
    switch(c, base, |c| runtime::rt::guest_call(c, c.lr as u32));
    // Resumed: the switcher's registers are in the context, r3 being the stack pointer it passed.
    c.r[1] = c.r[3] & 0xFFFF_FFFF;
}

crate::exports! { EXPORTS;
    0x009b, xboxkrnl_009b, "KeSetCurrentStackPointers", |c| set_current_stack_pointers(c);
}

#[cfg(test)]
mod tests {
    use super::*;

    static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn log(s: String) {
        LOG.lock().unwrap().push(s);
    }

    /// Fiber B: sees the registers the switcher set, hands its own to A, then is resumed once.
    fn b_entry(c: &mut PPCContext) {
        log(format!("B starts r3={} r1={:#x} lr={:#x}", c.r[3], c.r[1], c.lr));
        c.r[3] = 222;
        c.r[1] = 0xA000;
        switch(c, 0x1000, |_| unreachable!());
        log(format!("B resumed r3={} r1={:#x}", c.r[3], c.r[1]));
        c.r[3] = 333;
        c.r[1] = 0xA000;
        switch(c, 0x1000, |_| unreachable!());
        unreachable!();
    }

    #[test]
    fn switch_a_b_a() {
        let mut c = PPCContext::new();
        CURRENT.with(|k| k.set(Some(0x1000)));
        c.r[3] = 111;
        c.r[1] = 0xB000;
        c.lr = 0x8363_CE40;
        switch(&mut c, 0x2000, b_entry);
        // A resumed with B's registers.
        assert_eq!((c.r[3], c.r[1]), (222, 0xA000));
        c.r[3] = 444;
        c.r[1] = 0xB000;
        switch(&mut c, 0x2000, |_| unreachable!());
        assert_eq!(c.r[3], 333);
        let l = LOG.lock().unwrap().clone();
        assert_eq!(l[0], "B starts r3=111 r1=0xb000 lr=0x8363ce40");
        assert_eq!(l[1], "B resumed r3=444 r1=0xb000");
        table(|t| {
            assert!(t.suspended.contains_key(&0x2000) && t.stacks.contains_key(&0x2000));
        });
        release(0x2000);
        table(|t| assert!(t.suspended.is_empty() && t.stacks.is_empty()));
    }
}
