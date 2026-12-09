//! `WN_XAMTRACE=1`: logs the calls a title makes into xam (first 40 per ordinal, arguments and result), then
//! forwards to xam's recompiled export. Each `xam_<ordinal>` below is a native import the thunks prefer, so an
//! ordinal gets a Rust implementation by replacing its line with a real body (`crate::xam_content`).

use runtime::{mem, PPCContext};
use std::sync::atomic::{AtomicU32, Ordering};

static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
static SEEN: [AtomicU32; 0x500] = [const { AtomicU32::new(0) }; 0x500];

extern "C" {
    fn dlsym(handle: *mut std::ffi::c_void, name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
}

/// Calls xam's own export `export_xam_<ordinal>`.
pub fn forward(ordinal: u32, c: *mut PPCContext) {
    let name = std::ffi::CString::new(format!("export_xam_{ordinal:04x}")).unwrap();
    // SAFETY: RTLD_DEFAULT (null) lookup of a symbol xam.so exports; it has the PPCFunc signature.
    let p = unsafe { dlsym(std::ptr::null_mut(), name.as_ptr()) };
    assert!(!p.is_null(), "{name:?} missing");
    // SAFETY: as above.
    let f: extern "C" fn(*mut PPCContext) = unsafe { std::mem::transmute(p) };
    f(c)
}

pub fn traced(ordinal: u32, c: *mut PPCContext) {
    let on = *TRACE.get_or_init(|| std::env::var_os("WN_XAMTRACE").is_some());
    if !on {
        return forward(ordinal, c);
    }
    let n = SEEN[ordinal as usize & 0x4ff].fetch_add(1, Ordering::Relaxed);
    // SAFETY: recompiled code passes its live context.
    let a = unsafe { &*c };
    let args = [a.r[3] as u32, a.r[4] as u32, a.r[5] as u32, a.r[6] as u32, a.r[7] as u32, a.r[8] as u32];
    forward(ordinal, c);
    if n < 40 || (n < 400 && crate::xam_content::selected()) {
        // SAFETY: as above.
        let a = unsafe { &*c };
        if matches!(ordinal, 0x20a | 0x20e | 0x219 | 0x21a | 0x1f4 | 0x1f7 | 0x1f8) && std::env::var_os("WN_XAMDUMP").is_some() {
            for (i, &p) in args.iter().enumerate().take(6).skip(1) {
                if (0x1000_0000..0x1400_0000).contains(&p) {
                    eprintln!("[xam {ordinal:#05x}]   r{} = {p:#x}: {:02x?}", i + 3, mem::read_bytes(p, 0x40));
                }
            }
        }
        eprintln!("[xam {:#05x} {}] ({:#x}, {:#x}, {:#x}, {:#x}, {:#x}, {:#x}) -> {:#x}", ordinal, std::thread::current().name().unwrap_or("?"), args[0], args[1], args[2], args[3], args[4], args[5], a.r[3] as u32);
    }
}

macro_rules! traced_imports {
    ($($ord:literal $sym:ident)*) => {
        $(
            #[no_mangle]
            pub extern "C" fn $sym(c: *mut PPCContext) { traced($ord, c) }
        )*
    };
}

traced_imports! {
    0x0001 xam_0001
    0x0002 xam_0002
    0x0003 xam_0003
    0x0004 xam_0004
    0x0005 xam_0005
    0x0006 xam_0006
    0x0007 xam_0007
    0x0008 xam_0008
    0x0009 xam_0009
    0x000a xam_000a
    0x000b xam_000b
    0x000c xam_000c
    0x000d xam_000d
    0x000e xam_000e
    0x000f xam_000f
    0x0010 xam_0010
    0x0012 xam_0012
    0x0014 xam_0014
    0x0015 xam_0015
    0x0016 xam_0016
    0x0018 xam_0018
    0x0019 xam_0019
    0x001a xam_001a
    0x001b xam_001b
    0x001c xam_001c
    0x001d xam_001d
    0x001e xam_001e
    0x0020 xam_0020
    0x0021 xam_0021
    0x0022 xam_0022
    0x0033 xam_0033
    0x0034 xam_0034
    0x0036 xam_0036
    0x0037 xam_0037
    0x0038 xam_0038
    0x0039 xam_0039
    0x003a xam_003a
    0x003f xam_003f
    0x0040 xam_0040
    0x0041 xam_0041
    0x0042 xam_0042
    0x0043 xam_0043
    0x0044 xam_0044
    0x0045 xam_0045
    0x0046 xam_0046
    0x0048 xam_0048
    0x0049 xam_0049
    0x004a xam_004a
    0x004b xam_004b
    0x0054 xam_0054
    0x0070 xam_0070
    0x00c9 xam_00c9
    0x00ca xam_00ca
    0x00cb xam_00cb
    0x00cc xam_00cc
    0x00cd xam_00cd
    0x00ce xam_00ce
    0x00cf xam_00cf
    0x00d1 xam_00d1
    0x00d2 xam_00d2
    0x00d3 xam_00d3
    0x00d4 xam_00d4
    0x00d5 xam_00d5
    0x00d7 xam_00d7
    0x00d8 xam_00d8
    0x00dc xam_00dc
    0x0135 xam_0135
    0x0136 xam_0136
    0x0190 xam_0190
    0x0191 xam_0191
    0x0192 xam_0192
    0x01a4 xam_01a4
    0x01a6 xam_01a6
    0x01a7 xam_01a7
    0x01a8 xam_01a8
    0x01a9 xam_01a9
    0x01af xam_01af
    0x01b1 xam_01b1
    0x01b3 xam_01b3
    0x01ea xam_01ea
    0x01ec xam_01ec
    0x01f4 xam_01f4
    0x01f7 xam_01f7
    0x01f8 xam_01f8
    0x01fc xam_01fc
    0x0208 xam_0208
    0x020a xam_020a
    0x020e xam_020e
    0x0210 xam_0210
    0x0212 xam_0212
    0x0213 xam_0213
    0x0217 xam_0217
    0x0218 xam_0218
    0x0219 xam_0219
    0x021a xam_021a
    0x0227 xam_0227
    0x024e xam_024e
    0x024f xam_024f
    0x025b xam_025b
    0x0260 xam_0260
    0x0261 xam_0261
    0x0266 xam_0266
    0x0268 xam_0268
    0x0280 xam_0280
    0x0282 xam_0282
    0x028a xam_028a
    0x028b xam_028b
    0x02bc xam_02bc
    0x02bf xam_02bf
    0x02c1 xam_02c1
    0x02c7 xam_02c7
    0x02ca xam_02ca
    0x02d5 xam_02d5
    0x02d9 xam_02d9
    0x02dc xam_02dc
    0x02e7 xam_02e7
    0x02ee xam_02ee
    0x02f5 xam_02f5
    0x030a xam_030a
    0x030c xam_030c
    0x030d xam_030d
    0x030e xam_030e
    0x030f xam_030f
    0x0316 xam_0316
    0x0317 xam_0317
    0x03cb xam_03cb
    0x03cc xam_03cc
    0x03cd xam_03cd
    0x03d1 xam_03d1
    0x0497 xam_0497
    0x04bc xam_04bc
    0x04bd xam_04bd
    0x04ee xam_04ee
}
