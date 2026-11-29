//! Kernel variables: real guest memory cells whose address fills the import slot.

use runtime::mem;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Offset in a KTHREAD of the millisecond counter D3D reads for its timeouts.
pub const KTHREAD_TICKS: u32 = 0x58;
pub const EX_THREAD_OBJECT_TYPE: u32 = 0x1b;
pub const KE_DEBUG_MONITOR_DATA: u32 = 0x59;
pub const KE_TIME_STAMP_BUNDLE: u32 = 0xad;
pub const XBOX_HARDWARE_INFO: u32 = 0x156;
pub const XBOX_KRNL_VERSION: u32 = 0x158;
pub const VD_GLOBAL_DEVICE: u32 = 0x1be;
pub const VD_GLOBAL_XAM_DEVICE: u32 = 0x1bf;
pub const VD_GPU_CLOCK_IN_MHZ: u32 = 0x1c0;
pub const VD_HSIO_CALIBRATION_LOCK: u32 = 0x1c1;
pub const KE_CERT_MONITOR_DATA: u32 = 0x266;

const EX_CONSOLE_GAME_REGION: u32 = 0xc;
const EX_EVENT_OBJECT_TYPE: u32 = 0xe;
const EX_MUTANT_OBJECT_TYPE: u32 = 0x12;
const IO_DEVICE_OBJECT_TYPE: u32 = 0x3a;
const IO_FILE_OBJECT_TYPE: u32 = 0x3e;
const XBOX_KRNL_BASE_VERSION: u32 = 0x157;
pub const XEX_EXECUTABLE_MODULE_HANDLE: u32 = 0x193;

const ALL: [(u32, &str, u32); 21] = [
    (0x1ae, "ExLoadedCommandLine", 0x200),
    (EX_CONSOLE_GAME_REGION, "ExConsoleGameRegion", 0x10),
    (EX_EVENT_OBJECT_TYPE, "ExEventObjectType", 0x40),
    (EX_MUTANT_OBJECT_TYPE, "ExMutantObjectType", 0x40),
    (IO_DEVICE_OBJECT_TYPE, "IoDeviceObjectType", 0x40),
    (IO_FILE_OBJECT_TYPE, "IoFileObjectType", 0x40),
    (XBOX_KRNL_BASE_VERSION, "XboxKrnlBaseVersion", 0x10),
    (XEX_EXECUTABLE_MODULE_HANDLE, "XexExecutableModuleHandle", 0x10),
    (0x2db, "UsbdBootEnumerationDoneEvent", 0x20),
    (0x2dc, "StfsDeviceErrorEvent", 0x20),
    (0x2f1, "UsbdDriverLoadRequiredEvent", 0x20),
    (EX_THREAD_OBJECT_TYPE, "ExThreadObjectType", 0x40),
    (KE_DEBUG_MONITOR_DATA, "KeDebugMonitorData", 0x10),
    (KE_TIME_STAMP_BUNDLE, "KeTimeStampBundle", 0x18),
    (XBOX_HARDWARE_INFO, "XboxHardwareInfo", 0x10),
    (XBOX_KRNL_VERSION, "XboxKrnlVersion", 0x10),
    (VD_GLOBAL_DEVICE, "VdGlobalDevice", 0x10),
    (VD_GLOBAL_XAM_DEVICE, "VdGlobalXamDevice", 0x10),
    (VD_GPU_CLOCK_IN_MHZ, "VdGpuClockInMHz", 0x10),
    (VD_HSIO_CALIBRATION_LOCK, "VdHSIOCalibrationLock", 0x20),
    (KE_CERT_MONITOR_DATA, "KeCertMonitorData", 0x10),
];

static ADDRS: OnceLock<HashMap<u32, u32>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

/// Guest address of the variable with this ordinal.
pub fn address(ordinal: u32) -> Option<u32> {
    ADDRS.get().and_then(|m| m.get(&ordinal).copied())
}

pub fn name(ordinal: u32) -> Option<&'static str> {
    ALL.iter().find(|v| v.0 == ordinal).map(|v| v.1)
}

