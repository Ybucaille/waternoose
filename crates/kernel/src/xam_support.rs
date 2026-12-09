//! Real implementations of the kernel exports xam relies on from its own start: thread-local slots,
//! read/write locks, counted strings, the module handle lookup.

use crate::sync::{
    current_kthread, dpc_insert, event_set, init_header, lock, new_handle, resolve, set_state, STATUS_INVALID_HANDLE,
    STATUS_SUCCESS, T_MUTANT, T_NOTIFICATION_TIMER, T_SYNCHRONIZATION_TIMER,
};
use runtime::mem;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

static NEXT_TLS_SLOT: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static TLS_SLOTS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

fn tls_get(slot: u32) -> u32 {
    TLS_SLOTS.with(|s| s.borrow().get(slot as usize).copied().unwrap_or(0))
}

fn tls_set(slot: u32, v: u32) {
    TLS_SLOTS.with(|s| {
        let mut s = s.borrow_mut();
        if s.len() <= slot as usize {
            s.resize(slot as usize + 1, 0);
        }
        s[slot as usize] = v;
    })
}

// ---- read/write locks: a guest word, 0 free, -1 held exclusively, n > 0 held by n readers.
// The lock word is the first field of X_ERWLOCK; the kernel lock serialises every change.

fn rw_acquire(l: u32, exclusive: bool, wait: bool) -> bool {
    let mut g = lock();
    loop {
        let st = mem::r32(l) as i32;
        if exclusive && st == 0 {
            mem::w32(l, -1i32 as u32);
            return true;
        }
        if !exclusive && st >= 0 {
            mem::w32(l, (st + 1) as u32);
            return true;
        }
        if !wait {
            return false;
        }
        g = crate::sync::wait_cv_on(g, Some(Duration::from_millis(50)), &[l]);
    }
}

fn rw_release(l: u32) {
    let _g = lock();
    let st = mem::r32(l) as i32;
    mem::w32(l, if st > 0 { (st - 1) as u32 } else { 0 });
    crate::sync::notify_obj(l);
}

// ---- counted strings: `{ u16 length, u16 maximum, u32 buffer }`, bytes (ANSI) or big-endian units (Unicode)

fn utf16_len(p: u32) -> u32 {
    let mut n = 0;
    while mem::r16(p + 2 * n) != 0 {
        n += 1;
    }
    n
}

fn copy_counted(dst: u32, src: u32) {
    if src == 0 {
        mem::w16(dst, 0);
        return;
    }
    let (len, max, buf) = (u32::from(mem::r16(src)), u32::from(mem::r16(dst + 2)), mem::r32(dst + 4));
    let n = len.min(max);
    let bytes = mem::read_bytes(mem::r32(src + 4), n as usize);
    mem::write_bytes(buf, &bytes);
    mem::w16(dst, n as u16);
}

// ---- timers: one host thread per armed timer; `GENERATION` makes a cancel or re-arm retire the older thread

static GENERATION: Mutex<Option<HashMap<u32, u64>>> = Mutex::new(None);

fn timer_cancel(t: u32) -> bool {
    let mut g = GENERATION.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    let was = m.get(&t).is_some_and(|v| v & 1 == 1);
    let next = (m.get(&t).copied().unwrap_or(0) | 1) + 1; // even = idle
    m.insert(t, next);
    was
}

/// Arms `t`: `due` is a `LARGE_INTEGER` (negative: relative, 100 ns); `period_ms` repeats.
/// `apc` = `(thread, routine, context)`: a user APC queued on the thread at each expiry (routine 0: none).
fn timer_set(t: u32, due: i64, period_ms: u32, dpc: u32, apc: (u32, u32, u32)) -> bool {
    let was = timer_cancel(t);
    let gen = {
        let mut g = GENERATION.lock().unwrap();
        let m = g.get_or_insert_with(HashMap::new);
        let v = m[&t] + 1; // odd = armed
        m.insert(t, v);
        v
    };
    set_state(t, 0);
    let first = if due < 0 { Duration::from_nanos(due.unsigned_abs().saturating_mul(100)) } else { Duration::ZERO };
    let name = format!("timer-{t:08x}");
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            let mut wait = first;
            loop {
                std::thread::sleep(wait);
                if GENERATION.lock().unwrap().as_ref().and_then(|m| m.get(&t).copied()) != Some(gen) {
                    return;
                }
                {
                    let _g = lock();
                    set_state(t, 1);
                    crate::sync::notify_obj(t);
                }
                if dpc != 0 {
                    dpc_insert(dpc, 0, 0);
                }
                if apc.1 != 0 {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() as u64 / 100 + 116_444_736_000_000_000;
                    crate::sync::apc_queue(apc.0, apc.1, apc.2, now as u32, (now >> 32) as u32);
                }
                if period_ms == 0 {
                    return;
                }
                wait = Duration::from_millis(u64::from(period_ms));
            }
        })
        .expect("timer thread");
    was
}

