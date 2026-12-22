//! `Vd*`: the video driver surface. Direct3D's guest code that talks to the GPU is replaced natively
//! (`crates/gpu`), so the ring buffer is plain memory nobody reads; mode queries report 1280x720. The
//! 60 Hz vertical blank callback thread lives here.

use runtime::mem;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

static VBLANK_STARTED: AtomicBool = AtomicBool::new(false);
/// `D1MODE_VBLANK_STATUS` (register 0x1951): bit 0 set while a vertical blank is being signalled.
pub const VBLANK_STATUS_REGISTER: u32 = 0x7FC8_0000 + 25924;
/// Vertical blanks delivered to the guest.
pub static VBLANKS: AtomicU64 = AtomicU64::new(0);

pub fn report() -> String {
    format!("[video] {} vertical blanks", VBLANKS.load(Ordering::Relaxed))
}

/// Starts the 60 Hz vertical blank: sets the status bit and calls the graphics interrupt callback
/// registered with `VdSetGraphicsInterruptCallback` as `callback(0, context)` on a kernel thread.
/// D3D's handler advances its vsync counter (and would perform queued swaps).
pub fn start_vblank() {
    if VBLANK_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let blocks = runtime::thread::new_blocks(0x10000, 0);
    runtime::thread::spawn("gpu-vblank", blocks, |ctx| {
        let period = Duration::from_nanos(16_666_667);
        let mut next = std::time::Instant::now() + period;
        loop {
            let now = std::time::Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
            next += period;
            let st = gpu_state();
            if st.callback == 0 {
                continue;
            }
            mem::w32(VBLANK_STATUS_REGISTER, 1);
            VBLANKS.fetch_add(1, Ordering::Relaxed);
            runtime::rt::guest_call_args(ctx, st.callback, &[0, st.callback_context]);
            mem::w32(VBLANK_STATUS_REGISTER, 0);
        }
    })
    .expect("vblank thread");
}

/// What the guest's D3D told the driver.
#[derive(Debug, Default, Clone, Copy)]
pub struct GpuState {
    /// Physical address and log2 size of the primary ring buffer.
    pub ring_phys: u32,
    pub ring_log2: u32,
    /// Read-pointer writeback address (as given, a guest address) and log2 block size.
    pub writeback: u32,
    pub writeback_log2: u32,
    /// Graphics interrupt callback and its context.
    pub callback: u32,
    pub callback_context: u32,
}

static GPU: Mutex<GpuState> = Mutex::new(GpuState {
    ring_phys: 0,
    ring_log2: 0,
    writeback: 0,
    writeback_log2: 0,
    callback: 0,
    callback_context: 0,
});

pub fn gpu_state() -> GpuState {
    *GPU.lock().unwrap()
}

fn video_mode(out: u32) {
    mem::fill(out, 0, 48);
    mem::w32(out, 1280);
    mem::w32(out + 4, 720);
    mem::w32(out + 8, 0); // interlaced
    mem::w32(out + 12, 1); // widescreen
    mem::w32(out + 16, 1); // hi-def
    mem::w32(out + 20, 60.0f32.to_bits());
    mem::w32(out + 24, 1);
    mem::w32(out + 28, 0x4A);
    mem::w32(out + 32, 1);
}

/// X_DISPLAY_INFO, 0x58 bytes.
fn display_info(out: u32) {
    mem::fill(out, 0, 0x58);
    mem::w16(out, 1280);
    mem::w16(out + 2, 720);
    mem::w32(out + 0x08 + 0x08, 1280); // scaler source rect x2
    mem::w32(out + 0x08 + 0x0C, 720);
    mem::w32(out + 0x18, 1280);
    mem::w32(out + 0x1C, 720);
    mem::w32(out + 0x20, 1); // vertical filter type
    mem::w32(out + 0x30, 1); // horizontal filter type
    mem::w16(out + 0x40, 320);
    mem::w16(out + 0x42, 180);
    mem::w16(out + 0x44, 320);
    mem::w16(out + 0x46, 180);
    mem::w16(out + 0x48, 1280);
    mem::w16(out + 0x4A, 720);
    mem::w32(out + 0x4C, 60.0f32.to_bits());
    mem::w16(out + 0x56, 1280);
}

/// VdSwap: the caller reserved 64 dwords in the ring for the swap packets; they are filled with
/// type-2 NOPs because nothing processes the ring.
fn swap(ring_slot: u32) {
    for i in 0..64 {
        mem::w32(ring_slot + 4 * i, 0x8000_0000);
    }
}

