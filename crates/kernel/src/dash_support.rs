//! Kernel objects the dashboard run reaches: object manager helpers, `KeInitializeEvent`, semaphores and I/O
//! completion ports by handle. Same style as `sync.rs`: the state lives in guest memory, the kernel lock serialises.

use crate::sync::{self, init_header, lock, new_handle, note_object, notify, resolve, STATUS_INVALID_HANDLE, STATUS_SUCCESS, STATUS_TIMEOUT};
use runtime::mem;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Instant;

const STATUS_DEVICE_NOT_CONNECTED: u32 = 0xC000_009D;

/// I/O completion ports by guest object address: queued `(key, apc context, status, information)` packets.
type Packets = HashMap<u32, VecDeque<(u32, u32, u32, u32)>>;

static PORTS: Mutex<Option<Packets>> = Mutex::new(None);

fn with_ports<R>(f: impl FnOnce(&mut Packets) -> R) -> R {
    f(PORTS.lock().unwrap().get_or_insert_with(HashMap::new))
}

/// NtRemoveIoCompletion(handle, key*, apc_context*, iosb*, timeout*): waits for a packet.
fn remove_completion(c: &runtime::PPCContext) -> u32 {
    let deadline = sync::read_timeout(c.arg(7)).map(|d| Instant::now() + d);
    let mut g = lock();
    let Some(port) = resolve(&g, c.arg(3)) else { return STATUS_INVALID_HANDLE };
    let mut mark = None;
    loop {
        if let Some((key, ctx, status, info)) = with_ports(|p| p.get_mut(&port).and_then(|q| q.pop_front())) {
            mem::w32(c.arg(4), key);
            if c.arg(5) != 0 {
                mem::w32(c.arg(5), ctx);
            }
            if c.arg(6) != 0 {
                mem::w32(c.arg(6), status);
                mem::w32(c.arg(6) + 4, info);
            }
            return STATUS_SUCCESS;
        }
        if mark.is_none() {
            mark = Some(sync::WaitMark::new(&[port]));
        }
        match deadline {
            None => g = sync::wait_cv(g, None),
            Some(d) => {
                let now = Instant::now();
                if now >= d {
                    return STATUS_TIMEOUT;
                }
                g = sync::wait_cv(g, Some(d - now));
            }
        }
    }
}

/// Upper case of one UTF-16 code unit, as `RtlUpcaseUnicodeChar` does for the BMP.
pub fn upcase(c: u16) -> u16 {
    char::from_u32(u32::from(c)).map_or(c, |ch| {
        let mut u = ch.to_uppercase();
        match (u.next(), u.next()) {
            (Some(x), None) if (x as u32) < 0x10000 => x as u16,
            _ => c,
        }
    })
}

fn first_call(name: &'static str, flag: &std::sync::atomic::AtomicBool) {
    if !flag.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!("[kernel] stub {name} called for the first time");
    }
}

/// `xam` ordinal 0x3DB, imported by dash through a thunk (`g_XuiAutomation` in Xenia's table; to settle when reached).
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn xam_03db(cp: *mut crate::PPCContext) {
    static FIRST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    first_call("xam:0x3db", &FIRST);
    // SAFETY: recompiled code passes its live context.
    unsafe { (*cp).r[3] = 0 };
}