fn pool_alloc(size: u32) -> u32 {
    mem::sys_alloc(size.max(16), 16)
}

fn new_object(size: u32, init: impl FnOnce(u32)) -> (u32, u32) {
    let o = mem::sys_alloc(size, 16);
    init(o);
    let mut g = lock();
    (new_handle(&mut g, o), o)
}

crate::exports! { EXPORTS;
    0x00b2, xboxkrnl_00b2, "KfRaiseIrql", |c| c.ret(0);
    0x00d0, xboxkrnl_00d0, "NtCreateDirectoryObject", |c| {
        let (h, _) = new_object(0x20, |_| ());
        if c.arg(3) != 0 {
            mem::w32(c.arg(3), h);
        }
        c.ret(STATUS_SUCCESS);
    };
    0x0009, xboxkrnl_0009, "ExAllocatePool", |c| { let p = pool_alloc(c.arg(3)); c.ret(p) };
    0x000a, xboxkrnl_000a, "ExAllocatePoolWithTag", |c| { let p = pool_alloc(c.arg(3)); c.ret(p) };
    0x000b, xboxkrnl_000b, "ExAllocatePoolTypeWithTag", |c| { let p = pool_alloc(c.arg(3)); c.ret(p) };
    0x000f, xboxkrnl_000f, "ExFreePool", |_c| ();
    0x0084, xboxkrnl_0084, "KeQuerySystemTime", |c| {
        let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        mem::w64(c.arg(3), (unix.as_nanos() / 100) as u64 + 116_444_736_000_000_000);
    };
    0x0082, xboxkrnl_0082, "KeQueryInterruptTime", |c| c.r[3] = runtime::rt::timebase() * 10_000_000 / runtime::rt::TIMEBASE_HZ;
    0x028a, xboxkrnl_028a, "NtAllocateEncryptedMemory", |c| {
        // (flags, size, base*): plain memory, nothing is encrypted here.
        match mem::vmem_alloc(0, (c.arg(4) + 0xFFFF) & !0xFFFF, 0x10000) {
            Some(a) => {
                mem::w32(c.arg(5), a);
                c.ret(STATUS_SUCCESS);
            }
            None => c.ret(0xC000_0017),
        }
    };
    0x00f6, xboxkrnl_00f6, "NtSetEvent", |c| {
        let obj = resolve(&lock(), c.arg(3));
        match obj {
            Some(o) => {
                let prev = event_set(o);
                if c.arg(4) != 0 {
                    mem::w32(c.arg(4), prev);
                }
                c.ret(STATUS_SUCCESS);
            }
            None => c.ret(STATUS_INVALID_HANDLE),
        }
    };
    0x00ce, xboxkrnl_00ce, "NtClearEvent", |c| {
        let g = lock();
        match resolve(&g, c.arg(3)) {
            Some(o) => {
                set_state(o, 0);
                c.ret(STATUS_SUCCESS);
            }
            None => c.ret(STATUS_INVALID_HANDLE),
        }
    };
    0x007f, xboxkrnl_007f, "KePulseEvent", |c| {
        let _g = lock();
        let prev = crate::sync::state_of(c.arg(3));
        set_state(c.arg(3), 1);
        crate::sync::notify_obj(c.arg(3));
        set_state(c.arg(3), 0);
        c.ret(prev as u32);
    };
    0x00d4, xboxkrnl_00d4, "NtCreateMutant", |c| {
        let owned = c.arg(5) != 0;
        let (h, _) = new_object(0x20, |o| {
            init_header(o, T_MUTANT, i32::from(!owned));
            mem::w32(o + 0x18, if owned { crate::sync::current_kthread() } else { 0 });
        });
        if c.arg(3) != 0 {
            mem::w32(c.arg(3), h);
        }
        c.ret(STATUS_SUCCESS);
    };
    0x00f2, xboxkrnl_00f2, "NtReleaseMutant", |c| {
        let g = lock();
        match resolve(&g, c.arg(3)) {
            Some(o) => {
                // Release one level of ownership; the mutant frees up at state 1.
                let st = crate::sync::state_of(o) + 1;
                set_state(o, st.min(1));
                if st >= 1 {
                    mem::w32(o + 0x18, 0);
                    crate::sync::notify_obj(o);
                }
                c.ret(STATUS_SUCCESS);
            }
            None => c.ret(STATUS_INVALID_HANDLE),
        }
    };
    0x0075, xboxkrnl_0075, "KeInitializeTimerEx", |c| {
        let kind = if c.arg(4) == 0 { T_NOTIFICATION_TIMER } else { T_SYNCHRONIZATION_TIMER };
        init_header(c.arg(3), kind, 0);
        mem::fill(c.arg(3) + 0x10, 0, 0x10);
    };
    0x00a6, xboxkrnl_00a6, "KeSetTimer", |c| { let was = timer_set(c.arg(3), c.r[4] as i64, 0, c.arg(5), (0, 0, 0)); c.ret(u32::from(was)) };
    0x00a7, xboxkrnl_00a7, "KeSetTimerEx", |c| { let was = timer_set(c.arg(3), c.r[4] as i64, c.arg(5), c.arg(6), (0, 0, 0)); c.ret(u32::from(was)) };
    0x0054, xboxkrnl_0054, "KeCancelTimer", |c| { let was = timer_cancel(c.arg(3)); c.ret(u32::from(was)) };
    0x00d7, xboxkrnl_00d7, "NtCreateTimer", |c| {
        let kind = if c.arg(5) == 0 { T_NOTIFICATION_TIMER } else { T_SYNCHRONIZATION_TIMER };
        let (h, _) = new_object(0x20, |o| init_header(o, kind, 0));
        if c.arg(3) != 0 {
            mem::w32(c.arg(3), h);
        }
        c.ret(STATUS_SUCCESS);
    };
    // NtSetTimerEx(handle, due*, apc_routine, apc_mode, apc_context, resume, period_ms, previous_state*)
    0x00fa, xboxkrnl_00fa, "NtSetTimerEx", |c| {
        let obj = resolve(&lock(), c.arg(3));
        let Some(o) = obj else { return c.ret(STATUS_INVALID_HANDLE) };
        // read_timeout turns an absolute due time into a delay; a zero delay fires at once.
        let delay = crate::sync::read_timeout(c.arg(4)).unwrap_or_default();
        let due = -((delay.as_nanos() / 100) as i64).max(1);
        let apc = if c.arg(5) != 0 { (crate::sync::current_kthread(), c.arg(5), c.arg(7)) } else { (0, 0, 0) };
        let was = timer_set(o, due, c.arg(9), 0, apc);
        if c.arg(10) != 0 {
            mem::w32(c.arg(10), u32::from(was));
        }
        c.ret(STATUS_SUCCESS);
    };
    0x00cd, xboxkrnl_00cd, "NtCancelTimer", |c| {
        let obj = resolve(&lock(), c.arg(3));
        match obj {
            Some(o) => {
                let was = timer_cancel(o);
                if c.arg(4) != 0 {
                    mem::w32(c.arg(4), u32::from(was));
                }
                c.ret(STATUS_SUCCESS);
            }
            None => c.ret(STATUS_INVALID_HANDLE),
        }
    };
    0x0152, xboxkrnl_0152, "KeTlsAlloc", |c| c.ret(NEXT_TLS_SLOT.fetch_add(1, Ordering::Relaxed));
    0x0153, xboxkrnl_0153, "KeTlsFree", |c| c.ret(1);
    0x0154, xboxkrnl_0154, "KeTlsGetValue", |c| { let v = tls_get(c.arg(3)); c.ret(v) };
    0x0155, xboxkrnl_0155, "KeTlsSetValue", |c| { tls_set(c.arg(3), c.arg(4)); c.ret(1) };
    0x0195, xboxkrnl_0195, "XexGetModuleHandle", |c| {
        // A null name is the calling process's executable (the title).
        let name = if c.arg(3) == 0 { String::new() } else { mem::cstr(c.arg(3)) };
        let found = if c.arg(3) == 0 {
            crate::vars::address(crate::vars::XEX_EXECUTABLE_MODULE_HANDLE).map(mem::r32).filter(|&h| h != 0)
        } else {
            crate::modules::handle_by_name(&name)
        };
        match found {
            Some(h) => {
                if c.arg(4) != 0 {
                    mem::w32(c.arg(4), h);
                }
                c.ret(STATUS_SUCCESS);
            }
            None => {
                eprintln!("[kernel] XexGetModuleHandle({name:?}): no such module");
                c.ret(crate::sync::STATUS_NOT_FOUND);
            }
        }
    };
    0x0016, xboxkrnl_0016, "ExReleaseReadWriteLock", |c| rw_release(c.arg(3));
    0x0007, xboxkrnl_0007, "ExAcquireReadWriteLockExclusive", |c| { rw_acquire(c.arg(3), true, true); };
    0x0008, xboxkrnl_0008, "ExAcquireReadWriteLockShared", |c| { rw_acquire(c.arg(3), false, true); };
    0x0011, xboxkrnl_0011, "ExInitializeReadWriteLock", |c| mem::fill(c.arg(3), 0, 0x14);
    0x02dd, xboxkrnl_02dd, "ExTryToAcquireReadWriteLockExclusive", |c| { let ok = rw_acquire(c.arg(3), true, false); c.ret(u32::from(ok)) };
    0x02de, xboxkrnl_02de, "ExTryToAcquireReadWriteLockShared", |c| { let ok = rw_acquire(c.arg(3), false, false); c.ret(u32::from(ok)) };
    0x012d, xboxkrnl_012d, "RtlInitUnicodeString", |c| {
        let (s, src) = (c.arg(3), c.arg(4));
        let len = if src == 0 { 0 } else { utf16_len(src) * 2 };
        mem::w16(s, len as u16);
        mem::w16(s + 2, if src == 0 { 0 } else { (len + 2) as u16 });
        mem::w32(s + 4, src);
    };
    0x011a, xboxkrnl_011a, "RtlCompareMemory", |c| {
        let (a, b, n) = (c.arg(3), c.arg(4), c.arg(5));
        let mut i = 0;
        while i < n && mem::r8(a + i) == mem::r8(b + i) {
            i += 1;
        }
        c.ret(i);
    };
    0x0121, xboxkrnl_0121, "RtlCopyString", |c| copy_counted(c.arg(3), c.arg(4));
    0x0122, xboxkrnl_0122, "RtlCopyUnicodeString", |c| copy_counted(c.arg(3), c.arg(4));
    0x0115, xboxkrnl_0115, "RtlAppendStringToString", |c| {
        let (d, s) = (c.arg(3), c.arg(4));
        let (dl, sl, max) = (u32::from(mem::r16(d)), u32::from(mem::r16(s)), u32::from(mem::r16(d + 2)));
        if dl + sl > max {
            c.ret(0xC000_0023);
            return;
        }
        let bytes = mem::read_bytes(mem::r32(s + 4), sl as usize);
        mem::write_bytes(mem::r32(d + 4) + dl, &bytes);
        mem::w16(d, (dl + sl) as u16);
        c.ret(STATUS_SUCCESS);
    };
    0x0127, xboxkrnl_0127, "RtlFreeAnsiString", |_c| ();
    0x0119, xboxkrnl_0119, "RtlCaptureContext", |_c| ();
    0x0101, xboxkrnl_0101, "NtYieldExecution", |c| { std::thread::yield_now(); c.ret(STATUS_SUCCESS) };
    0x010f, xboxkrnl_010f, "ObReferenceObject", |_c| ();
    0x012f, xboxkrnl_012f, "RtlInitializeCriticalSectionAndSpinCount", |c| {
        let cs = c.arg(3);
        mem::fill(cs, 0, 0x1C);
        mem::w8(cs, 1);
        mem::w32(cs + 0x10, 0xFFFF_FFFF);
        c.ret(STATUS_SUCCESS);
    };
    0x0141, xboxkrnl_0141, "RtlTryEnterCriticalSection", |c| {
        let (cs, me) = (c.arg(3), current_kthread());
        let _g = lock();
        let owner = mem::r32(cs + 0x18);
        if owner == 0 || owner == me {
            mem::w32(cs + 0x18, me);
            mem::w32(cs + 0x14, mem::r32(cs + 0x14) + 1);
            mem::w32(cs + 0x10, mem::r32(cs + 0x10).wrapping_add(1));
            c.ret(1);
        } else {
            c.ret(0);
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_slots_and_rw_lock() {
        mem::init().unwrap();
        let (a, b) = (NEXT_TLS_SLOT.fetch_add(1, Ordering::Relaxed), NEXT_TLS_SLOT.fetch_add(1, Ordering::Relaxed));
        tls_set(a, 7);
        assert_eq!((tls_get(a), tls_get(b)), (7, 0));
        let l = mem::sys_alloc(0x14, 8);
        mem::fill(l, 0, 0x14);
        assert!(rw_acquire(l, false, false));
        assert!(rw_acquire(l, false, false));
        assert!(!rw_acquire(l, true, false));
        rw_release(l);
        rw_release(l);
        assert!(rw_acquire(l, true, false));
        assert!(!rw_acquire(l, false, false));
    }

    #[test]
    fn timer_fires_once_and_cancels() {
        mem::init().unwrap();
        let t = mem::sys_alloc(0x20, 16);
        init_header(t, T_NOTIFICATION_TIMER, 0);
        timer_set(t, -10_000, 0, 0, (0, 0, 0)); // 1 ms
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(crate::sync::state_of(t), 1);
        set_state(t, 0);
        timer_set(t, -100_000_000, 0, 0, (0, 0, 0)); // 10 s
        assert!(timer_cancel(t));
        assert!(!timer_cancel(t));
    }
}
