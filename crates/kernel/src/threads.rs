//! Guest threads, handles and object references.

use crate::sync::{self, lock, notify, notify_obj, STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER, STATUS_SUCCESS};
use runtime::mem;
use runtime::{rt, thread, PPCContext};

const CREATE_SUSPENDED: u32 = 1;

thread_local! {
    /// Process type of the calling thread: 1 title (the default), 2 system (xam and its threads).
    static PROCESS_TYPE: std::cell::Cell<u32> = const { std::cell::Cell::new(1) };
}

/// Sets the process type of the calling thread (`KeSetCurrentProcessType`); threads it creates inherit it.
pub fn set_process_type(t: u32) {
    PROCESS_TYPE.set(t);
}

pub fn process_type() -> u32 {
    PROCESS_TYPE.get()
}
/// Offset in the KTHREAD where the exit status is kept.
const KTHREAD_EXIT_STATUS: u32 = 0x1D0;

fn thread_finished(kthread: u32, status: u32) {
    let _g = lock();
    mem::w32(kthread + KTHREAD_EXIT_STATUS, status);
    mem::w32(kthread + 4, 1); // signal state: terminated
    notify_obj(kthread);
}

/// ExCreateThread(handle*, stack_size, thread_id*, xapi_startup, start_address, start_context, flags).
fn create_thread(c: &mut PPCContext) -> u32 {
    let (handle_ptr, stack, id_ptr) = (c.arg(3), c.arg(4), c.arg(5));
    let (xapi, start, ctx_arg, flags) = (c.arg(6), c.arg(7), c.arg(8), c.arg(9));
    let b = thread::new_blocks(if stack == 0 { 0x40000 } else { stack }, start);
    let proc_mask = flags >> 24;
    if proc_mask != 0 {
        thread::set_cpu(b.kthread, proc_mask.trailing_zeros().min(5) as u8);
    }
    let suspended = flags & CREATE_SUSPENDED != 0;
    {
        let mut g = lock();
        if suspended {
            g.suspend.insert(b.kthread, 1);
        }
        let h = sync::new_handle(&mut g, b.kthread);
        if handle_ptr != 0 {
            mem::w32(handle_ptr, h);
        }
    }
    if id_ptr != 0 {
        mem::w32(id_ptr, b.thread_id);
    }
    let name = format!("guest-{:x}", b.thread_id);
    sync::note_object(b.kthread, &format!("ExCreateThread, start {}", crate::modules::describe_address(start)), c.lr as u32);
    let kthread = b.kthread;
    let ptype = process_type();
    thread::spawn(&name, b, move |cx| {
        set_process_type(ptype);
        {
            let mut g = lock();
            while g.suspend.get(&kthread).copied().unwrap_or(0) > 0 {
                g = sync::wait_cv(g, None);
            }
        }
        let status = if xapi != 0 {
            rt::guest_call_args(cx, xapi, &[start, ctx_arg])
        } else {
            rt::guest_call_args(cx, start, &[ctx_arg])
        };
        thread_finished(kthread, status);
    })
    .expect("spawn guest thread");
    STATUS_SUCCESS
}

fn terminate_thread(code: u32) -> ! {
    if let Some(b) = thread::current() {
        thread_finished(b.kthread, code);
    }
    // The recompiled call chain cannot be unwound; the thread stays parked until the process ends.
    loop {
        std::thread::park();
    }
}

