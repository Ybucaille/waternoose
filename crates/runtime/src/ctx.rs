//! The guest CPU state, layout-compatible with `PPCContext` in `include/ppc.h`.

/// A 128-bit vector register.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct PPCVec(pub [u8; 16]);

/// One per guest thread, passed to every recompiled function.
#[repr(C, align(16))]
#[derive(Clone)]
pub struct PPCContext {
    pub r: [u64; 32],
    pub f: [f64; 32],
    pub v: [PPCVec; 128],
    pub cr: [u8; 32],
    pub ca: u8,
    pub ov: u8,
    pub so: u8,
    pub lr: u64,
    pub ctr: u64,
    pub fpscr: u32,
    pub vscr_sat: u8,
    pub vscr_nj: u8,
    pub res_addr: u32,
    pub res_val: u64,
    pub res_valid: u8,
    pub msr: u64,
}

/// Machine state value `mfmsr` reports: external interrupts enabled, 64-bit mode, user problem state.
pub const MSR_DEFAULT: u64 = 0x8000_0000_0000_9030;

impl PPCContext {
    pub fn new() -> Box<PPCContext> {
        // SAFETY: every field is plain data and all-zero is a valid state.
        let mut c: Box<PPCContext> = unsafe { Box::new(std::mem::zeroed()) };
        c.vscr_nj = 1;
        c.msr = MSR_DEFAULT;
        c
    }

    /// Argument register `n` (3..=10) as a 32-bit guest value.
    pub fn arg(&self, n: usize) -> u32 {
        self.r[n] as u32
    }

    pub fn ret(&mut self, v: u32) {
        self.r[3] = u64::from(v);
    }
}

/// A recompiled guest function.
pub type PPCFunc = unsafe extern "C" fn(*mut PPCContext);

/// `PPCFuncEntry` of `ppc.h`.
#[repr(C)]
pub struct PPCFuncEntry {
    pub addr: u32,
    pub func: Option<PPCFunc>,
}

/// `PPCImportSlot` of `ppc.h`.
#[repr(C)]
pub struct PPCImportSlot {
    pub slot: u32,
    pub thunk: u32,
    pub library: *const std::ffi::c_char,
    pub ordinal: u32,
}
