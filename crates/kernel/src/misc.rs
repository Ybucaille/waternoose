//! Configuration, runtime library, string formatting, files, audio and the stubs that succeed.

use crate::fmt::{self, Args};
use crate::sync::{STATUS_INVALID_PARAMETER, STATUS_SUCCESS};
use runtime::{mem, rt, thread, PPCContext};
use std::sync::Mutex;
use std::time::Duration;

const STATUS_INVALID_PARAMETER_3: u32 = 0xC000_00F1;
const STATUS_BUFFER_TOO_SMALL: u32 = 0xC000_0023;
const STATUS_NO_MEMORY: u32 = 0xC000_0017;

/// ExGetXConfigSetting(category, setting, buffer, size, required*): reads the console configuration store.
pub fn xconfig(category: u32, setting: u32, buffer: u32, size: u32, required: u32) -> u32 {
    let value = match crate::xconfig::with(|s| s.get((category & 0xffff) as u16, (setting & 0xffff) as u16).map(<[u8]>::to_vec)) {
        Ok(v) => v,
        Err(status) => return status,
    };
    let len = value.len() as u32;
    if buffer != 0 {
        if (size & 0xffff) < len {
            return STATUS_BUFFER_TOO_SMALL;
        }
        for (i, b) in value.iter().enumerate() {
            mem::w8(buffer + i as u32, *b);
        }
    } else if size & 0xffff != 0 {
        return STATUS_INVALID_PARAMETER_3;
    }
    if required != 0 {
        mem::w16(required, len as u16);
    }
    STATUS_SUCCESS
}

/// ExSetXConfigSetting(category, setting, buffer, size): stores (and persists) a setting.
pub fn xconfig_set(category: u32, setting: u32, buffer: u32, size: u32) -> u32 {
    let len = (size & 0xffff) as usize;
    if buffer == 0 && len != 0 {
        return STATUS_INVALID_PARAMETER_3;
    }
    let value: Vec<u8> = (0..len as u32).map(|i| mem::r8(buffer + i)).collect();
    crate::xconfig::with(|s| s.set((category & 0xffff) as u16, (setting & 0xffff) as u16, &value))
}

/// ExReadModifyWriteXConfigSettingUlong(category, setting, and mask, or mask, old value*).
pub fn xconfig_rmw(category: u32, setting: u32, and_mask: u32, or_mask: u32, old: u32) -> u32 {
    let was = crate::xconfig::with(|s| s.read_modify_write((category & 0xffff) as u16, (setting & 0xffff) as u16, and_mask, or_mask));
    if old != 0 {
        mem::w32(old, was);
    }
    STATUS_SUCCESS
}

fn compare_memory_ulong(src: u32, len: u32, pattern: u32) -> u32 {
    let mut n = 0;
    while n + 4 <= len && mem::r32(src + n) == pattern {
        n += 4;
    }
    n
}

fn fill_memory_ulong(dst: u32, len: u32, pattern: u32) {
    for i in 0..len / 4 {
        mem::w32(dst + 4 * i, pattern);
    }
}

fn nt_status_to_dos(status: u32) -> u32 {
    match status {
        0 => 0,
        0xC000_0005 => 998,
        0xC000_000D | 0xC000_00EF..=0xC000_00F1 => 87,
        0xC000_0017 => 8,
        0xC000_000F | 0xC000_0034 => 2,
        0xC000_0023 => 122,
        _ => 317,
    }
}

fn xe_crypt_random(buf: u32, len: u32) {
    let mut state = rt::timebase() ^ 0x9E37_79B9_7F4A_7C15;
    for i in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        mem::w8(buf + i, state as u8);
    }
}

fn log_dbgprint(c: &PPCContext) {
    let s = fmt::format(&mem::cstr(c.arg(3)), &mut Args::regs(c, 4));
    eprint!("[DbgPrint] {}", String::from_utf8_lossy(&s));
}

// ---- XAudio render driver clients: the client callback is called every 256 samples at 48 kHz

const AUDIO_CPU: u8 = 4;

static AUDIO_CLIENTS: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

