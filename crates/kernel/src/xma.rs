//! The console's XMA hardware decoder, as seen by xam and the titles (step 6.6). The guest keeps up to 320
//! 64-byte contexts in an array whose physical base it reads from the register at `0x7FEA1800`; it fills
//! a context (input buffers of 2 KiB XMA2 packets, loop data, output ring) and *kicks* it by writing a bit
//! to the registers at `0x1940 + 4 * (id / 32)` (lock: `0x1A40`, clear: `0x1A80`; little-endian registers).
//! A host thread polls those registers, decodes the packets of the enabled contexts with libavcodec's
//! `xma2` decoder and writes big-endian 16-bit PCM into each context's output ring.
//!
//! Diagnostic: `WN_XMA_WAV=<dir>` appends what `drain` writes to the rings of each context to
//! `<dir>/ctx<id>_<hz>_<channels>.raw` (signed 16-bit little-endian, interleaved; `ffmpeg -f s16le -ar <hz> -ac <n>`).
//!
//! Titles reach the contexts either by writing them and the registers themselves (xam's XAudio) or through the
//! `XMA*` kernel exports below (XDK titles). The exports act on the same context words, and on the decoder's
//! state directly under its lock, so they are complete when they return.
//!
//! The context layout follows what the open source Xenia emulator documents (reimplemented here).
//! Granularity is a packet: the input read offset advances by whole packets, and a loop restarts at the
//! packet holding the loop start (the sub-packet frame position is not honoured).

use runtime::mem;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

pub const CONTEXT_COUNT: usize = 320;
const REG_BASE: u32 = 0x7FEA_0000;
const REG_ARRAY: u32 = REG_BASE + 0x1800;
const REG_KICK: u32 = REG_BASE + 0x1940;
const REG_LOCK: u32 = REG_BASE + 0x1A40;
const REG_CLEAR: u32 = REG_BASE + 0x1A80;
const PACKET_BYTES: u32 = 2048;
const PACKET_BITS: u32 = PACKET_BYTES * 8;
const BLOCK: u32 = 256;

/// The 16 dwords of a hardware context, in host order (a big-endian dword read as a number).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Context(pub [u32; 16]);

fn get(w: u32, shift: u32, width: u32) -> u32 {
    (w >> shift) & ((1u32 << width) - 1)
}

fn put(w: &mut u32, shift: u32, width: u32, v: u32) {
    let m = ((1u32 << width) - 1) << shift;
    *w = (*w & !m) | ((v << shift) & m);
}

macro_rules! field {
    ($get:ident, $set:ident, $w:expr, $shift:expr, $width:expr) => {
        pub fn $get(&self) -> u32 { get(self.0[$w], $shift, $width) }
        pub fn $set(&mut self, v: u32) { put(&mut self.0[$w], $shift, $width, v) }
    };
}

impl Context {
    field!(in0_packets, set_in0_packets, 0, 0, 12);
    field!(loop_count, set_loop_count, 0, 12, 8);
    field!(in0_valid, set_in0_valid, 0, 20, 1);
    field!(in1_valid, set_in1_valid, 0, 21, 1);
    field!(out_blocks, set_out_blocks, 0, 22, 5);
    field!(out_write, set_out_write, 0, 27, 5);
    field!(in1_packets, set_in1_packets, 1, 0, 12);
    field!(loop_subframe_end, set_loop_subframe_end, 1, 14, 3);
    field!(loop_subframe_skip, set_loop_subframe_skip, 1, 17, 3);
    field!(subframe_decode_count, set_subframe_decode_count, 1, 20, 4);
    field!(sample_rate, set_sample_rate, 1, 27, 2);
    field!(is_stereo, set_is_stereo, 1, 29, 1);
    field!(out_valid, set_out_valid, 1, 31, 1);
    field!(in_read_offset, set_in_read_offset, 2, 0, 26);
    field!(loop_start, set_loop_start, 3, 0, 26);
    field!(loop_end, set_loop_end, 4, 0, 26);
    field!(current_buffer, set_current_buffer, 4, 31, 1);
    field!(out_read, set_out_read, 9, 0, 5);

    pub fn hz(&self) -> u32 {
        [24_000, 32_000, 44_100, 48_000][self.sample_rate() as usize]
    }

    /// Reads a context from guest memory.
    pub fn load(addr: u32) -> Context {
        let mut c = Context::default();
        for (i, w) in c.0.iter_mut().enumerate() {
            *w = mem::r32(addr + 4 * i as u32);
        }
        c
    }
}

