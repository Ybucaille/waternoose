//! A minimal PM4 command processor. Direct3D's inlined guest code writes packets into the primary ring
//! buffer and moves `CP_RB_WPTR`; on the console the GPU's command processor executes them. Drawing and
//! state stay with the native D3D (`crates/gpu`), but the packets with side effects the guest waits on are
//! executed here: `INTERRUPT` calls the graphics interrupt callback with source 1 (one call per CPU in
//! the mask), `EVENT_WRITE_SHD` / `MEM_WRITE` / `COND_WRITE` write fences into memory. Everything else
//! is decoded and skipped. Behaviour follows what Xenia documents for its CommandProcessor.

use crate::video::{gpu_state, GpuState};
use runtime::mem;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

pub const OP_NOP: u32 = 0x10;
pub const OP_ME_INIT: u32 = 0x48;
pub const OP_INDIRECT_BUFFER: u32 = 0x3F;
pub const OP_INDIRECT_BUFFER_PFD: u32 = 0x37;
pub const OP_INTERRUPT: u32 = 0x54;
pub const OP_EVENT_WRITE: u32 = 0x46;
pub const OP_EVENT_WRITE_SHD: u32 = 0x58;
pub const OP_EVENT_WRITE_EXT: u32 = 0x5A;
pub const OP_MEM_WRITE: u32 = 0x3D;
pub const OP_COND_WRITE: u32 = 0x45;
pub const OP_REG_RMW: u32 = 0x21;
pub const OP_WAIT_REG_MEM: u32 = 0x3C;

/// Indirect buffers nest at most this deep (a guard against a corrupt chain).
const MAX_DEPTH: u32 = 8;

/// Decoder state: what was seen, and the interrupts to deliver.
#[derive(Default)]
pub struct Pm4 {
    /// Type-3 opcode histogram.
    pub ops: BTreeMap<u32, u64>,
    /// Packets of type 0 / 1 / 2 seen.
    pub other: [u64; 3],
    /// CPU masks of the `INTERRUPT` packets executed since the last `take_interrupts`.
    pub interrupts: Vec<u32>,
    /// When set, an `INTERRUPT` calls it as soon as the packet executes (the command processor waits for
    /// the handler, which reads state the packets after it overwrite) instead of queueing the mask.
    pub on_interrupt: Option<Box<dyn FnMut(u32) + Send>>,
    /// Guest register writes by type-0 packets (register index -> last value).
    pub regs: BTreeMap<u32, u32>,
    /// Frame counter written by `EVENT_WRITE_SHD` when the initiator asks for it.
    pub counter: u32,
    /// The wait still due before the next effect the guest can see: the [`Gate`]'s wait and its sample.
    pub hold: Option<(Wait, u64)>,
    /// The kicks of the primary ring not yet executed.
    pub kicks: Kicks,
}

/// Holds back what the guest can see of the ring until work done elsewhere has caught up (the GPU thread of
/// `crates/gpu`, which this crate does not depend on; `run` installs it). `sample` is taken after `CP_RB_WPTR`
/// is read, so it covers every call made before that kick; `wait` waits at most the given time for that much to
/// be done and says whether it is.
#[derive(Clone, Copy)]
pub struct Gate {
    pub sample: fn() -> u64,
    pub wait: Wait,
}

pub type Wait = fn(u64, Duration) -> bool;

/// How long a gate wait sleeps between two looks at the write pointer.
const WATCH: Duration = Duration::from_micros(100);

/// Kicks noted apart at most; beyond that the last one absorbs the new ones.
const MAX_KICKS: usize = 64;

/// The write pointers seen and not yet executed, each with the gate's sample taken right after it was read, so
/// that the packets of one kick do not wait for work called after a later one.
#[derive(Default)]
pub struct Kicks {
    /// Guest address of `CP_RB_WPTR`; 0: nothing to watch.
    wptr_addr: u32,
    /// Ring size in dwords, minus one.
    mask: u32,
    /// Physical address of the ring.
    ring: u32,
    /// The last write pointer noted.
    last: u32,
    list: VecDeque<(u32, u64)>,
    gate: Option<Gate>,
}

impl Kicks {
    /// Sets the ring watched; the kicks noted for another one are forgotten. `rptr` is where execution stands.
    fn set_ring(&mut self, ring: u32, size: u32, rptr: u32) {
        if (ring, size - 1) != (self.ring, self.mask) {
            (self.ring, self.mask, self.last) = (ring, size - 1, rptr);
            self.list.clear();
        }
    }