fn audio_register(callback_ptr: u32, driver_out: u32) -> u32 {
    let (cb, arg) = (mem::r32(callback_ptr), mem::r32(callback_ptr + 4));
    // The driver calls `cb(&arg)`: the callback gets the address of the client's context word, not the word
    // itself. FC3's thunk f_836BF6E0 starts with `lwz r3, 0(r3)`; handed the bare context it ran on the
    // object's vtable (0x82180d18) and read its constants as pointers (0.4f = 0x3ecccccd).
    let slot = mem::sys_alloc(4, 4);
    mem::w32(slot, arg);
    let index = {
        let mut v = AUDIO_CLIENTS.lock().unwrap();
        v.push((cb, arg));
        v.len() as u32 - 1
    };
    mem::w32(driver_out, 0x4155_0000 | index);
    let b = thread::new_blocks(0x10000, cb);
    // The render driver runs on hardware thread 4 (second thread of core 2), where xam's XAudio engine keeps its
    // per-processor state (slots 11 and 12 of the engine object); a thread inheriting its creator's CPU would
    // find no slot there and dereference null.
    thread::set_cpu(b.kthread, AUDIO_CPU);
    thread::spawn("kernel-audio", b, move |ctx| {
        // The client builds the object its callback reads after this call returns: the driver waits for the
        // other threads to be at rest (the client's init is over) before its first request, 3 s at most.
        std::thread::sleep(Duration::from_millis(50));
        let max = std::env::var("WN_AUDIO_WAIT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(3000);
        crate::sync::wait_for_quiet(Duration::from_millis(50), Duration::from_millis(max));
        // Absolute deadlines (256 samples at 48 kHz = 16000/3 us): a relative sleep adds its overshoot and the
        // callback's own time to every period, so each client ran at 5.5-6.3 ms and the mixed stream starved.
        let start = std::time::Instant::now();
        let mut n: u64 = 0;
        loop {
        n += 1;
        let due = start + Duration::from_nanos(n * 16_000_000_000 / 3 / 1000);
        let now = std::time::Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        } else if now - due > Duration::from_millis(100) {
            // Stalled for good (suspended process): resynchronise instead of calling back in a burst.
            n += (now - due).as_micros() as u64 * 3 / 16_000;
        }
        let live = AUDIO_CLIENTS.lock().unwrap().get(index as usize).is_some_and(|c| c.0 != 0);
        if live {
            rt::guest_call_args(ctx, cb, &[slot]);
        }
        }
    })
    .expect("audio thread");
    STATUS_SUCCESS
}

/// Samples per channel of a render driver frame, and its channel count (5.1 on the console).
const FRAME_SAMPLES: usize = 256;
const FRAME_CHANNELS: usize = 6;

/// `XAudioSubmitRenderDriverFrame(driver, frame)`: `frame` points to 6 channels (planar: FL FR C LFE BL BR) of
/// 256 big-endian `f32` samples each; downmixed to stereo and handed to the host output.
fn audio_submit(driver: u32, frame: u32) {
    if frame == 0 {
        return;
    }
    let n = FRAME_SAMPLES * FRAME_CHANNELS;
    let src: Vec<f32> = (0..n as u32).map(|i| f32::from_bits(mem::r32(frame + i * 4))).collect();
    audio::out::submit_driver(driver, audio::out::downmix_51(&src));
}

fn audio_unregister(driver: u32) {
    if let Some(c) = AUDIO_CLIENTS.lock().unwrap().get_mut((driver & 0xffff) as usize) {
        c.0 = 0;
    }
}