/// Atomically updates dword `i` of the context at `addr` (the guest may write other fields meanwhile).
fn update(addr: u32, i: u32, f: impl Fn(&mut u32)) {
    // SAFETY: the context lies in mapped guest memory, 4-aligned; memory holds the dword big-endian.
    let a = unsafe { &*(mem::ptr(addr + 4 * i) as *const AtomicU32) };
    let mut cur = a.load(Ordering::Relaxed);
    loop {
        let mut v = u32::from_be(cur);
        f(&mut v);
        match a.compare_exchange_weak(cur, v.to_be(), Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return,
            Err(x) => cur = x,
        }
    }
}

struct Slot {
    decoder: Option<(audio::Xma2Decoder, u32, u32)>,
    /// Decoded big-endian PCM not yet in the output ring.
    pending: Vec<u8>,
    enabled: bool,
    /// Where the next packet is read from, to notice a guest seek.
    expected: u32,
}

impl Slot {
    fn new() -> Slot {
        Slot { decoder: None, pending: Vec::new(), enabled: false, expected: 0 }
    }

    /// Forgets the decoding state (the hardware's clear register); the context stays enabled or disabled.
    fn clear(&mut self) {
        self.pending.clear();
        self.decoder = None;
        self.expected = 0;
    }
}

struct State {
    base: u32,
    used: Vec<bool>,
    slots: Vec<Slot>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("WN_XMA_TRACE").is_some_and(|v| v != "0"))
}

/// Allocates the context array, publishes its base in the register file and starts the decoder thread.
pub fn init() {
    let mut g = STATE.lock().unwrap();
    if g.is_some() {
        return;
    }
    let base = crate::memory::allocate_physical((CONTEXT_COUNT * 64) as u32, 0x4, 0x1000);
    assert!(base != 0, "no memory for the XMA context array");
    let slots = (0..CONTEXT_COUNT).map(|_| Slot::new()).collect();
    *g = Some(State { base, used: vec![false; CONTEXT_COUNT], slots });
    // Registers are little-endian: the guest reads them with byte-reversed loads.
    mem::w32(REG_ARRAY, mem::physical_address(base).swap_bytes());
    let _ = std::thread::Builder::new().name("xma".into()).spawn(worker);
}

/// `XMACreateContext`: guest address of a free context, zeroed.
pub fn create_context() -> Option<u32> {
    let mut g = STATE.lock().unwrap();
    let st = g.as_mut()?;
    let i = st.used.iter().position(|u| !u)?;
    st.used[i] = true;
    st.slots[i] = Slot::new();
    let a = st.base + 64 * i as u32;
    for k in 0..16 {
        mem::w32(a + 4 * k, 0);
    }
    if trace() {
        eprintln!("[xma] create context {i} at {a:#x}");
    }
    Some(a)
}

/// `XMAReleaseContext`.
pub fn release_context(addr: u32) {
    let mut g = STATE.lock().unwrap();
    if let Some(st) = g.as_mut() {
        if addr >= st.base && ((addr - st.base) / 64) < CONTEXT_COUNT as u32 {
            let i = ((addr - st.base) / 64) as usize;
            st.used[i] = false;
            st.slots[i] = Slot::new();
        }
    }
}

/// Runs `f` on the decoder slot of the context at `addr`, under the decoder's lock: the decoder thread is not
/// touching any context meanwhile. `None` when `addr` is not a context of the array.
fn with_slot<R>(addr: u32, f: impl FnOnce(&mut Slot) -> R) -> Option<R> {
    let mut g = STATE.lock().unwrap();
    let st = g.as_mut()?;
    let i = addr.checked_sub(st.base)? / 64;
    st.slots.get_mut(i as usize).map(f)
}

/// Changes fields of dword `i` of the context at `addr` atomically. `f` must only touch fields of that dword.
fn modify(addr: u32, i: usize, f: impl Fn(&mut Context)) {
    update(addr, i as u32, |w| {
        let mut c = Context::default();
        c.0[i] = *w;
        f(&mut c);
        *w = c.0[i];
    });
}

/// Physical address the hardware is given for the guest pointer `p` (null stays null).
fn hardware_address(p: u32) -> u32 {
    if p == 0 { 0 } else { mem::physical_address(p) }
}

