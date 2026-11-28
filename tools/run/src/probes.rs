//! Probes on the main loop of the boot animation. Recompiled modules are built with default symbol
//! interposition, so these executable-side definitions of `f_<addr>` take over every call of the
//! function (the executable comes first in the lookup scope) and forward to the module's own body.

use runtime::PPCContext;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

pub static UPDATE_CALLS: AtomicU64 = AtomicU64::new(0);
pub static RENDER_CALLS: AtomicU64 = AtomicU64::new(0);
pub static LOOP_START_US: AtomicU64 = AtomicU64::new(0);
pub static LOOP_END_US: AtomicU64 = AtomicU64::new(0);
/// Sum of the `dt` arguments (f1, seconds) of Update.
pub static DT_SUM_NS: AtomicU64 = AtomicU64::new(0);
pub static MODULE: AtomicUsize = AtomicUsize::new(0);
static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn now_us() -> u64 {
    T0.get_or_init(Instant::now).elapsed().as_micros() as u64
}

fn real(name: &std::ffi::CStr, cache: &AtomicUsize) -> unsafe extern "C" fn(*mut PPCContext) {
    let mut p = cache.load(Ordering::Relaxed);
    if p == 0 {
        // SAFETY: handle returned by dlopen.
        p = unsafe { libc::dlsym(MODULE.load(Ordering::Relaxed) as *mut libc::c_void, name.as_ptr()) } as usize;
        assert!(p != 0, "probe target {name:?} not found");
        cache.store(p, Ordering::Relaxed);
    }
    // SAFETY: the symbol is a recompiled function with the PPCFunc ABI.
    unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(*mut PPCContext)>(p) }
}

/// `WN_FIXED_DT=1` (or `--fixed-dt`): Update's `dt` is forced to 1/60 s, so frame N is reproducible.
pub fn fixed_dt() -> bool {
    static F: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::env::var_os("WN_FIXED_DT").is_some_and(|v| v != "0"))
}

/// Main loop `0x9800FDB0`.
///
/// # Safety
/// Called by recompiled code with its live context.
#[no_mangle]
pub unsafe extern "C" fn f_9800FDB0(c: *mut PPCContext) {
    static P: AtomicUsize = AtomicUsize::new(0);
    LOOP_START_US.store(now_us(), Ordering::Relaxed);
    unsafe { real(c"f_9800FDB0", &P)(c) };
    LOOP_END_US.store(now_us(), Ordering::Relaxed);
}

/// `Update(dt)` `0x9800EA10`.
///
/// # Safety
/// Called by recompiled code with its live context.
#[no_mangle]
pub unsafe extern "C" fn f_9800EA10(c: *mut PPCContext) {
    static P: AtomicUsize = AtomicUsize::new(0);
    UPDATE_CALLS.fetch_add(1, Ordering::Relaxed);
    if fixed_dt() {
        // Deterministic mode: every Update advances the animation by exactly one 60 Hz frame.
        (*c).f[1] = f64::from(1.0f32 / 60.0);
    }
    DT_SUM_NS.fetch_add(((*c).f[1].max(0.0) * 1e9) as u64, Ordering::Relaxed);
    unsafe { real(c"f_9800EA10", &P)(c) };
}

/// `Render` `0x9800FB30`.
///
/// # Safety
/// Called by recompiled code with its live context.
#[no_mangle]
pub unsafe extern "C" fn f_9800FB30(c: *mut PPCContext) {
    static P: AtomicUsize = AtomicUsize::new(0);
    RENDER_CALLS.fetch_add(1, Ordering::Relaxed);
    unsafe { real(c"f_9800FB30", &P)(c) };
}

pub fn report() -> String {
    let (s, e) = (LOOP_START_US.load(Ordering::Relaxed), LOOP_END_US.load(Ordering::Relaxed));
    format!(
        "main loop: {} Update, {} Render; loop wall time {:.3} s; sum of Update dt {:.3} s",
        UPDATE_CALLS.load(Ordering::Relaxed),
        RENDER_CALLS.load(Ordering::Relaxed),
        if e >= s && e != 0 { (e - s) as f64 / 1e6 } else { (now_us().saturating_sub(s)) as f64 / 1e6 },
        DT_SUM_NS.load(Ordering::Relaxed) as f64 / 1e9
    )
}