/// The guest's clock starts here: xam waits for hardware (an optical drive) during the first 5 s of uptime, which a
/// console that has been on for a minute does not.
const BOOT_OFFSET_MS: u32 = 60_000;

/// Guest milliseconds since start (the `KeTimeStampBundle` tick count).
pub fn uptime_ms() -> u32 {
    (START.get_or_init(Instant::now).elapsed().as_millis() as u32).wrapping_add(BOOT_OFFSET_MS)
}

/// Allocates and initialises the variables; starts the 1 ms updater of `KeTimeStampBundle`.
pub fn init() {
    // xam reads the kernel's private data page (hardware flags at 0x8E03860A) by absolute address.
    mem::commit(0x8E03_8000, 0x4000);
    ADDRS.get_or_init(|| {
        START.get_or_init(Instant::now);
        let m: HashMap<u32, u32> = ALL.iter().map(|&(o, _, size)| (o, mem::sys_alloc(size, 16))).collect();
        mem::w32(m[&VD_GPU_CLOCK_IN_MHZ], 500);
        let hw = m[&XBOX_HARDWARE_INFO];
        mem::w32(hw, 0x20);
        mem::w8(hw + 4, 6);
        let v = m[&XBOX_KRNL_VERSION];
        mem::w16(v, 2);
        mem::w16(v + 2, 0xFFFF);
        mem::w16(v + 4, 0xFFFF);
        mem::w8(v + 6, 0x80);
        let bv = m[&XBOX_KRNL_BASE_VERSION];
        mem::w16(bv, 2);
        mem::w16(bv + 4, 17559);
        mem::w8(bv + 6, 0x80);
        mem::w32(m[&EX_CONSOLE_GAME_REGION], 0xFFFF_FFFF);
        // Kernel events: no USB bus, so the boot enumeration is over; the others are not signalled.
        crate::sync::init_header(m[&0x2db], crate::sync::T_NOTIFICATION_EVENT, 1);
        crate::sync::init_header(m[&0x2dc], crate::sync::T_NOTIFICATION_EVENT, 0);
        crate::sync::init_header(m[&0x2f1], crate::sync::T_NOTIFICATION_EVENT, 0);
        let ts = m[&KE_TIME_STAMP_BUNDLE];
        update_time(ts);
        std::thread::Builder::new()
            .name("kernel-clock".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(1));
                update_time(ts);
                // D3D measures its GPU-hang timeout (5000 units) with the word at KTHREAD + 0x58 of the
                // current thread; it counts milliseconds here.
                let ms = uptime_ms();
                for k in runtime::thread::kthreads() {
                    mem::w32(k + KTHREAD_TICKS, ms);
                }
            })
            .expect("clock thread");
        m
    });
}

/// `KeTimeStampBundle`: interrupt time (100 ns) at 0, system time (FILETIME) at 8, tick count (ms) at 0x10.
fn update_time(ts: u32) {
    let e = START.get().map(|s| s.elapsed()).unwrap_or_default();
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    mem::w64(ts, e.as_nanos() as u64 / 100 + u64::from(BOOT_OFFSET_MS) * 10_000);
    mem::w64(ts + 8, (unix.as_nanos() / 100) as u64 + 116_444_736_000_000_000);
    mem::w32(ts + 0x10, (e.as_millis() as u32).wrapping_add(BOOT_OFFSET_MS));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_initialised() {
        mem::init().unwrap();
        init();
        assert_eq!(mem::r32(address(VD_GPU_CLOCK_IN_MHZ).unwrap()), 500);
        assert_eq!(mem::r8(address(XBOX_HARDWARE_INFO).unwrap() + 4), 6);
        let ts = address(KE_TIME_STAMP_BUNDLE).unwrap();
        let t0 = mem::r32(ts + 0x10);
        std::thread::sleep(Duration::from_millis(30));
        assert!(mem::r32(ts + 0x10) > t0);
        assert_eq!(name(0x1be), Some("VdGlobalDevice"));
        assert!(address(0x1) .is_none());
    }
}