crate::exports! { EXPORTS;
    0x01b1, xboxkrnl_01b1, "VdCallGraphicsNotificationRoutines", |c| c.ret(0);
    0x01b6, xboxkrnl_01b6, "VdEnableRingBufferRPtrWriteBack", |c| {
        let mut g = GPU.lock().unwrap();
        g.writeback = c.arg(3);
        g.writeback_log2 = c.arg(4);
    };
    0x01b9, xboxkrnl_01b9, "VdGetCurrentDisplayGamma", |c| {
        mem::w32(c.arg(3), 2); // BT.709
        mem::w32(c.arg(4), 2.222_222_3f32.to_bits());
    };
    0x01ba, xboxkrnl_01ba, "VdGetCurrentDisplayInformation", |c| display_info(c.arg(3));
    // Titles compare this with 0x10: below, they call VdInitializeEDRAM; from there on, their own D3D sets the
    // EDRAM up (VdRetrainEDRAM). 0x11 is the value Xenia reports.
    0x01bc, xboxkrnl_01bc, "VdGetGraphicsAsicID", |c| c.ret(0x11);
    0x01bd, xboxkrnl_01bd, "VdGetSystemCommandBuffer", |c| {
        mem::fill(c.arg(3), 0, 0x94);
        mem::w32(c.arg(3), 0xBEEF_0000);
        mem::w32(c.arg(4), 0xBEEF_0001);
    };
    0x01c3, xboxkrnl_01c3, "VdInitializeRingBuffer", |c| {
        let mut g = GPU.lock().unwrap();
        g.ring_phys = c.arg(3);
        g.ring_log2 = c.arg(4);
    };
    0x01c5, xboxkrnl_01c5, "VdInitializeScalerCommandBuffer", |c| {
        // As Xenia has it: six values of unknown meaning, then the destination (r9) and its size in words (r10).
        let (dest, count) = (c.arg(9), c.arg(10));
        for i in 0..count {
            mem::w32(dest + 4 * i, 0x8000_0000);
        }
        c.ret(count);
    };
    0x01c7, xboxkrnl_01c7, "VdPersistDisplay", |c| {
        // The out pointer receives a block the guest frees with MmFreePhysicalMemory(1, *ptr).
        if c.arg(4) != 0 {
            let p = crate::memory::allocate_physical(64, 4, 32);
            mem::w32(c.arg(4), p);
        }
        c.ret(1);
    };
    0x01c9, xboxkrnl_01c9, "VdQueryVideoFlags", |c| c.ret(3);
    0x01ca, xboxkrnl_01ca, "VdQueryVideoMode", |c| video_mode(c.arg(3));
    0x01d5, xboxkrnl_01d5, "VdSetGraphicsInterruptCallback", |c| {
        let mut g = GPU.lock().unwrap();
        g.callback = c.arg(3);
        g.callback_context = c.arg(4);
        drop(g);
        start_vblank();
        crate::pm4::start();
    };
    0x025b, xboxkrnl_025b, "VdSwap", |c| swap(c.arg(3));
}

crate::stubs! { STUBS;
    0x01b4, xboxkrnl_01b4, "VdEnableDisableClockGating", 0;
    0x01c2, xboxkrnl_01c2, "VdInitializeEngines", 1;
    0x01c6, xboxkrnl_01c6, "VdIsHSIOTrainingSucceeded", 1;
    0x01d3, xboxkrnl_01d3, "VdSetDisplayMode", 0;
    0x01d4, xboxkrnl_01d4, "VdSetDisplayModeOverride", 0;
    0x01d9, xboxkrnl_01d9, "VdSetSystemCommandBufferGpuIdentifierAddress", 0;
    0x01dc, xboxkrnl_01dc, "VdShutdownEngines", 0;
    0x01dd, xboxkrnl_01dd, "VdTurnDisplayOff", 0;
    0x0268, xboxkrnl_0268, "VdInitializeEDRAM", 0;
    0x0269, xboxkrnl_0269, "VdRetrainEDRAM", 0;
    0x026a, xboxkrnl_026a, "VdRetrainEDRAMWorker", 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use runtime::PPCContext;

    #[test]
    fn mode_and_ring_state() {
        mem::init().unwrap();
        let p = mem::sys_alloc(0x100, 16);
        let mut c = PPCContext::new();
        c.r[3] = p as u64;
        xboxkrnl_01ca(&mut *c);
        assert_eq!((mem::r32(p), mem::r32(p + 4)), (1280, 720));
        c.r[3] = 0x1000;
        c.r[4] = 17;
        xboxkrnl_01c3(&mut *c);
        assert_eq!((gpu_state().ring_phys, gpu_state().ring_log2), (0x1000, 17));
        c.r[3] = p as u64;
        xboxkrnl_025b(&mut *c);
        assert_eq!(mem::r32(p + 252), 0x8000_0000);
    }
}
