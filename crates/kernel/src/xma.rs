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
    let base = crate::memory::allocate_physical((CONTEXT_COUNT * 64) as u32, 0x4, 0x1000);
    assert!(base != 0, "no memory for the XMA context array");
    let slots = (0..CONTEXT_COUNT).map(|_| Slot { decoder: None, pending: Vec::new(), enabled: false, expected: 0 }).collect();
    *STATE.lock().unwrap() = Some(State { base, used: vec![false; CONTEXT_COUNT], slots });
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
    st.slots[i] = Slot { decoder: None, pending: Vec::new(), enabled: false, expected: 0 };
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
            st.slots[i] = Slot { decoder: None, pending: Vec::new(), enabled: false, expected: 0 };
        }
    }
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
                s.pending.clear();
                s.decoder = None;
                s.expected = 0;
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

    #[test]
    fn kicked_context_consumes_its_input_and_swaps_buffers() {
        mem::init().unwrap();
        init();
        // The array base register is published little-endian.
        let base = create_context().unwrap();
        assert_eq!(mem::r32(REG_ARRAY).swap_bytes(), mem::physical_address(base));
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
        // Kick bit 0 of the first kick register (little-endian register: byte-reversed store).
        mem::w32(REG_KICK, 1u32.swap_bytes());
        std::thread::sleep(Duration::from_millis(100));
        let after = Context::load(base);
        assert_eq!(after.in0_valid(), 0, "spent buffer must be invalidated");
    }
}