    /// Notes the write pointer if it moved.
    fn note(&mut self) {
        if self.wptr_addr == 0 {
            return;
        }
        let wptr = mem::r32(self.wptr_addr) & self.mask;
        if wptr == self.last {
            return;
        }
        // The write pointer first, the sample after: see `Gate`.
        fence(Ordering::SeqCst);
        let sample = self.gate.map_or(0, |g| (g.sample)());
        pm4_log(format_args!("kick {:#x} -> {wptr:#x}", self.last));
        self.last = wptr;
        if self.list.len() >= MAX_KICKS {
            self.list.pop_back();
        }
        self.list.push_back((wptr, sample));
    }
}

static GATE: std::sync::OnceLock<Gate> = std::sync::OnceLock::new();

pub fn set_gate(gate: Gate) {
    let _ = GATE.set(gate);
}

/// `WN_PM4_LOG=file` (diagnosis): every fence write, `INTERRUPT` (with the scratch registers) and kick, with
/// the monotonic time in microseconds (the clock `WN_PROBE_LOG` uses).
fn pm4_log(line: std::fmt::Arguments) {
    static FILE: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let f = FILE.get_or_init(|| std::env::var_os("WN_PM4_LOG").map(|p| std::sync::Mutex::new(std::fs::File::create(p).expect("WN_PM4_LOG"))));
    if let Some(f) = f {
        use std::io::Write as _;
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: plain clock read into a local.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        let _ = writeln!(f.lock().unwrap(), "{}.{:06} cp {line}", ts.tv_sec, ts.tv_nsec / 1000);
    }
}

/// Guest address of a physical address (the 64 KiB view, as the rest of the kernel does).
fn view(phys: u32) -> u32 {
    mem::physical_to_view(mem::physical_address(phys), 0)
}

/// Stores a GPU dword at a packet address: bits 0-1 hold the endianness (2 = 8-in-32, the usual, which
/// is a plain guest store; 0 = none; 1 = 8-in-16; 3 = 16-in-32).
fn store(addr_word: u32, value: u32) {
    let v = match addr_word & 3 {
        0 => value.swap_bytes(),
        1 => ((value & 0x00FF_00FF) << 8) | ((value >> 8) & 0x00FF_00FF),
        3 => value.rotate_left(16),
        _ => value,
    };
    mem::w32(view(addr_word & !3), v);
}

/// Loads a GPU dword from a packet address, the inverse of [`store`].
fn load(addr_word: u32) -> u32 {
    let v = mem::r32(view(addr_word & !3));
    match addr_word & 3 {
        0 => v.swap_bytes(),
        1 => ((v & 0x00FF_00FF) << 8) | ((v >> 8) & 0x00FF_00FF),
        3 => v.rotate_left(16),
        _ => v,
    }
}

/// The compare functions of `WAIT_REG_MEM` and `COND_WRITE` (`wait_info` bits 0-2).
fn compare(function: u32, v: u32, r: u32) -> bool {
    match function & 7 {
        0 => false,
        1 => v < r,
        2 => v <= r,
        3 => v == r,
        4 => v != r,
        5 => v >= r,
        6 => v > r,
        _ => true,
    }
}

/// `CP_SCRATCH_REG0..7`, with the write-back mask and address registers.
const SCRATCH_REG0: u32 = 0x0578;
const SCRATCH_UMSK: u32 = 0x01DC;
const SCRATCH_ADDR: u32 = 0x01DD;

impl Pm4 {
    /// Waits for the gate, once per kick, before anything the guest can see; later kicks are noted meanwhile.
    fn settle(&mut self) {
        if let Some((wait, sample)) = self.hold.take() {
            self.kicks.note();
            while !wait(sample, WATCH) {
                self.kicks.note();
            }
        }
    }

    /// Executes the oldest kick not yet executed, from `rptr`, in the ring at guest address `base`; false if the
    /// guest has not moved the write pointer.
    fn next_kick(&mut self, base: u32, rptr: &mut u32) -> bool {
        self.kicks.note();
        let Some((wptr, sample)) = self.kicks.list.pop_front() else { return false };
        self.hold = self.kicks.gate.map(|g| (g.wait, sample));
        let mask = self.kicks.mask;
        // In one pass, wrapping: Direct3D lets a packet (an indirect buffer, say) straddle the end of the ring.
        self.run_ring(base, mask, *rptr, wptr.wrapping_sub(*rptr) & mask, 0);
        *rptr = wptr;
        true
    }