crate::exports! { EXPORTS;
    0x000d, xboxkrnl_000d, "ExCreateThread", |c| { let r = create_thread(c); c.ret(r) };
    0x0019, xboxkrnl_0019, "ExTerminateThread", |c| terminate_thread(c.arg(3));
    0x0092, xboxkrnl_0092, "KeResumeThread", |c| {
        let mut g = lock();
        // Handles (as ExCreateThread returns them) and KTHREAD pointers are both accepted.
        let t = if c.arg(3) >= 0xF800_0000 { sync::resolve(&g, c.arg(3)).unwrap_or(0) } else { c.arg(3) };
        let prev = g.suspend.get(&t).copied().unwrap_or(0);
        if prev > 0 {
            g.suspend.insert(t, prev - 1);
        }
        notify();
        c.ret(prev);
    };
    // NtResumeThread(handle, previous_suspend_count*): as KeResumeThread, on a handle.
    0x00f5, xboxkrnl_00f5, "NtResumeThread", |c| {
        let mut g = lock();
        let t = sync::resolve(&g, c.arg(3)).unwrap_or(0);
        let prev = g.suspend.get(&t).copied().unwrap_or(0);
        if prev > 0 {
            g.suspend.insert(t, prev - 1);
        }
        notify();
        drop(g);
        if c.arg(4) != 0 {
            mem::w32(c.arg(4), prev);
        }
        c.ret(if t == 0 { STATUS_INVALID_HANDLE } else { STATUS_SUCCESS });
    };
    0x0097, xboxkrnl_0097, "KeSetAffinityThread", |c| {
        let (mut t, mask, prev) = (c.arg(3), c.arg(4), c.arg(5));
        if t >= 0xF800_0000 {
            // xam passes the handle it got from ExCreateThread.
            t = sync::resolve(&lock(), t).unwrap_or(0);
        }
        if mask == 0 {
            c.ret(STATUS_INVALID_PARAMETER);
        } else {
            let old = thread::set_cpu(t, mask.trailing_zeros().min(5) as u8);
            if prev != 0 {
                mem::w32(prev, 1 << old);
            }
            c.ret(STATUS_SUCCESS);
        }
    };
    0x0066, xboxkrnl_0066, "KeGetCurrentProcessType", |c| c.ret(process_type());
    0x009a, xboxkrnl_009a, "KeSetCurrentProcessType", |c| { set_process_type(c.arg(3)); c.ret(0) };
    0x00cf, xboxkrnl_00cf, "NtClose", |c| {
        let mut g = lock();
        let obj = g.handles.remove(&c.arg(3));
        if let Some(o) = obj {
            crate::fs::closed(o);
        }
        let ok = obj.is_some();
        c.ret(if ok { STATUS_SUCCESS } else { STATUS_INVALID_HANDLE });
    };
    0x00da, xboxkrnl_00da, "NtDuplicateObject", |c| {
        let mut g = lock();
        match sync::resolve(&g, c.arg(3)) {
            Some(o) => {
                let h = sync::new_handle(&mut g, o);
                if c.arg(4) != 0 {
                    mem::w32(c.arg(4), h);
                }
                c.ret(STATUS_SUCCESS);
            }
            None => c.ret(STATUS_INVALID_HANDLE),
        }
    };
    0x0110, xboxkrnl_0110, "ObReferenceObjectByHandle", |c| {
        let g = lock();
        match sync::resolve(&g, c.arg(3)) {
            Some(o) => {
                if c.arg(5) != 0 {
                    mem::w32(c.arg(5), o);
                }
                c.ret(STATUS_SUCCESS);
            }
            None => c.ret(STATUS_INVALID_HANDLE),
        }
    };
    0x0105, xboxkrnl_0105, "ObDereferenceObject", |_c| ();
}

#[cfg(test)]
mod tests {
    use super::*;
    use runtime::PPCContext;
    use crate::sync::wait_objects;
    use std::time::Duration;

    /// Registers a native "function" so a thread entry can run without recompiled code.
    unsafe extern "C" fn entry(c: *mut PPCContext) {
        unsafe { (*c).r[3] = u64::from(0x1234u32) };
    }

    #[test]
    fn thread_runs_exits_and_is_waitable() {
        mem::init().unwrap();
        runtime::module::register_native(0x7E00_0000, entry);
        let mut c = PPCContext::new();
        let hp = mem::sys_alloc(8, 8);
        c.r[3] = hp as u64;
        c.r[7] = 0x7E00_0000;
        c.r[9] = 1; // suspended
        xboxkrnl_000d(&mut *c);
        let h = mem::r32(hp);
        let kthread = *lock().handles.get(&h).unwrap();
        assert_eq!(wait_objects(&[kthread], false, Some(Duration::from_millis(30))), sync::STATUS_TIMEOUT);
        c.r[3] = kthread as u64;
        xboxkrnl_0092(&mut *c);
        assert_eq!(c.r[3], 1);
        assert_eq!(wait_objects(&[kthread], false, Some(Duration::from_secs(5))), 0);
        assert_eq!(mem::r32(kthread + KTHREAD_EXIT_STATUS), 0x1234);
        c.r[3] = h as u64;
        xboxkrnl_00cf(&mut *c);
        assert_eq!(c.r[3], 0);
    }
}