/// `XMAInitializeContext(context, XMA_CONTEXT_INIT *)`: rebuilds the context from the 56-byte structure. Both
/// input buffers and the output buffer stay invalid until the title says otherwise.
fn initialize(addr: u32, init: u32) {
    let word = |i: u32| mem::r32(init + 4 * i);
    let mut c = Context::default();
    c.0[5] = hardware_address(word(0));
    c.set_in0_packets(word(1));
    c.0[6] = hardware_address(word(2));
    c.set_in1_packets(word(3));
    c.set_in_read_offset(word(4));
    c.0[7] = hardware_address(word(5));
    c.set_out_blocks(word(6));
    // Word 7 is the hardware's work buffer, which libavcodec does not need.
    c.set_subframe_decode_count(word(8));
    // Word 9 is the channel count minus one.
    c.set_is_stereo(u32::from(word(9) >= 1));
    c.set_sample_rate(word(10));
    set_loop_fields(&mut c, init + 44);
    let store = || (0..16).for_each(|k| mem::w32(addr + 4 * k, c.0[k as usize]));
    if with_slot(addr, |s| {
        s.clear();
        store();
    })
    .is_none()
    {
        store();
    }
}

/// Copies an `XMA_LOOP_DATA` (start, end, then the count, subframe end and subframe skip bytes) into `c`.
fn set_loop_fields(c: &mut Context, data: u32) {
    c.set_loop_start(mem::r32(data));
    c.set_loop_end(mem::r32(data + 4));
    c.set_loop_count(u32::from(mem::r8(data + 8)));
    c.set_loop_subframe_end(u32::from(mem::r8(data + 9)));
    c.set_loop_subframe_skip(u32::from(mem::r8(data + 10)));
}

/// `XMASetLoopData`.
fn set_loop_data(addr: u32, data: u32) {
    let mut l = Context::default();
    set_loop_fields(&mut l, data);
    modify(addr, 0, |c| c.set_loop_count(l.loop_count()));
    modify(addr, 1, |c| {
        c.set_loop_subframe_end(l.loop_subframe_end());
        c.set_loop_subframe_skip(l.loop_subframe_skip());
    });
    modify(addr, 3, |c| c.set_loop_start(l.loop_start()));
    modify(addr, 4, |c| c.set_loop_end(l.loop_end()));
}

/// `XMASetInputBuffer0` / `XMASetInputBuffer1`: pointer and size in packets; the valid bit is set apart.
fn set_input_buffer(addr: u32, n: u32, ptr: u32, packets: u32) {
    update(addr, 5 + n, |w| *w = hardware_address(ptr));
    if n == 0 {
        modify(addr, 0, |c| c.set_in0_packets(packets));
    } else {
        modify(addr, 1, |c| c.set_in1_packets(packets));
    }
}

/// `XMAEnableContext` / `XMADisableContext`. Disabling is immediate, so the wait flag changes nothing.
fn set_enabled(addr: u32, enabled: bool) {
    with_slot(addr, |s| s.enabled = enabled);
}

