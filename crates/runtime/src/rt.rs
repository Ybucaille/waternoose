//! The `rt_*` entry points declared in `ppc.h`, called by recompiled code.

use crate::ctx::PPCContext;
use crate::{mem, module, thread};
use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

/// Time base frequency of the Xenon (49.875 MHz).
pub const TIMEBASE_HZ: u64 = 49_875_000;

type Hook = fn();
type Namer = fn(&str, u32) -> Option<String>;
static FATAL_HOOK: OnceLock<Hook> = OnceLock::new();
static IMPORT_NAMER: OnceLock<Namer> = OnceLock::new();
static ABORTING: AtomicBool = AtomicBool::new(false);
static START: OnceLock<Instant> = OnceLock::new();

/// Sets the function run before the process exits on a fatal guest error (e.g. prints a summary).
pub fn set_fatal_hook(h: Hook) {
    let _ = FATAL_HOOK.set(h);
}

/// Sets the function that turns `(library, ordinal)` into an export name for messages.
pub fn set_import_namer(n: Namer) {
    let _ = IMPORT_NAMER.set(n);
}

/// Reports a fatal guest-side error and ends the process (exit status 70).
pub fn fatal(msg: &str) -> ! {
    if !ABORTING.swap(true, Ordering::SeqCst) {
        let who = std::thread::current();
        eprintln!("[waternoose] FATAL ({}): {msg}", who.name().unwrap_or("?"));
        if let Some(h) = FATAL_HOOK.get() {
            h();
        }
    }
    // SAFETY: terminates the process without running destructors of other threads.
    unsafe { libc::_exit(70) }
}

/// Elapsed time since the first call, in time base ticks.
pub fn timebase() -> u64 {
    let ns = START.get_or_init(Instant::now).elapsed().as_nanos();
    (ns * u128::from(TIMEBASE_HZ) / 1_000_000_000) as u64
}

/// Calls the guest function at `addr` through the indirect tables.
pub fn guest_call(c: &mut PPCContext, addr: u32) {
    match module::lookup(addr) {
        // SAFETY: registered functions are recompiled code or natives with the PPCFunc ABI.
        Some(f) => unsafe { f(c) },
        None => fatal(&format!("call to unknown guest address {addr:#010x} (not in any indirect table); lr={:#x}", c.lr)),
    }
}

/// Calls `addr` with up to four arguments and returns `r3`.
pub fn guest_call_args(c: &mut PPCContext, addr: u32, args: &[u32]) -> u32 {
    for (i, a) in args.iter().enumerate() {
        c.r[3 + i] = u64::from(*a);
    }
    guest_call(c, addr);
    c.r[3] as u32
}

/// # Safety
/// `c` is the calling thread's context.
#[no_mangle]
pub unsafe extern "C" fn rt_call_indirect(c: *mut PPCContext, addr: u32) {
    // SAFETY: recompiled code passes its live context.
    guest_call(unsafe { &mut *c }, addr)
}

/// # Safety
/// `library` is a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn rt_import_missing(c: *mut PPCContext, library: *const c_char, ordinal: u32) -> ! {
    // SAFETY: generated thunks pass a string literal.
    let lib = unsafe { CStr::from_ptr(library) }.to_string_lossy().into_owned();
    let name = IMPORT_NAMER.get().and_then(|f| f(&lib, ordinal)).unwrap_or_else(|| "?".into());
    // SAFETY: live context.
    let lr = unsafe { (*c).lr };
    fatal(&format!("rt_import_missing: {lib} ordinal {ordinal:#x} ({name}) is not implemented; called from lr={lr:#010x}"))
}

/// # Safety
/// Live context.
#[no_mangle]
pub unsafe extern "C" fn rt_unimplemented(_c: *mut PPCContext, addr: u32, word: u32) -> ! {
    fatal(&format!("rt_unimplemented: instruction {word:#010x} at {addr:#010x}"))
}

/// # Safety
/// Live context.
#[no_mangle]
pub unsafe extern "C" fn rt_trap(c: *mut PPCContext, addr: u32, kind: u32) {
    // The guest call chain (back-chain words, saved lr at -8 of each caller frame) for the report.
    if !c.is_null() {
        // SAFETY: the live context of the trapping thread.
        let c = unsafe { &*c };
        let mut sp = c.r[1] as u32;
        let mut chain = format!(" lr={:#x}", c.lr as u32);
        for _ in 0..12 {
            let bc = crate::mem::r32(sp);
            if bc <= sp {
                break;
            }
            chain.push_str(&format!(" {:#x}", crate::mem::r32(bc.wrapping_sub(8))));
            sp = bc;
        }
        eprintln!("    guest call chain:{chain}");
    }
    fatal(&format!("rt_trap: trap instruction {kind:#010x} at {addr:#010x}"))
}

/// # Safety
/// Live context.
#[no_mangle]
pub unsafe extern "C" fn rt_syscall(_c: *mut PPCContext, addr: u32) {
    fatal(&format!("rt_syscall: sc at {addr:#010x}"))
}

/// `mfmsr` reads the thread's machine state; `mtmsr(d)` writes its external-interrupt-enable bit (the only
/// bit guest code changes: it masks interrupts around `lwarx`/`stwcx.` loops). There are no interrupts here,
/// so the bit is bookkeeping only; the spin locks it guards are real host locks.
///
/// # Safety
/// Live context.
#[no_mangle]
pub unsafe extern "C" fn rt_privileged(c: *mut PPCContext, addr: u32, insn: u32) {
    const MSR_EE: u64 = 0x8000;
    let xo = (insn >> 1) & 0x3ff;
    let reg = ((insn >> 21) & 31) as usize;
    // SAFETY: live context.
    let c = unsafe { &mut *c };
    if insn >> 26 == 31 && xo == 83 {
        c.r[reg] = c.msr;
    } else if insn >> 26 == 31 && (xo == 146 || xo == 178) {
        c.msr = (c.msr & !MSR_EE) | (c.r[reg] & MSR_EE);
    } else {
        fatal(&format!("rt_privileged: instruction {insn:#010x} at {addr:#010x}"))
    }
}

