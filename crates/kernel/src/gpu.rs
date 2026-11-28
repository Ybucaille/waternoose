//! A minimal command-processor follower.
//!
//! No GPU is emulated: draws, state and shaders in the PM4 stream are ignored. But Direct3D in guest
//! form paces itself on the GPU: it waits for the ring read pointer (written back to memory) to free
//! ring space and for fence values that the GPU writes with `EVENT_WRITE_SHD` / `MEM_WRITE` packets.
//! This thread follows the primary ring from the read pointer to the write pointer D3D stores in the
//! GPU register window (plain memory, `CP_RB_WPTR` at `0x7FC80714`), executes only those memory writes
//! (also inside indirect buffers), skips everything else, and publishes the new read pointer.
//!
//! Fences: the packets D3D submits do carry real fence writes, which this follower executes, but
//! D3D (build 17559) also waits on fences that sit in command-buffer segments it never kicks into
//! the ring (the flush at the end of `Swap` finds nothing to submit, then waits for the next fence
//! number anyway), and a real GPU that has drained the ring is idle. The follower plays that idle
//! GPU: it publishes D3D's next fence number (`dev + 0x2B1C`) in the fence mailbox (`*(dev + 0x2B10)`)
//! and clears the in-flight submission counter that `BlockUntilIdle` spins on, see
//! [`complete_fences`]. `dev` is `VdGlobalDevice`. Both offsets were read from D3D's own code
//! (`0x98030058` BlockUntilFence, `0x980316E8` BlockUntilIdle).

use crate::video;
use runtime::mem;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// `CP_RB_WPTR` (register 0x1C5, byte offset 0x714 in the GPU register window; value in dwords).
pub const WPTR_REGISTER: u32 = 0x7FC8_0000 + 0x714;

const OP_EVENT_WRITE_SHD: u32 = 0x58;
const OP_MEM_WRITE: u32 = 0x3D;
const OP_INDIRECT_BUFFER: u32 = 0x3F;
const OP_INDIRECT_BUFFER_PFD: u32 = 0x37;

static STARTED: AtomicBool = AtomicBool::new(false);
static VBLANK_STARTED: AtomicBool = AtomicBool::new(false);
/// `D1MODE_VBLANK_STATUS` (register 0x1951): bit 0 set while a vertical blank is being signalled.
pub const VBLANK_STATUS_REGISTER: u32 = 0x7FC8_0000 + 25924;
/// Vertical blanks delivered to the guest.
pub static VBLANKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Type-3 opcodes seen and how many times, for the end-of-run summary.
static OPCODES: Mutex<BTreeMap<u32, u64>> = Mutex::new(BTreeMap::new());
static WRITES: Mutex<(u64, u64)> = Mutex::new((0, 0)); // memory writes executed, packets skipped

pub fn report() -> String {
    let w = *WRITES.lock().unwrap();
    let ops: Vec<String> = OPCODES.lock().unwrap().iter().map(|(o, n)| format!("{o:#x}x{n}")).collect();
    format!("[gpu] {} vertical blanks, {} fence mailbox updates; ring follower: {} fence/memory writes executed, {} other packets skipped; opcodes: {}", VBLANKS.load(Ordering::Relaxed), FENCES_COMPLETED.load(Ordering::Relaxed), w.0, w.1, ops.join(" "))
}

/// Starts the follower once the ring is known. Idempotent.
pub fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::Builder::new().name("gpu-cp".into()).spawn(follow).expect("gpu thread");
}

struct Ring {
    base: u32,
    dwords: u32,
}

impl Ring {
    fn dw(&self, i: u32) -> u32 {
        mem::r32(self.base + 4 * (i % self.dwords))
    }
}

/// Stores `value` at the physical address of a packet; the low two address bits select the GPU
/// byte swap (0 none, 1 8-in-16, 2 8-in-32, 3 16-in-32). Memory is read back by the guest as
/// big-endian words, so the stored word is the swapped value, byte-reversed (the GPU stores little-endian).
fn gpu_store(addr_with_endian: u32, value: u32) {
    if std::env::var_os("WN_GPUDEBUG").is_some() {
        eprintln!("[gpu] write addr={addr_with_endian:#x} value={value:#x}");
    }
    let swapped = match addr_with_endian & 3 {
        0 => value,
        1 => ((value & 0x00FF_00FF) << 8) | ((value >> 8) & 0x00FF_00FF),
        2 => value.swap_bytes(),
        _ => value.rotate_left(16),
    };
    mem::w32(mem::PHYS_VIEWS[0] + (addr_with_endian & !3 & 0x1FFF_FFFF), swapped.swap_bytes());
    WRITES.lock().unwrap().0 += 1;
}