    /// Writes a GPU register. A scratch register whose bit is set in `SCRATCH_UMSK` is also written to
    /// memory at `SCRATCH_ADDR` + 4 * index (the command processor's scratch write-back): Direct3D's
    /// `InsertCallback` stores the callback and its context there, and the interrupt handler reads them.
    fn set_reg(&mut self, reg: u32, value: u32) {
        self.regs.insert(reg, value);
        if (SCRATCH_REG0..SCRATCH_REG0 + 8).contains(&reg) {
            let i = reg - SCRATCH_REG0;
            let umsk = self.regs.get(&SCRATCH_UMSK).copied().unwrap_or(0);
            if umsk >> i & 1 != 0 {
                let addr = self.regs.get(&SCRATCH_ADDR).copied().unwrap_or(0);
                self.settle();
                mem::w32(view(addr) + 4 * i, value);
            }
        }
    }

    pub fn take_interrupts(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.interrupts)
    }

    /// Executes `count` dwords starting at guest address `addr`. A packet that would run past the end is
    /// skipped.
    pub fn run(&mut self, addr: u32, count: u32, depth: u32) {
        self.run_ring(addr, u32::MAX, 0, count, depth);
    }

    /// Executes `count` dwords of a ring of dwords at `base` whose index wraps with `mask`, from index `start`:
    /// the command processor reads the primary ring modulo its size, so a packet may straddle its end.
    pub fn run_ring(&mut self, base: u32, mask: u32, start: u32, count: u32, depth: u32) {
        let at = |i: u32| base.wrapping_add(4 * (start.wrapping_add(i) & mask));
        let mut i = 0;
        while i < count {
            let h = mem::r32(at(i));
            let ty = h >> 30;
            let n = ((h >> 16) & 0x3FFF) + 1;
            match ty {
                0 => {
                    self.other[0] += 1;
                    let reg0 = h & 0x7FFF;
                    let one = h & 0x8000 != 0;
                    for k in 0..n.min(count - i - 1) {
                        let reg = if one { reg0 } else { reg0 + k };
                        self.set_reg(reg, mem::r32(at(i + 1 + k)));
                    }
                    i += 1 + n;
                }
                1 => {
                    self.other[1] += 1;
                    i += 3;
                }
                2 => {
                    self.other[2] += 1;
                    i += 1;
                }
                _ => {
                    let op = (h >> 8) & 0x7F;
                    *self.ops.entry(op).or_default() += 1;
                    if i + 1 + n > count {
                        break;
                    }
                    let d = i + 1;
                    self.type3(op, &|k: u32| mem::r32(at(d + k)), at(d), n, depth);
                    i += 1 + n;
                }
            }
        }
    }

    /// Executes a type-3 packet: `w(k)` is its data word `k`, `d` the address of the first (for the log).
    fn type3(&mut self, op: u32, w: &dyn Fn(u32) -> u32, d: u32, n: u32, depth: u32) {
        match op {
            OP_INDIRECT_BUFFER | OP_INDIRECT_BUFFER_PFD if n >= 2 && depth < MAX_DEPTH => {
                // Address (physical), size in dwords.
                self.run(view(w(0) & 0x1FFF_FFFF), w(1) & 0xF_FFFF, depth + 1);
            }
            OP_INTERRUPT if n >= 1 => {
                let sc: Vec<String> = (0..8).map(|i| format!("{:x}", self.regs.get(&(SCRATCH_REG0 + i)).copied().unwrap_or(0))).collect();
                pm4_log(format_args!("INTERRUPT {:#x} at {d:#x} scratch {}", w(0), sc.join(" ")));
                self.settle();
                match self.on_interrupt.as_mut() {
                Some(f) => f(w(0)),
                None => self.interrupts.push(w(0)),
                }
                // The handler may have taken a while.
                self.kicks.note();
            }
            OP_EVENT_WRITE_SHD if n >= 3 => {
                let value = if w(0) >> 31 != 0 { self.counter } else { w(2) };
                self.settle();
                pm4_log(format_args!("EVENT_WRITE_SHD {:#x} = {value:#x} at {d:#x}", w(1)));
                store(w(1), value);
            }
            OP_EVENT_WRITE_EXT if n >= 2 => {} // sample counts: nothing to report
            OP_MEM_WRITE if n >= 2 => {
                self.settle();
                let a = w(0);
                for k in 1..n {
                    // Consecutive dwords; the endianness bits only apply to the first address word.
                    store((a & !3).wrapping_add(4 * (k - 1)) | (a & 3), w(k));
                }
            }
            OP_COND_WRITE if n >= 6 => {
                // wait_info: bits 0-2 function, bit 4 poll memory (else register), bit 8 write memory.
                let (info, poll, reference, mask) = (w(0), w(1), w(2), w(3));
                let value = if info & 0x10 != 0 { mem::r32(view(poll & !3)) } else { self.regs.get(&poll).copied().unwrap_or(0) };
                if compare(info, value & mask, reference) {
                    if info & 0x100 != 0 {
                        self.settle();
                        store(w(4), w(5));
                    } else {
                        self.set_reg(w(4), w(5));
                    }
                }
            }
            OP_REG_RMW if n >= 3 => {
                let reg = w(0) & 0x1FFF;
                let and = if w(0) >> 31 != 0 { self.regs.get(&(w(1) & 0x1FFF)).copied().unwrap_or(0) } else { w(1) };
                let or = if w(0) >> 30 & 1 != 0 { self.regs.get(&(w(2) & 0x1FFF)).copied().unwrap_or(0) } else { w(2) };
                let old = self.regs.get(&reg).copied().unwrap_or(0);
                self.set_reg(reg, (old & and) | or);
            }
            OP_WAIT_REG_MEM if n >= 5 => {
                // wait_info: bits 0-2 function, bit 4 poll memory (else register). The command processor stalls
                // until the condition holds. Direct3D starts each command segment with a wait until the CPU
                // has retired it (Far Cry 3: its frame jobs, started by a ring callback at the end of the
                // previous segment, publish the oldest segment in flight at segment state + 0x220), so the
                // callbacks inside a segment never run while the command buffers they release are still being
                // recorded; it also waits on command buffer end markers and on its scratch handshake.
                // Registers: only those written by packets are modelled, a wait on any other passes.
                let (info, poll, reference, mask, wait) = (w(0), w(1), w(2), w(3), w(4));
                if info & 0x10 != 0 {
                    let start = std::time::Instant::now();
                    let mut warned = false;
                    while !compare(info, load(poll) & mask, reference) {
                        self.kicks.note();
                        // Spin briefly (the guest usually retires the segment within microseconds; a sleep
                        // costs 150 us or more), then back off so a long stall does not burn a core.
                        if wait >= 0x100 && start.elapsed() > Duration::from_micros(300) {
                            std::thread::sleep(Duration::from_micros(50));
                        } else {
                            std::thread::yield_now();
                        }
                        if !warned && start.elapsed() > Duration::from_secs(5) {
                            warned = true;
                            eprintln!("[pm4] WAIT_REG_MEM on {poll:#x} (value {:#x}, mask {mask:#x}, function {}, reference {reference:#x}) for 5 s", load(poll), info & 7);
                        }
                    }
                    pm4_log(format_args!("WAIT_REG_MEM {poll:#x} {}/{mask:#x} {reference:#x} waited {} us at {d:#x}", info & 7, start.elapsed().as_micros()));
                } else {
                    pm4_log(format_args!("WAIT_REG_MEM register {poll:#x} skipped at {d:#x}"));
                }
            }
            // NOP, ME_INIT, EVENT_WRITE, draws, state loads...: nothing to do here.
            _ => {}
        }
    }

    pub fn histogram(&self) -> String {
        let mut s = format!("type0 {} type1 {} type2 {}", self.other[0], self.other[1], self.other[2]);
        for (op, n) in &self.ops {
            s.push_str(&format!("; {op:#04x}:{n}"));
        }
        s
    }
}