/// # Safety
/// Live context.
#[no_mangle]
pub unsafe extern "C" fn rt_mftb(_c: *mut PPCContext) -> u64 {
    timebase()
}

extern "C" fn on_segv(_sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: called by the kernel with a valid siginfo.
    let addr = unsafe { (*info).si_addr() } as usize;
    let guest = addr.wrapping_sub(mem::GUEST_BASE);
    // SAFETY: with SA_SIGINFO the third argument is the thread's ucontext; bit 1 of the page fault error is set for writes.
    let write = unsafe { (*ctx.cast::<libc::ucontext_t>()).uc_mcontext.gregs[libc::REG_ERR as usize] } & 2 != 0;
    if guest < mem::RESERVATION && crate::watch::fault(guest as u32, write) {
        return;
    }
    let cur = thread::current();
    backtrace();
    if let Some(regs) = thread::register_dump() {
        eprintln!("    guest registers: {regs}");
    }
    // `WN_FAULT_PEEK=addr|rN,…` dumps WN_FAULT_PEEK_N (16) guest words at each address (diagnosis aid).
    let peeks = std::env::var("WN_FAULT_PEEK").unwrap_or_default();
    let regs = peeks.split(',').filter_map(|a| match a.strip_prefix('r') {
        Some(n) => thread::register(n.parse().ok()?).map(|v| v as u32),
        None => u32::from_str_radix(a.trim_start_matches("0x"), 16).ok(),
    });
    for a in regs {
        let words: Vec<String> = (0..std::env::var("WN_FAULT_PEEK_N").ok().and_then(|n| n.parse().ok()).unwrap_or(16u32)).map(|i| format!("{:08x}", mem::r32(a.wrapping_add(i * 4)))).collect();
        eprintln!("    peek {a:#010x}: {}", words.join(" "));
    }
    if guest < mem::RESERVATION {
        fatal(&format!("access fault at guest address {guest:#010x} (host {addr:#x}); thread blocks {cur:x?}"));
    }
    fatal(&format!("segmentation fault at host address {addr:#x}"));
}

/// Prints the host call chain with the recompiled function names (`f_<guest address>`).
pub fn backtrace() {
    let mut frames = [std::ptr::null_mut::<libc::c_void>(); 48];
    // SAFETY: plain libc calls on a local buffer.
    unsafe {
        let n = libc::backtrace(frames.as_mut_ptr(), frames.len() as libc::c_int);
        for &f in &frames[..n as usize] {
            let mut info: libc::Dl_info = std::mem::zeroed();
            if libc::dladdr(f, &mut info) != 0 && !info.dli_sname.is_null() {
                let name = CStr::from_ptr(info.dli_sname).to_string_lossy();
                if name.starts_with("f_") || name.starts_with("xboxkrnl_") || name.starts_with("export_") {
                    eprintln!("    at {name}");
                }
            }
        }
    }
}

/// Installs the SIGSEGV/SIGBUS handler that reports guest addresses.
pub fn install_fault_handler() {
    // SAFETY: standard sigaction with SA_SIGINFO.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_segv as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGBUS, &sa, std::ptr::null_mut());
    }
}

extern "C" fn on_dump(_sig: libc::c_int) {
    eprintln!("--- stack of {} ---", std::thread::current().name().unwrap_or("?"));
    backtrace();
}

/// Prints the recompiled call chain of every guest thread (used when a run stalls).
pub fn dump_all_threads() {
    // SAFETY: installs a handler, then signals each guest thread in turn.
    unsafe {
        libc::signal(libc::SIGUSR2, on_dump as *const () as usize);
        let pid = libc::getpid();
        for (tid, _) in thread::thread_ids() {
            libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGUSR2);
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
}

/// Host `jmp_buf` of one guest `jmp_buf` (glibc's is 200 bytes).
#[repr(C, align(16))]
struct HostJmpBuf([u8; 512]);

/// Host buffers of the guest `jmp_buf`s that went through `setjmp`, by guest address. Boxed so that a
/// buffer never moves; kept for the life of the process (guest stacks reuse a few addresses).
static SETJMP_SLOTS: std::sync::Mutex<Option<std::collections::HashMap<u32, Box<HostJmpBuf>>>> = std::sync::Mutex::new(None);

/// The host buffer for the guest `jmp_buf` at `jb`, created on first use.
#[no_mangle]
pub extern "C" fn rt_setjmp_slot(jb: u32) -> *mut c_void {
    let mut g = SETJMP_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let b = g.get_or_insert_with(Default::default).entry(jb).or_insert_with(|| Box::new(HostJmpBuf([0; 512])));
    std::ptr::from_mut::<HostJmpBuf>(b).cast()
}

/// The host buffer an earlier `setjmp` on `jb` left, or null.
#[no_mangle]
pub extern "C" fn rt_setjmp_find(jb: u32) -> *mut c_void {
    let mut g = SETJMP_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    g.as_mut().and_then(|m| m.get_mut(&jb)).map_or(std::ptr::null_mut(), |b| std::ptr::from_mut::<HostJmpBuf>(b).cast())
}

/// `longjmp` on a guest `jmp_buf` that no recompiled `setjmp` call site filled.
#[no_mangle]
pub extern "C" fn rt_setjmp_missing(jb: u32) -> ! {
    fatal(&format!("longjmp on guest jmp_buf {jb:#010x} that no recompiled setjmp call filled"))
}
