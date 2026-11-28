//! The native entry points: what replaces the guest bodies of D3D's GPU-facing functions. All take
//! the live context of the guest call.

use crate::d3d17559 as t;
use crate::vk::Gpu;
use runtime::{mem, PPCContext};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

static GPU: Mutex<Option<Gpu>> = Mutex::new(None);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static FENCE_UPDATES: AtomicU64 = AtomicU64::new(0);
static WPTR_SEEN: AtomicU32 = AtomicU32::new(0);
static WPTR_REPORTED: AtomicBool = AtomicBool::new(false);

/// Wrap hook of `Direct3D_CreateDevice`: the guest built the device struct, create the native device.
pub fn create_device(_c: &mut PPCContext) {
    let mut g = GPU.lock().unwrap();
    if g.is_none() {
        match Gpu::new(crate::config()) {
            Ok(x) => *g = Some(x),
            Err(e) => {
                eprintln!("[gpu] cannot create the Vulkan device: {e}");
                std::process::exit(1);
            }
        }
    }
    WPTR_SEEN.store(mem::r32(t::CP_RB_WPTR), Ordering::Relaxed);
}

/// D3D's fence bookkeeping, as if the GPU had completed everything submitted so far: the next fence
/// number goes into the mailbox and the in-flight count is cleared.
pub fn complete_fences() {
    let dev = mem::r32(t::DEVICE_GLOBAL);
    if dev == 0 {
        return;
    }
    let mailbox = mem::r32(dev + t::DEV_FENCE_MAILBOX);
    if mailbox == 0 {
        return;
    }
    if mem::r32(dev + t::DEV_IN_FLIGHT) != 0 {
        mem::w32(dev + t::DEV_IN_FLIGHT, 0);
    }
    let next = mem::r32(dev + t::DEV_NEXT_FENCE);
    if (next.wrapping_sub(mem::r32(mailbox)) as i32) > 0 {
        mem::w32(mailbox, next);
        FENCE_UPDATES.fetch_add(1, Ordering::Relaxed);
    }
}

/// Native no-op that stands for a consumer not implemented yet (`Clear`, draws, `Resolve`, tiling).
pub fn noop(c: &mut PPCContext) {
    c.r[3] = 0;
    complete_fences();
}

/// `BlockUntilFence` / `BlockUntilIdle`: native work is complete when a native call returns.
pub fn wait(c: &mut PPCContext) {
    c.r[3] = 0;
    complete_fences();
}

/// `Device_SyncPresent`, `Device_FinishFrame`, `PersistDisplay`: nothing to present yet.
pub fn nothing(c: &mut PPCContext) {
    noop(c);
}

/// `Swap`: presents the frame.
pub fn swap(c: &mut PPCContext) {
    let wptr = mem::r32(t::CP_RB_WPTR);
    if wptr != WPTR_SEEN.swap(wptr, Ordering::Relaxed) && !WPTR_REPORTED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[gpu] guest code submitted PM4 (CP_RB_WPTR moved to {wptr:#x}) at frame {}",
            FRAMES.load(Ordering::Relaxed)
        );
    }
    let frame = FRAMES.fetch_add(1, Ordering::Relaxed);
    if let Some(g) = GPU.lock().unwrap().as_mut() {
        if let Err(e) = g.present(frame) {
            eprintln!("[gpu] present failed at frame {frame}: {e}");
        }
    }
    c.r[3] = 0;
    complete_fences();
}

pub fn report() -> String {
    format!(
        "[gpu] {} frames presented, {} fence mailbox updates",
        FRAMES.load(Ordering::Relaxed),
        FENCE_UPDATES.load(Ordering::Relaxed)
    )
}