/// Packets seen / interrupts delivered, for the report.
pub static PACKETS: AtomicU64 = AtomicU64::new(0);
pub static INTERRUPTS: AtomicU64 = AtomicU64::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
static RPTR: AtomicU32 = AtomicU32::new(0);

pub fn report() -> String {
    format!("\n[pm4] {} interrupts delivered", INTERRUPTS.load(Ordering::Relaxed))
}

/// Ring size in dwords: the log2 is in quadwords, as in `CP_RB_CNTL`.
fn ring_dwords(g: &GpuState) -> u32 {
    1u32 << (g.ring_log2.min(20) + 1)
}

/// Starts the command processor thread (once the ring exists): polls `CP_RB_WPTR`, executes new packets,
/// delivers `INTERRUPT`s as `callback(1, context)`, and copies the read pointer to the writeback address.
pub fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let trace = std::env::var_os("WN_PM4_TRACE").is_some();
    let blocks = runtime::thread::new_blocks(0x10000, 0);
    runtime::thread::spawn("gpu-cp", blocks, move |ctx| {
        let mut pm4 = Pm4::default();
        let ctx_ptr = ctx as *mut runtime::ctx::PPCContext as usize;
        pm4.on_interrupt = Some(Box::new(move |mask| {
            // SAFETY: the context belongs to this thread, which is the one executing the hook.
            let ctx = unsafe { &mut *(ctx_ptr as *mut runtime::ctx::PPCContext) };
            let g = gpu_state();
            if trace && INTERRUPTS.load(Ordering::Relaxed) < 6 {
                eprintln!("[pm4] INTERRUPT mask {mask:#x} callback {:#x} context {:#x}", g.callback, g.callback_context);
            }
            for cpu in 0..6 {
                if mask >> cpu & 1 != 0 && g.callback != 0 {
                    INTERRUPTS.fetch_add(1, Ordering::Relaxed);
                    // The handler clears the bit of the CPU it runs on (PCR byte 0x10C).
                    mem::w8(ctx.r[13] as u32 + runtime::thread::PCR_CURRENT_CPU, cpu as u8);
                    runtime::rt::guest_call_args(ctx, g.callback, &[1, g.callback_context]);
                }
            }
        }));
        let mut rptr = 0u32;
        let mut last_print = std::time::Instant::now();
        let mut idle_since = std::time::Instant::now();
        loop {
            // Poll hard for a while after the last work (the guest publishes a segment every few hundred
            // microseconds while a frame is recorded), then back off to a 200 us sleep.
            if idle_since.elapsed() < Duration::from_millis(2) {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_micros(200));
            }
            let g = gpu_state();
            if g.ring_log2 == 0 || g.ring_phys == 0 {
                continue;
            }
            // The 3-dword-aligned write pointer lives in the GPU register window (dwords).
            pm4.kicks.wptr_addr = 0x7FC8_0714;
            pm4.kicks.gate = GATE.get().copied();
            let size = ring_dwords(&g);
            if trace && last_print.elapsed() > Duration::from_secs(2) {
                last_print = std::time::Instant::now();
                let wptr = mem::r32(0x7FC8_0714);
                eprintln!("[pm4] wptr {wptr:#x} rptr {rptr:#x} ring {:#x}/2^{}: {}", g.ring_phys, g.ring_log2, pm4.histogram());
            }
            pm4.kicks.set_ring(g.ring_phys, size, rptr);
            if !pm4.next_kick(view(g.ring_phys), &mut rptr) {
                continue;
            }
            idle_since = std::time::Instant::now();
            pm4.take_interrupts();
            RPTR.store(rptr, Ordering::Relaxed);
            // The read pointer write-back Direct3D watches to tell that the GPU still makes progress.
            if g.writeback != 0 {
                pm4.settle();
                mem::w32(view(g.writeback), rptr);
            }
        }
    })
    .expect("gpu-cp thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(base: u32, words: &[u32]) {
        for (i, w) in words.iter().enumerate() {
            mem::w32(base + 4 * i as u32, *w);
        }
    }

    fn t3(op: u32, n: u32) -> u32 {
        0xC000_0000 | ((n - 1) << 16) | (op << 8)
    }

    #[test]
    fn decodes_and_executes() {
        mem::init().unwrap();
        let p = mem::sys_alloc(0x1000, 16);
        let fence = p + 0x800;
        let ib = p + 0x400;
        // Indirect buffer: a fence write.
        put(ib, &[t3(OP_MEM_WRITE, 2), (fence - 0) | 2, 0xDEAD_BEEF]);
        // Ring: type-2 nop, type-0 write of two registers, NOP, INTERRUPT, IB (phys == guest for sys_alloc is
        // not true, so the IB is exercised through `run` directly below).
        put(
            p,
            &[0x8000_0000, 0x0001_0100, 7, 9, t3(OP_NOP, 2), 0, 0, t3(OP_INTERRUPT, 1), 0b101],
        );
        let mut pm4 = Pm4::default();
        pm4.run(p, 9, 0);
        assert_eq!(pm4.other, [1, 0, 1]);
        assert_eq!(pm4.regs[&0x100], 7);
        assert_eq!(pm4.regs[&0x101], 9);
        assert_eq!(pm4.ops[&OP_NOP], 1);
        assert_eq!(pm4.take_interrupts(), vec![0b101]);
        assert!(pm4.take_interrupts().is_empty());
        assert_eq!(pm4.histogram(), "type0 1 type1 0 type2 1; 0x10:1; 0x54:1");
    }

    #[test]
    fn event_write_shd_and_cond_write() {
        mem::init().unwrap();
        let phys = mem::phys_alloc(0x1000, 0x1000).unwrap();
        let a = mem::physical_to_view(phys, 0);
        let mut pm4 = Pm4 { counter: 77, ..Default::default() };
        let ring = mem::sys_alloc(0x100, 16);
        put(ring, &[t3(OP_EVENT_WRITE_SHD, 3), 0x0000_0005, phys | 2, 0x1234, t3(OP_EVENT_WRITE_SHD, 3), 0x8000_0005, (phys + 4) | 2, 0]);
        pm4.run(ring, 8, 0);
        assert_eq!(mem::r32(a), 0x1234);
        assert_eq!(mem::r32(a + 4), 77);
        // COND_WRITE: poll memory (a) == 0x1234, write 5 to memory a+8.
        put(ring, &[t3(OP_COND_WRITE, 6), 0x113, phys, 0x1234, 0xFFFF_FFFF, (phys + 8) | 2, 5]);
        pm4.run(ring, 7, 0);
        assert_eq!(mem::r32(a + 8), 5);
        // Little-endian store (endianness 0) swaps bytes.
        put(ring, &[t3(OP_MEM_WRITE, 2), phys + 12, 0x1122_3344]);
        pm4.run(ring, 3, 0);
        assert_eq!(mem::r32(a + 12), 0x4433_2211);
    }

    #[test]
    fn ring_packet_straddling_the_end() {
        mem::init().unwrap();
        let ring = mem::sys_alloc(0x40, 16);
        // A 16-dword ring: an INTERRUPT header in the last dword, its data word in the first.
        put(ring + 4 * 15, &[t3(OP_INTERRUPT, 1)]);
        put(ring, &[5, t3(OP_INTERRUPT, 1), 6]);
        let mut pm4 = Pm4::default();
        pm4.run_ring(ring, 15, 15, 4, 0);
        assert_eq!(pm4.take_interrupts(), vec![5, 6]);
    }

    #[test]
    fn wait_reg_mem_on_memory() {
        mem::init().unwrap();
        let phys = mem::phys_alloc(0x1000, 0x1000).unwrap();
        let a = mem::physical_to_view(phys, 0);
        mem::w32(a, 7);
        let ring = mem::sys_alloc(0x100, 16);
        // Wait until (memory & 0xFF) >= 7, already true; then an INTERRUPT after it.
        put(ring, &[t3(OP_WAIT_REG_MEM, 5), 0x15, phys | 2, 7, 0xFF, 0x100, t3(OP_INTERRUPT, 1), 1]);
        let mut pm4 = Pm4::default();
        pm4.run(ring, 8, 0);
        assert_eq!(pm4.take_interrupts(), vec![1]);
    }

    #[test]
    fn the_gate_is_waited_once_before_the_first_visible_effect() {
        static WAITED: AtomicU64 = AtomicU64::new(0);
        mem::init().unwrap();
        let phys = mem::phys_alloc(0x1000, 0x1000).unwrap();
        let ring = mem::sys_alloc(0x100, 16);
        let mut pm4 = Pm4 { hold: Some((|s, _| { assert_eq!(WAITED.fetch_add(s, Ordering::SeqCst), 0); true }, 7)), ..Default::default() };
        put(ring, &[t3(OP_NOP, 1), 0]);
        pm4.run(ring, 2, 0);
        assert_eq!(WAITED.load(Ordering::SeqCst), 0);
        put(ring, &[t3(OP_MEM_WRITE, 2), phys | 2, 1, t3(OP_INTERRUPT, 1), 1]);
        pm4.run(ring, 5, 0);
        assert_eq!(WAITED.load(Ordering::SeqCst), 7);
    }

    #[test]
    fn kicks_noted_during_a_wait_keep_their_own_samples() {
        // The guest, played by the gate's wait: two more kicks while the first one is held, the second of them
        // wrapping around the ring.
        static ENQUEUED: AtomicU64 = AtomicU64::new(3);
        static WPTR: AtomicU32 = AtomicU32::new(0);
        static CALLS: AtomicU32 = AtomicU32::new(0);
        static SAMPLES: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
        fn kick(wptr: u32, enqueued: u64) {
            ENQUEUED.store(enqueued, Ordering::SeqCst);
            mem::w32(WPTR.load(Ordering::SeqCst), wptr);
        }
        fn wait(sample: u64, _: Duration) -> bool {
            match CALLS.fetch_add(1, Ordering::SeqCst) {
                0 => kick(14, 5),
                1 => kick(2, 8),
                _ => {
                    ENQUEUED.store(100, Ordering::SeqCst);
                    SAMPLES.lock().unwrap().push(sample);
                    return true;
                }
            }
            false
        }
        mem::init().unwrap();
        let ring = mem::sys_alloc(0x40, 16);
        let wptr = mem::sys_alloc(0x10, 16);
        WPTR.store(wptr, Ordering::SeqCst);
        // A 16-dword ring read from dword 10: INTERRUPTs at 10, 12 and, straddling the end, 14 to 1.
        put(ring + 4 * 10, &[t3(OP_INTERRUPT, 1), 1, t3(OP_INTERRUPT, 1), 2, t3(OP_NOP, 1), 0]);
        put(ring, &[t3(OP_INTERRUPT, 1), 3]);
        mem::w32(wptr, 12);
        let gate = Gate { sample: || ENQUEUED.load(Ordering::SeqCst), wait };
        let mut pm4 = Pm4 { kicks: Kicks { wptr_addr: wptr, gate: Some(gate), ..Default::default() }, ..Default::default() };
        let mut rptr = 10;
        pm4.kicks.set_ring(ring, 16, rptr);
        assert!(pm4.next_kick(ring, &mut rptr));
        assert_eq!((rptr, pm4.take_interrupts()), (12, vec![1]));
        assert!(pm4.next_kick(ring, &mut rptr));
        assert_eq!((rptr, pm4.take_interrupts()), (14, vec![2]));
        assert!(pm4.next_kick(ring, &mut rptr));
        assert_eq!((rptr, pm4.take_interrupts()), (2, vec![3]));
        assert!(!pm4.next_kick(ring, &mut rptr));
        assert_eq!(*SAMPLES.lock().unwrap(), [3, 5, 8]);
    }

    #[test]
    fn the_list_of_kicks_is_bounded_and_forgotten_with_its_ring() {
        mem::init().unwrap();
        let wptr = mem::sys_alloc(0x10, 16);
        let mut kicks = Kicks { wptr_addr: wptr, ..Default::default() };
        kicks.set_ring(0x1000, 256, 0);
        for i in 1..=MAX_KICKS as u32 + 3 {
            mem::w32(wptr, i);
            kicks.note();
            kicks.note();
        }
        assert_eq!(kicks.list.len(), MAX_KICKS);
        assert_eq!(kicks.list.back(), Some(&(MAX_KICKS as u32 + 3, 0)));
        kicks.set_ring(0x2000, 256, 0);
        assert!(kicks.list.is_empty());
    }

    #[test]
    fn indirect_buffer_is_followed() {
        mem::init().unwrap();
        let phys = mem::phys_alloc(0x1000, 0x1000).unwrap();
        let a = mem::physical_to_view(phys, 0);
        put(a + 0x100, &[t3(OP_INTERRUPT, 1), 1]);
        let ring = mem::sys_alloc(0x100, 16);
        put(ring, &[t3(OP_INDIRECT_BUFFER, 2), phys + 0x100, 2]);
        let mut pm4 = Pm4::default();
        pm4.run(ring, 3, 0);
        assert_eq!(pm4.take_interrupts(), vec![1]);
        assert_eq!(pm4.ops[&OP_INDIRECT_BUFFER], 1);
    }
}