crate::exports! { EXPORTS;
    0x0225, xboxkrnl_0225, "XMAInitializeContext", |c| { initialize(c.arg(3), c.arg(4)); c.ret(0) };
    0x0227, xboxkrnl_0227, "XMAEnableContext", |c| { set_enabled(c.arg(3), true); c.ret(0) };
    0x0228, xboxkrnl_0228, "XMADisableContext", |c| { set_enabled(c.arg(3), false); c.ret(0) };
    0x0229, xboxkrnl_0229, "XMAGetOutputBufferWriteOffset", |c| c.ret(Context::load(c.arg(3)).out_write());
    0x022a, xboxkrnl_022a, "XMASetOutputBufferReadOffset", |c| {
        let v = c.arg(4);
        modify(c.arg(3), 9, |x| x.set_out_read(v));
        c.ret(0)
    };
    0x022b, xboxkrnl_022b, "XMAGetOutputBufferReadOffset", |c| c.ret(Context::load(c.arg(3)).out_read());
    0x022c, xboxkrnl_022c, "XMASetOutputBufferValid", |c| { modify(c.arg(3), 1, |x| x.set_out_valid(1)); c.ret(0) };
    0x022d, xboxkrnl_022d, "XMAIsOutputBufferValid", |c| c.ret(Context::load(c.arg(3)).out_valid());
    0x022e, xboxkrnl_022e, "XMASetInputBuffer0Valid", |c| { modify(c.arg(3), 0, |x| x.set_in0_valid(1)); c.ret(0) };
    0x022f, xboxkrnl_022f, "XMAIsInputBuffer0Valid", |c| c.ret(Context::load(c.arg(3)).in0_valid());
    0x0230, xboxkrnl_0230, "XMASetInputBuffer1Valid", |c| { modify(c.arg(3), 0, |x| x.set_in1_valid(1)); c.ret(0) };
    0x0231, xboxkrnl_0231, "XMAIsInputBuffer1Valid", |c| c.ret(Context::load(c.arg(3)).in1_valid());
    0x0232, xboxkrnl_0232, "XMASetInputBuffer0", |c| { set_input_buffer(c.arg(3), 0, c.arg(4), c.arg(5)); c.ret(0) };
    0x0233, xboxkrnl_0233, "XMASetInputBuffer1", |c| { set_input_buffer(c.arg(3), 1, c.arg(4), c.arg(5)); c.ret(0) };
    // "In use" means the decoder is working on the context right now, which it only does under its lock. Waiting
    // for the input buffers to be consumed instead would never end on a disabled context.
    0x0235, xboxkrnl_0235, "XMABlockWhileInUse", |c| { with_slot(c.arg(3), |_| ()); c.ret(0) };
    0x0236, xboxkrnl_0236, "XMASetLoopData", |c| { set_loop_data(c.arg(3), c.arg(4)); c.ret(0) };
    0x0237, xboxkrnl_0237, "XMASetInputBufferReadOffset", |c| {
        let v = c.arg(4);
        modify(c.arg(3), 2, |x| x.set_in_read_offset(v));
        c.ret(0)
    };
}

fn take_bits(reg: u32, words: u32) -> Vec<u32> {
    let mut ids = Vec::new();
    for w in 0..words {
        // SAFETY: the register window is mapped plain memory; little-endian registers read natively.
        let a = unsafe { &*(mem::ptr(reg + 4 * w) as *const AtomicU32) };
        let mut v = a.swap(0, Ordering::AcqRel);
        while v != 0 {
            ids.push(w * 32 + v.trailing_zeros());
            v &= v - 1;
        }
    }
    ids
}

fn worker() {
    loop {
        std::thread::sleep(Duration::from_millis(2));
        let (kick, lock, clear) = (take_bits(REG_KICK, 10), take_bits(REG_LOCK, 10), take_bits(REG_CLEAR, 10));
        let mut g = STATE.lock().unwrap();
        let Some(st) = g.as_mut() else { continue };
        for id in clear {
            if let Some(s) = st.slots.get_mut(id as usize) {
                s.clear();
            }
        }
        for id in lock {
            if let Some(s) = st.slots.get_mut(id as usize) {
                s.enabled = false;
            }
        }
        for id in kick {
            if let Some(s) = st.slots.get_mut(id as usize) {
                s.enabled = true;
                if trace() {
                    let c = Context::load(st.base + 64 * id);
                    eprintln!(
                        "[xma] kick {id}: {} Hz {} in0 {}x2K@{:#x} valid {} in1 {}x2K valid {} out {}x256 @{:#x} loop {}x [{}..{}] off {}",
                        c.hz(), if c.is_stereo() == 1 { "stereo" } else { "mono" }, c.in0_packets(), c.0[5], c.in0_valid(), c.in1_packets(), c.in1_valid(),
                        c.out_blocks(), c.0[7], c.loop_count(), c.loop_start(), c.loop_end(), c.in_read_offset()
                    );
                }
            }
        }
        let base = st.base;
        for (id, s) in st.slots.iter_mut().enumerate() {
            if s.enabled {
                service(base + 64 * id as u32, s);
            }
        }
    }
}