crate::exports! { EXPORTS;
    0x00d3, xboxkrnl_00d3, "NtCreateIoCompletion", |c| {
        // NtCreateIoCompletion(handle*, access, attributes*, concurrency)
        let o = mem::sys_alloc(0x20, 16);
        init_header(o, 0x0A, 0);
        note_object(o, "NtCreateIoCompletion", c.lr as u32);
        with_ports(|p| p.insert(o, VecDeque::new()));
        let h = new_handle(&mut lock(), o);
        mem::w32(c.arg(3), h);
        c.ret(STATUS_SUCCESS);
    };
    0x00f8, xboxkrnl_00f8, "NtSetIoCompletion", |c| {
        // NtSetIoCompletion(handle, key, apc_context, status, information)
        let g = lock();
        let Some(port) = resolve(&g, c.arg(3)) else { return c.ret(STATUS_INVALID_HANDLE) };
        with_ports(|p| p.entry(port).or_default().push_back((c.arg(4), c.arg(5), c.arg(6), c.arg(7))));
        notify();
        c.ret(STATUS_SUCCESS);
    };
    0x00f4, xboxkrnl_00f4, "NtRemoveIoCompletion", |c| { let r = remove_completion(c); c.ret(r) };
    0x0149, xboxkrnl_0149, "RtlUpcaseUnicodeChar", |c| c.ret(u32::from(upcase(c.arg(3) as u16)));
    0x011f, xboxkrnl_011f, "RtlCompareUnicodeStringN", |c| {
        // RtlCompareUnicodeStringN(a*, b*, count, case_insensitive): compares up to `count` characters.
        let units = |p: u32| -> Vec<u16> { (0..u32::from(mem::r16(p)) / 2).map(|i| mem::r16(mem::r32(p + 4) + 2 * i)).collect() };
        let (a, b) = (units(c.arg(3)), units(c.arg(4)));
        let n = c.arg(5) as usize;
        let fold = |u: &u16| if c.arg(6) != 0 { upcase(*u) } else { *u };
        let (a, b): (Vec<u16>, Vec<u16>) = (a.iter().take(n).map(fold).collect(), b.iter().take(n).map(fold).collect());
        let r = match a.iter().zip(&b).find(|(x, y)| x != y) {
            Some((x, y)) => i32::from(*x) - i32::from(*y),
            None => a.len() as i32 - b.len() as i32,
        };
        c.ret(r as u32);
    };
    0x00fc, xboxkrnl_00fc, "NtSuspendThread", |c| {
        eprintln!("[kernel] NtSuspendThread({:#x}): suspension of running threads is not implemented", c.arg(3));
        if c.arg(4) != 0 { mem::w32(c.arg(4), 0) }
        c.ret(STATUS_SUCCESS);
    };
    0x0239, xboxkrnl_0239, "ExIsBetaFeatureEnabled", |c| c.ret(0);
    // ObCreateObject(type, attributes, size, object*): a zeroed object body.
    0x0102, xboxkrnl_0102, "ObCreateObject", |c| {
        let o = mem::sys_alloc(c.arg(5).max(16), 16);
        mem::w32(c.arg(6), o);
        c.ret(STATUS_SUCCESS);
    };
    // ObInsertObject(object, attributes, pointer_bias, handle*): a handle for an object ObCreateObject made.
    0x0108, xboxkrnl_0108, "ObInsertObject", |c| {
        let h = new_handle(&mut lock(), c.arg(3));
        if c.arg(6) != 0 {
            mem::w32(c.arg(6), h);
        }
        c.ret(STATUS_SUCCESS);
    };
    0x0070, xboxkrnl_0070, "KeInitializeEvent", |c| {
        // KeInitializeEvent(event, type (0 notification, 1 synchronization), state)
        let kind = if c.arg(4) == 0 { sync::T_NOTIFICATION_EVENT } else { sync::T_SYNCHRONIZATION_EVENT };
        init_header(c.arg(3), kind, i32::from(c.arg(5) != 0));
        note_object(c.arg(3), "KeInitializeEvent", c.lr as u32);
    };
    0x00d5, xboxkrnl_00d5, "NtCreateSemaphore", |c| {
        // NtCreateSemaphore(handle*, attributes*, initial, maximum)
        let s = mem::sys_alloc(0x20, 16);
        init_header(s, sync::T_SEMAPHORE, c.arg(5) as i32);
        mem::w32(s + 0x10, c.arg(6));
        note_object(s, "NtCreateSemaphore", c.lr as u32);
        let h = new_handle(&mut lock(), s);
        if c.arg(3) != 0 {
            mem::w32(c.arg(3), h);
        }
        c.ret(STATUS_SUCCESS);
    };
    0x00f3, xboxkrnl_00f3, "NtReleaseSemaphore", |c| {
        // NtReleaseSemaphore(handle, count, previous*)
        let g = lock();
        let Some(s) = resolve(&g, c.arg(3)) else { return c.ret(STATUS_INVALID_HANDLE) };
        let prev = sync::state_of(s);
        let new = prev.saturating_add(c.arg(4) as i32);
        if new > mem::r32(s + 0x10) as i32 {
            return c.ret(sync::STATUS_SEMAPHORE_LIMIT_EXCEEDED);
        }
        sync::set_state(s, new);
        if c.arg(5) != 0 {
            mem::w32(c.arg(5), prev as u32);
        }
        notify();
        c.ret(STATUS_SUCCESS);
    };
}