crate::exports! { EXPORTS;
    0x0003, xboxkrnl_0003, "DbgPrint", |c| { log_dbgprint(c); c.ret(0) };
    0x0010, xboxkrnl_0010, "ExGetXConfigSetting", |c| { let r = xconfig(c.arg(3), c.arg(4), c.arg(5), c.arg(6), c.arg(7)); c.ret(r) };
    0x0018, xboxkrnl_0018, "ExSetXConfigSetting", |c| { let r = xconfig_set(c.arg(3), c.arg(4), c.arg(5), c.arg(6)); c.ret(r) };
    0x02bc, xboxkrnl_02bc, "ExReadModifyWriteXConfigSettingUlong", |c| { let r = xconfig_rmw(c.arg(3), c.arg(4), c.arg(5), c.arg(6), c.arg(7)); c.ret(r) };
    0x0052, xboxkrnl_0052, "KeBugCheck", |c| rt::fatal(&format!("KeBugCheck({:#x})", c.arg(3)));
    0x0053, xboxkrnl_0053, "KeBugCheckEx", |c| rt::fatal(&format!("KeBugCheckEx({:#x}, {:#x}, {:#x}, {:#x}, {:#x})", c.arg(3), c.arg(4), c.arg(5), c.arg(6), c.arg(7)));
    0x0083, xboxkrnl_0083, "KeQueryPerformanceFrequency", |c| c.r[3] = rt::TIMEBASE_HZ;
    0x011b, xboxkrnl_011b, "RtlCompareMemoryUlong", |c| { let r = compare_memory_ulong(c.arg(3), c.arg(4), c.arg(5)); c.ret(r) };
    0x0126, xboxkrnl_0126, "RtlFillMemoryUlong", |c| fill_memory_ulong(c.arg(3), c.arg(4), c.arg(5));
    0x012c, xboxkrnl_012c, "RtlInitAnsiString", |c| {
        let (s, src) = (c.arg(3), c.arg(4));
        let len = if src == 0 { 0 } else { mem::cstr(src).len() as u16 };
        mem::w16(s, len);
        mem::w16(s + 2, if src == 0 { 0 } else { len + 1 });
        mem::w32(s + 4, src);
    };
    0x0135, xboxkrnl_0135, "RtlNtStatusToDosError", |c| { let r = nt_status_to_dos(c.arg(3)); c.ret(r) };
    0x0136, xboxkrnl_0136, "RtlRaiseException", |c| {
        // EXCEPTION_RECORD: code, flags, chained record, address, parameter count, parameters.
        let rec = c.arg(3);
        let (code, n) = (mem::r32(rec), mem::r32(rec + 0x10));
        if code == 0x406D_1388 && n >= 3 {
            // The debugger's "name this thread" exception (parameters: 0x1000, name, thread id, flags): no debugger
            // is attached, so it is swallowed as on a console without one.
            eprintln!("[kernel] thread {:#x} named {:?}", mem::r32(rec + 0x1C), mem::cstr(mem::r32(rec + 0x18)));
            return;
        }
        let params: Vec<String> = (0..n.min(8)).map(|i| format!("{:#x}", mem::r32(rec + 0x14 + 4 * i))).collect();
        rt::fatal(&format!("RtlRaiseException({rec:#x}): code {code:#x} at {:#x} params [{}]: exceptions are not supported", mem::r32(rec + 0xC), params.join(" ")))
    };
    0x01a5, xboxkrnl_01a5, "__C_specific_handler", |_c| rt::fatal("__C_specific_handler: structured exceptions are not supported");
    0x013a, xboxkrnl_013a, "_snprintf", |c| {
        let s = fmt::format(&mem::cstr(c.arg(5)), &mut Args::regs(c, 6));
        let r = fmt::store(c.arg(3), c.arg(4), &s, true);
        c.ret(r as u32);
    };
    0x013b, xboxkrnl_013b, "sprintf", |c| {
        let s = fmt::format(&mem::cstr(c.arg(4)), &mut Args::regs(c, 5));
        let r = fmt::store(c.arg(3), u32::MAX, &s, false);
        c.ret(r as u32);
    };
    0x014d, xboxkrnl_014d, "_vsnprintf", |c| {
        let s = fmt::format(&mem::cstr(c.arg(5)), &mut Args::VaList { ptr: c.arg(6) });
        let r = fmt::store(c.arg(3), c.arg(4), &s, true);
        c.ret(r as u32);
    };
    0x018a, xboxkrnl_018a, "XeCryptRandom", |c| { xe_crypt_random(c.arg(3), c.arg(4)); c.ret(0) };
    0x00f1, xboxkrnl_00f1, "NtReadFileScatter", |c| c.ret(STATUS_INVALID_PARAMETER);
    0x00ff, xboxkrnl_00ff, "NtWriteFile", |c| c.ret(STATUS_INVALID_PARAMETER);
    0x01f3, xboxkrnl_01f3, "XAudioRegisterRenderDriverClient", |c| { let r = audio_register(c.arg(3), c.arg(4)); c.ret(r) };
    0x01f4, xboxkrnl_01f4, "XAudioUnregisterRenderDriverClient", |c| { audio_unregister(c.arg(3)); c.ret(0) };
    0x01f5, xboxkrnl_01f5, "XAudioSubmitRenderDriverFrame", |c| { audio_submit(c.arg(3), c.arg(4)); c.ret(0) };
    0x01f7, xboxkrnl_01f7, "XAudioGetVoiceCategoryVolumeChangeMask", |c| { if c.arg(4) != 0 { mem::w32(c.arg(4), 0) }; c.ret(0) };
    0x01f8, xboxkrnl_01f8, "XAudioGetVoiceCategoryVolume", |c| { if c.arg(4) != 0 { mem::w32(c.arg(4), 1.0f32.to_bits()) }; c.ret(0) };
    // Ducker getters return their value as a float in f1 (xam reads it there; an unset f1 made it duck everything).
    0x0350, xboxkrnl_0350, "XAudioGetDuckerLevel", |c| c.f[1] = 1.0;
    0x0351, xboxkrnl_0351, "XAudioGetDuckerThreshold", |c| c.f[1] = 1.0;
    0x0353, xboxkrnl_0353, "XAudioGetDuckerAttackTime", |c| c.f[1] = 1.0;
    0x0355, xboxkrnl_0355, "XAudioGetDuckerReleaseTime", |c| c.f[1] = 1.0;
    0x0357, xboxkrnl_0357, "XAudioGetDuckerHoldTime", |c| c.f[1] = 0.0;
    0x0224, xboxkrnl_0224, "XMACreateContext", |c| {
        match crate::xma::create_context() {
            Some(p) => { mem::w32(c.arg(3), p); c.ret(0) }
            None => c.ret(STATUS_NO_MEMORY),
        }
    };
    0x0226, xboxkrnl_0226, "XMAReleaseContext", |c| { crate::xma::release_context(c.arg(3)); c.ret(0) };
    0x01df, xboxkrnl_01df, "KiApcNormalRoutineNop", |c| c.ret(0);
}