/// Runs one context as far as its buffers allow.
fn service(addr: u32, s: &mut Slot) {
    for _ in 0..64 {
        let c = Context::load(addr);
        drain(addr, &c, s);
        if c.out_valid() == 0 {
            return;
        }
        if c.in0_valid() == 0 && c.in1_valid() == 0 {
            if s.pending.is_empty() {
                update(addr, 1, |w| put(w, 31, 1, 0));
            }
            return;
        }
        if s.pending.len() >= 4096 {
            return;
        }
        // Current input buffer (switch to the other one when the current is spent).
        let cur = c.current_buffer();
        let valid = if cur == 0 { c.in0_valid() } else { c.in1_valid() };
        if valid == 0 {
            swap_input(addr, cur);
            continue;
        }
        let (count, ptr) = if cur == 0 { (c.in0_packets(), c.0[5]) } else { (c.in1_packets(), c.0[6]) };
        let mut off = c.in_read_offset();
        if off != s.expected {
            if let Some(d) = s.decoder.as_mut() {
                d.0.flush();
            }
        }
        if c.loop_count() > 0 && c.loop_start() < c.loop_end() && off >= c.loop_end() {
            off = c.loop_start();
            if let Some(d) = s.decoder.as_mut() {
                d.0.flush();
            }
            if c.loop_count() < 255 {
                update(addr, 0, |w| put(w, 12, 8, get(*w, 12, 8).saturating_sub(1)));
            }
        }
        let idx = off / PACKET_BITS;
        if idx >= count {
            swap_input(addr, cur);
            s.expected = 0;
            continue;
        }
        let (stereo, hz) = (c.is_stereo(), c.hz());
        if s.decoder.as_ref().is_none_or(|d| d.1 != stereo || d.2 != hz) {
            s.decoder = audio::Xma2Decoder::new(stereo + 1, hz).map(|d| (d, stereo, hz));
            if s.decoder.is_none() {
                return;
            }
        }
        let pa = mem::physical_to_view(ptr, 0) + idx * PACKET_BYTES;
        // SAFETY: the guest's input buffer is physical memory of its own declared size.
        let packet = unsafe { std::slice::from_raw_parts(mem::ptr(pa).cast_const(), PACKET_BYTES as usize) };
        let pcm = s.decoder.as_mut().unwrap().0.decode_packet(packet);
        s.pending.extend(pcm.iter().flat_map(|v| v.to_be_bytes()));
        let next = (idx + 1) * PACKET_BITS;
        s.expected = next;
        update(addr, 2, |w| put(w, 0, 26, next));
    }
}

fn swap_input(addr: u32, cur: u32) {
    update(addr, 0, |w| put(w, 20 + cur, 1, 0));
    update(addr, 4, |w| put(w, 31, 1, cur ^ 1));
    update(addr, 2, |w| put(w, 0, 26, 0));
}

/// Moves pending PCM into the context's output ring, whole 256-byte blocks at a time.
fn drain(addr: u32, c: &Context, s: &mut Slot) {
    let blocks = c.out_blocks();
    if blocks == 0 || c.out_valid() == 0 {
        return;
    }
    let (mut w, r) = (c.out_write(), c.out_read());
    if trace() {
        static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        eprintln!("[xma] t={}ms drain r={r} w={w} pending={}", T0.get_or_init(std::time::Instant::now).elapsed().as_millis(), s.pending.len());
    }
    let ring = mem::physical_to_view(c.0[7], 0);
    let mut done = 0usize;
    while s.pending.len() - done >= BLOCK as usize && (w + 1) % blocks != r {
        let dst = mem::ptr(ring + w * BLOCK);
        // SAFETY: the ring is the guest's output buffer of `blocks * 256` bytes.
        unsafe { std::ptr::copy_nonoverlapping(s.pending[done..].as_ptr(), dst, BLOCK as usize) };
        dump(addr, c, &s.pending[done..done + BLOCK as usize]);
        done += BLOCK as usize;
        w = (w + 1) % blocks;
    }
    if done > 0 {
        s.pending.drain(..done);
        update(addr, 0, |x| put(x, 27, 5, w));
        if trace() {
            eprintln!("[xma] {addr:#x}: {} bytes to the ring, write offset {w}", done);
        }
    }
}