crate::stubs! { STUBS;
    0x0271, xboxkrnl_0271, "VdEnableHDCP", 0;
    0x01cf, xboxkrnl_01cf, "VdSendClosedCaptionData", 0;
    0x01b8, xboxkrnl_01b8, "VdGetClosedCaptionReadyStatus", 0;
    0x01d0, xboxkrnl_01d0, "VdSetCGMSOption", 0;
    0x01d7, xboxkrnl_01d7, "VdSetMacrovisionOption", 0;
    0x01db, xboxkrnl_01db, "VdSetWSSOption", 0;
    0x0272, xboxkrnl_0272, "VdRegisterHDCPNotification", 0;
    0x02d7, xboxkrnl_02d7, "VdSetSCMSState", 0;
    0x02d6, xboxkrnl_02d6, "VdSetCGMSState", 0;
    0x01b3, xboxkrnl_01b3, "VdEnableClosedCaption", 0;
    0x02d9, xboxkrnl_02d9, "VdGetOption", 0;
    0x02da, xboxkrnl_02da, "VdSetOption", 0;
    0x0270, xboxkrnl_0270, "VdEnumerateVideoModes", 0;
    0x026f, xboxkrnl_026f, "VdReadEEDIDBlock", 0xC000_0001u32;
    0x0379, xboxkrnl_0379, "VdSetStudioRGBMode", 0;
    0x027d, xboxkrnl_027d, "HalRegisterPowerDownCallback", 0;
    0x0024, xboxkrnl_0024, "HalOpenCloseODDTray", 0;
    0x0222, xboxkrnl_0222, "XUsbcamCreate", STATUS_DEVICE_NOT_CONNECTED;
    0x0223, xboxkrnl_0223, "XUsbcamDestroy", 0;
    0x021b, xboxkrnl_021b, "XUsbcamGetConfig", STATUS_DEVICE_NOT_CONNECTED;
    0x021c, xboxkrnl_021c, "XUsbcamSetConfig", STATUS_DEVICE_NOT_CONNECTED;
    0x0220, xboxkrnl_0220, "XUsbcamSetView", STATUS_DEVICE_NOT_CONNECTED;
    0x021a, xboxkrnl_021a, "XUsbcamSetCaptureMode", STATUS_DEVICE_NOT_CONNECTED;
    0x021e, xboxkrnl_021e, "XUsbcamReadFrame", STATUS_DEVICE_NOT_CONNECTED;
    0x021d, xboxkrnl_021d, "XUsbcamGetState", 0;
    0x01fb, xboxkrnl_01fb, "XAudioEndDigitalBypassMode", 0;
    0x01fc, xboxkrnl_01fc, "XAudioSubmitDigitalPacket", 0;
    0x01fa, xboxkrnl_01fa, "XAudioBeginDigitalBypassMode", 0;
    0x00c2, xboxkrnl_00c2, "MmMapIoSpace", 0;
    0x0100, xboxkrnl_0100, "NtWriteFileGather", 0xC000_00A2u32;
    0x0109, xboxkrnl_0109, "ObIsTitleObject", 0;
    0x0034, xboxkrnl_0034, "IoCheckShareAccess", 0;
    0x0047, xboxkrnl_0047, "IoSetShareAccess", 0;
    0x0045, xboxkrnl_0045, "IoRemoveShareAccess", 0;
    0x0363, xboxkrnl_0363, "XeKeysGetTruncatedSecondaryConsoleId", 0xC000_0001u32;
    0x0275, xboxkrnl_0275, "XexTransformImageKey", 0xC000_0001u32;
    0x010b, xboxkrnl_010b, "ObLookupThreadByThreadId", 0xC000_0225u32;
    0x0021, xboxkrnl_0021, "FscSetCacheElementCount", 0;
    0x00c6, xboxkrnl_00c6, "MmQueryStatistics", 0xC000_0001u32;
    0x01ef, xboxkrnl_01ef, "XInputdSetRFPowerMode", 0;
    // A valid page-table entry: dash checks (once per page of its code) that the page is mapped.
    0x02a4, xboxkrnl_02a4, "KeGetImagePageTableEntry", 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PPCContext;

    #[test]
    fn upcase_maps_the_basic_plane() {
        assert_eq!(upcase(u16::from(b'a')), u16::from(b'A'));
        assert_eq!(upcase(u16::from(b'Z')), u16::from(b'Z'));
        assert_eq!(upcase(0x00E9), 0x00C9); // e acute
        assert_eq!(upcase(0x00DF), 0x00DF); // sharp s has no single-unit upper case
    }

    #[test]
    fn completion_ports_queue_and_time_out() {
        mem::init().unwrap();
        let mut c = PPCContext::new();
        let hp = mem::sys_alloc(16, 8);
        c.r[3] = hp as u64;
        xboxkrnl_00d3(&mut *c);
        let h = mem::r32(hp);
        // Empty port with a zero timeout: nothing to remove.
        let (key, ctx, iosb, to) = (mem::sys_alloc(4, 4), mem::sys_alloc(4, 4), mem::sys_alloc(8, 8), mem::sys_alloc(8, 8));
        mem::w64(to, (-10i64) as u64); // a relative timeout of one microsecond
        c.r[3] = h as u64;
        c.r[4] = key as u64;
        c.r[5] = ctx as u64;
        c.r[6] = iosb as u64;
        c.r[7] = to as u64;
        xboxkrnl_00f4(&mut *c);
        assert_eq!(c.r[3] as u32, STATUS_TIMEOUT);
        // Queue a packet, then it comes out with its fields.
        c.r[3] = h as u64;
        c.r[4] = 7;
        c.r[5] = 0x1234;
        c.r[6] = 0;
        c.r[7] = 99;
        xboxkrnl_00f8(&mut *c);
        assert_eq!(c.r[3], 0);
        c.r[3] = h as u64;
        c.r[4] = key as u64;
        c.r[5] = ctx as u64;
        c.r[6] = iosb as u64;
        c.r[7] = 0;
        xboxkrnl_00f4(&mut *c);
        assert_eq!(c.r[3], 0);
        assert_eq!((mem::r32(key), mem::r32(ctx), mem::r32(iosb), mem::r32(iosb + 4)), (7, 0x1234, 0, 99));
    }

    #[test]
    fn semaphores_by_handle() {
        mem::init().unwrap();
        let mut c = PPCContext::new();
        let hp = mem::sys_alloc(8, 8);
        c.r[3] = hp as u64;
        c.r[5] = 1;
        c.r[6] = 3;
        xboxkrnl_00d5(&mut *c);
        let h = mem::r32(hp);
        let prev = mem::sys_alloc(4, 4);
        c.r[3] = h as u64;
        c.r[4] = 2;
        c.r[5] = prev as u64;
        xboxkrnl_00f3(&mut *c);
        assert_eq!((c.r[3], mem::r32(prev)), (0, 1));
        c.r[3] = h as u64;
        c.r[4] = 1;
        xboxkrnl_00f3(&mut *c);
        assert_eq!(c.r[3] as u32, sync::STATUS_SEMAPHORE_LIMIT_EXCEEDED);
    }
}