crate::stubs! { STUBS;
    0x0015, xboxkrnl_0015, "ExRegisterTitleTerminateNotification", 0;
    0x0029, xboxkrnl_0029, "HalSendSMCMessage", 0;
    0x006b, xboxkrnl_006b, "KeLockL2", 0;
    0x006c, xboxkrnl_006c, "KeUnlockL2", 0;
    0x0099, xboxkrnl_0099, "KeSetBasePriorityThread", 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xconfig::{STATUS_INVALID_PARAMETER_1, STATUS_INVALID_PARAMETER_2};

    #[test]
    fn xconfig_video_flags() {
        mem::init().unwrap();
        let b = mem::sys_alloc(8, 8);
        let r = mem::sys_alloc(8, 8);
        assert_eq!(xconfig(3, 0xA, b, 4, r), 0);
        assert_eq!(mem::r32(b), 0x0004_0000);
        assert_eq!(mem::r16(r), 4);
        assert_eq!(xconfig(3, 0xA, b, 2, r), STATUS_BUFFER_TOO_SMALL);
        assert_eq!(xconfig(9, 1, b, 4, r), STATUS_INVALID_PARAMETER_1);
        assert_eq!(xconfig(3, 0x77, b, 4, r), STATUS_INVALID_PARAMETER_2);
        assert_eq!(xconfig(3, 0xE, b, 1, r), 0);
        assert_eq!(mem::r8(b), 103);
    }

    #[test]
    fn ulong_helpers_and_sprintf() {
        mem::init().unwrap();
        let p = mem::sys_alloc(32, 8);
        fill_memory_ulong(p, 16, 0xAABB_CCDD);
        assert_eq!(compare_memory_ulong(p, 16, 0xAABB_CCDD), 16);
        mem::w32(p + 8, 0);
        assert_eq!(compare_memory_ulong(p, 16, 0xAABB_CCDD), 8);
        let fmt_s = mem::sys_alloc(16, 8);
        mem::write_bytes(fmt_s, b"n=%d\0");
        let mut c = PPCContext::new();
        c.r[3] = p as u64;
        c.r[4] = fmt_s as u64;
        c.r[5] = 12;
        xboxkrnl_013b(&mut *c);
        assert_eq!(c.r[3], 4);
        assert_eq!(mem::cstr(p), "n=12");
        assert_eq!(nt_status_to_dos(0xC000_0005), 998);
    }
}