fn dump(addr: u32, c: &Context, be: &[u8]) {
    use std::io::Write;
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(dir) = DIR.get_or_init(|| std::env::var_os("WN_XMA_WAV").map(Into::into)) else { return };
    let le: Vec<u8> = be.chunks(2).flat_map(|p| [p[1], p[0]]).collect();
    let name = format!("ctx{addr:x}_{}_{}.raw", c.hz(), c.is_stereo() + 1);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(name)) {
        let _ = f.write_all(&le);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_packed_lsb_first() {
        let mut c = Context::default();
        c.set_in0_packets(0xABC);
        c.set_loop_count(255);
        c.set_in0_valid(1);
        c.set_out_blocks(31);
        c.set_out_write(5);
        assert_eq!(c.0[0], 0xABC | (255 << 12) | (1 << 20) | (31 << 22) | (5 << 27));
        assert_eq!((c.in0_packets(), c.loop_count(), c.in1_valid(), c.out_write()), (0xABC, 255, 0, 5));
        c.set_is_stereo(1);
        c.set_sample_rate(3);
        c.set_out_valid(1);
        assert_eq!(c.0[1], (1 << 29) | (3 << 27) | (1 << 31));
        assert_eq!(c.hz(), 48_000);
        c.set_in_read_offset(0x3FF_FFFF);
        c.set_in_read_offset(16384);
        assert_eq!(c.0[2], 16384);
        c.set_current_buffer(1);
        c.set_loop_end(7);
        assert_eq!(c.0[4], 0x8000_0007);
    }

    #[test]
    fn guest_dwords_are_big_endian_and_updates_are_atomic_fields() {
        mem::init().unwrap();
        let a = mem::sys_alloc(64, 64);
        for k in 0..16 {
            mem::w32(a + 4 * k, 0);
        }
        update(a, 0, |w| put(w, 20, 1, 1));
        update(a, 0, |w| put(w, 27, 5, 9));
        let c = Context::load(a);
        assert_eq!((c.in0_valid(), c.out_write()), (1, 9));
        assert_eq!(mem::r8(a), (c.0[0] >> 24) as u8);
    }

    fn call(f: extern "C" fn(*mut runtime::PPCContext), args: &[u32]) -> u32 {
        let mut c = runtime::PPCContext::new();
        for (i, &a) in args.iter().enumerate() {
            c.r[3 + i] = u64::from(a);
        }
        f(&mut *c);
        c.r[3] as u32
    }

    fn zeroed(bytes: u32) -> u32 {
        let a = mem::sys_alloc(bytes, 64);
        mem::fill(a, 0, bytes as usize);
        a
    }

    /// Checks that `f(context, args)` changes exactly the fields `expected` sets, on an all-zero and on an
    /// all-one context.
    fn changes(f: extern "C" fn(*mut runtime::PPCContext), args: &[u32], expected: impl Fn(&mut Context)) {
        for fill in [0u32, u32::MAX] {
            let a = zeroed(64);
            (0..16).for_each(|k| mem::w32(a + 4 * k, fill));
            let mut want = Context::load(a);
            expected(&mut want);
            let mut all = vec![a];
            all.extend_from_slice(args);
            assert_eq!(call(f, &all), 0);
            assert_eq!(Context::load(a), want, "fill {fill:#x}");
        }
    }

    fn loop_data() -> u32 {
        let l = zeroed(16);
        mem::w32(l, 0x1234);
        mem::w32(l + 4, 0x5678);
        mem::w8(l + 8, 9);
        mem::w8(l + 9, 5);
        mem::w8(l + 10, 3);
        l
    }

    fn expect_loop(c: &mut Context) {
        c.set_loop_start(0x1234);
        c.set_loop_end(0x5678);
        c.set_loop_count(9);
        c.set_loop_subframe_end(5);
        c.set_loop_subframe_skip(3);
    }

    #[test]
    fn exports_change_only_their_context_fields() {
        mem::init().unwrap();
        changes(xboxkrnl_022a, &[7], |c| c.set_out_read(7));
        changes(xboxkrnl_022c, &[], |c| c.set_out_valid(1));
        changes(xboxkrnl_022e, &[], |c| c.set_in0_valid(1));
        changes(xboxkrnl_0230, &[], |c| c.set_in1_valid(1));
        changes(xboxkrnl_0232, &[0x4000, 3], |c| {
            c.0[5] = 0x4000;
            c.set_in0_packets(3);
        });
        changes(xboxkrnl_0233, &[0x8000, 4], |c| {
            c.0[6] = 0x8000;
            c.set_in1_packets(4);
        });
        changes(xboxkrnl_0236, &[loop_data()], expect_loop);
        changes(xboxkrnl_0237, &[0x4020], |c| c.set_in_read_offset(0x4020));
        for f in [xboxkrnl_0227 as extern "C" fn(*mut runtime::PPCContext), xboxkrnl_0228, xboxkrnl_0235] {
            changes(f, &[], |_| ());
        }
    }

    #[test]
    fn export_getters_read_the_context() {
        mem::init().unwrap();
        let a = zeroed(64);
        let mut c = Context::default();
        c.set_out_write(11);
        c.set_out_read(12);
        c.set_out_valid(1);
        c.set_in1_valid(1);
        (0..16).for_each(|k| mem::w32(a + 4 * k, c.0[k as usize]));
        let got: Vec<u32> = [xboxkrnl_0229 as extern "C" fn(*mut runtime::PPCContext), xboxkrnl_022b, xboxkrnl_022d, xboxkrnl_022f, xboxkrnl_0231]
            .iter()
            .map(|&f| call(f, &[a]))
            .collect();
        assert_eq!(got, [11, 12, 1, 0, 1]);
    }

    #[test]
    fn initialize_builds_the_context_from_the_init_structure() {
        mem::init().unwrap();
        let init = zeroed(56);
        for (i, v) in [0x4000, 2, 0, 0, 32, 0x8000, 16, 0xC000, 6, 1, 3].into_iter().enumerate() {
            mem::w32(init + 4 * i as u32, v);
        }
        mem::write_bytes(init + 44, &[0, 0, 0x12, 0x34, 0, 0, 0x56, 0x78, 9, 5, 3]);
        let a = zeroed(64);
        (0..16).for_each(|k| mem::w32(a + 4 * k, u32::MAX));
        assert_eq!(call(xboxkrnl_0225, &[a, init]), 0);
        let mut want = Context::default();
        want.0[5] = 0x4000;
        want.0[7] = 0x8000;
        want.set_in0_packets(2);
        want.set_in_read_offset(32);
        want.set_out_blocks(16);
        want.set_subframe_decode_count(6);
        want.set_is_stereo(1);
        want.set_sample_rate(3);
        expect_loop(&mut want);
        assert_eq!(Context::load(a), want);
    }

    #[test]
    fn exports_drive_the_decoder_of_a_context() {
        mem::init().unwrap();
        init();
        let a = create_context().unwrap();
        let input = crate::memory::allocate_physical(0x1000, 0x4, 0x1000);
        let out = crate::memory::allocate_physical(0x1000, 0x4, 0x1000);
        let data = zeroed(56);
        for (i, v) in [input, 1, 0, 0, 32, out, 16, 0, 0, 1, 3].into_iter().enumerate() {
            mem::w32(data + 4 * i as u32, v);
        }
        call(xboxkrnl_0225, &[a, data]);
        assert_eq!(Context::load(a).0[5], mem::physical_address(input));
        call(xboxkrnl_022c, &[a]);
        call(xboxkrnl_022e, &[a]);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(call(xboxkrnl_022f, &[a]), 1, "not enabled yet");
        call(xboxkrnl_0227, &[a]);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(call(xboxkrnl_022f, &[a]), 0, "spent buffer must be invalidated");
        call(xboxkrnl_0228, &[a, 1]);
        call(xboxkrnl_0235, &[a]);
        call(xboxkrnl_022e, &[a]);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(call(xboxkrnl_022f, &[a]), 1, "disabled");
        release_context(a);
    }

    #[test]
    fn kicked_context_consumes_its_input_and_swaps_buffers() {
        mem::init().unwrap();
        init();
        // The array base register is published little-endian.
        let base = create_context().unwrap();
        // Other tests share the array, so this context is not necessarily the first one.
        let id = (mem::physical_address(base) - mem::r32(REG_ARRAY).swap_bytes()) / 64;
        assert!(id < 32);
        // Two garbage packets in buffer 0; the decoder may produce nothing, but the offsets must advance.
        let input = crate::memory::allocate_physical(0x1000, 0x4, 0x1000);
        let out = crate::memory::allocate_physical(0x1000, 0x4, 0x1000);
        let mut c = Context::default();
        c.set_in0_packets(2);
        c.set_in0_valid(1);
        c.set_out_blocks(16);
        c.set_out_valid(1);
        c.set_is_stereo(1);
        c.set_sample_rate(3);
        c.0[5] = mem::physical_address(input);
        c.0[7] = mem::physical_address(out);
        for (i, w) in c.0.iter().enumerate() {
            mem::w32(base + 4 * i as u32, *w);
        }
        // Kick the context's bit of the first kick register (little-endian register: byte-reversed store).
        mem::w32(REG_KICK, (1u32 << id).swap_bytes());
        std::thread::sleep(Duration::from_millis(100));
        let after = Context::load(base);
        assert_eq!(after.in0_valid(), 0, "spent buffer must be invalidated");
    }
}