/// Executes the packets in the `len` dwords starting at index `start` of `get`.
fn run(get: &dyn Fn(u32) -> u32, start: u32, len: u32, depth: u32) {
    let mut off = 0u32;
    while off < len {
        let i = start.wrapping_add(off);
        let h = get(i);
        let count = ((h >> 16) & 0x3fff) + 1;
        match h >> 30 {
            0 => off += 1 + count,
            1 => off += 3,
            2 => off += 1,
            _ => {
                let op = (h >> 8) & 0x7f;
                *OPCODES.lock().unwrap().entry(op).or_insert(0) += 1;
                if std::env::var_os("WN_GPUDEBUG").is_some() {
                    let body: Vec<String> = (1..=count.min(6)).map(|k| format!("{:08x}", get(i + k))).collect();
                    eprintln!("[gpu] {}pkt3 op={op:#x} count={count} {}", "  ".repeat(depth as usize), body.join(" "));
                }
                match op {
                    OP_EVENT_WRITE_SHD => {
                        let (init, addr, val) = (get(i + 1), get(i + 2), get(i + 3));
                        // Initiator bit 31 asks for the GPU counter; there is none, a changing value is enough.
                        let value = if init >> 31 != 0 { (runtime::rt::timebase() / 1000) as u32 } else { val };
                        gpu_store(addr, value);
                    }
                    OP_MEM_WRITE => {
                        for k in 1..count {
                            gpu_store(get(i + 1).wrapping_add(4 * (k - 1)), get(i + 1 + k));
                        }
                    }
                    OP_INDIRECT_BUFFER | OP_INDIRECT_BUFFER_PFD if depth < 4 => {
                        let (addr, size) = (get(i + 1) & 0x1FFF_FFFF, get(i + 2) & 0xF_FFFF);
                        let base = mem::PHYS_VIEWS[0] + addr;
                        if std::env::var_os("WN_GPUDEBUG").is_some() {
                            let w: Vec<String> = (0..8).map(|k| format!("{:08x}", mem::r32(base + 4 * k))).collect();
                            eprintln!("[gpu] IB {addr:#x} size {size:#x}: {}", w.join(" "));
                        }
                        run(&|k| mem::r32(base.wrapping_add(4u32.wrapping_mul(k))), 0, size, depth + 1);
                    }
                    _ => WRITES.lock().unwrap().1 += 1,
                }
                off += 1 + count;
            }
        }
    }
}

/// Device (`VdGlobalDevice`) offsets of D3D 17559 used to report every submitted fence as done.
const DEV_FENCE_MAILBOX: u32 = 0x2B10;
const DEV_NEXT_FENCE: u32 = 0x2B1C;
/// Command buffer write cursor and wrap generation: a fence also publishes `cursor | generation & 3`
/// in the mailbox's second word (how far the GPU has read), which D3D waits on for buffer space.
/// Count of submissions D3D considers in flight; it only ever increments them, and
/// BlockUntilIdle spins until it is zero (the GPU-hang recovery clears it the same way).
const DEV_PENDING_SUBMISSIONS: u32 = 0x2B90;

/// Plays an idle GPU for the waits D3D keeps in its own device structure (see the module docs).
pub fn complete_fences() {
    let Some(var) = crate::vars::address(crate::vars::VD_GLOBAL_DEVICE) else { return };
    let dev = mem::r32(var);
    if dev == 0 {
        return;
    }
    let mailbox = mem::r32(dev + DEV_FENCE_MAILBOX);
    if mailbox == 0 {
        return;
    }
    if mem::r32(dev + DEV_PENDING_SUBMISSIONS) != 0 {
        mem::w32(dev + DEV_PENDING_SUBMISSIONS, 0);
    }
    let last = mem::r32(dev + DEV_NEXT_FENCE);
    if (last.wrapping_sub(mem::r32(mailbox)) as i32) > 0 {
        mem::w32(mailbox, last);
        FENCES_COMPLETED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Fence mailbox updates made by [`complete_fences`].
pub static FENCES_COMPLETED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn follow() {
    let mut rptr = 0u32;
    let mut tick = 0u64;
    loop {
        tick += 1;
        if tick.is_multiple_of(10000) && std::env::var_os("WN_GPUDEBUG").is_some() {
            let regs: Vec<String> = (0..0x2000u32).filter_map(|i| { let v = mem::r32(0x7FC8_0000 + 4 * i); (v != 0).then(|| format!("{:#x}={v:#x}", 4 * i)) }).collect();
            let st = video::gpu_state();
            let base = mem::PHYS_VIEWS[0] + (st.ring_phys & 0x1FFF_FFFF);
            let ring: Vec<String> = (0..96).map(|i| format!("{:08x}", mem::r32(base + 4 * i))).collect();
            eprintln!("[gpu] rptr={rptr} regs: {} ring[0..96]: {}", regs.join(" "), ring.join(" "));
        }
        std::thread::sleep(Duration::from_micros(200));
        let st = video::gpu_state();
        if st.ring_phys == 0 {
            continue;
        }
        let ring = Ring { base: mem::PHYS_VIEWS[0] + (st.ring_phys & 0x1FFF_FFFF), dwords: 1 << (st.ring_log2 + 1) };
        let wptr = mem::r32(WPTR_REGISTER) % ring.dwords;
        if wptr != rptr {
            // Packets never straddle the end of the ring in a way we need to unwrap: walk with modulo.
            let get = |k: u32| ring.dw(k);
            run(&get, rptr, (wptr + ring.dwords - rptr) % ring.dwords, 0);
            rptr = wptr;
        }
        complete_fences();
        if st.writeback != 0 {
            mem::w32(mem::PHYS_VIEWS[0] + (st.writeback & 0x1FFF_FFFF), rptr);
        }
    }
}

/// Starts the 60 Hz vertical blank: sets the status bit and calls the graphics interrupt callback
/// registered with `VdSetGraphicsInterruptCallback` as `callback(0, context)` on a kernel thread.
/// D3D's handler advances its vsync counter and performs the queued swaps (scanout address writes).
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
            let st = video::gpu_state();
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
