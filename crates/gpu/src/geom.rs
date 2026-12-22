//! Persistent cache of converted geometry: the indices and vertices of a draw, byte swapped and renumbered, stay
//! in a Vulkan buffer for as long as the guest bytes they come from do not change (`runtime::watch`), so that
//! static geometry is neither read nor uploaded again. `WN_NO_GEOM_CACHE=1` turns it off.
//!
//! A draw is admitted the second time it is seen with its memory unwritten. The buffer is filled in order and
//! emptied as a whole when it is full (after the GPU has finished with it).

use ash::vk;
use runtime::watch;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Size of the buffer, allocated like the upload ring.
pub(crate) const SIZE: usize = 256 << 20;
/// Free space under which the cache is emptied before the next draw.
const HEADROOM: usize = 4 << 20;
/// Draws remembered before everything is forgotten (data that moves at every frame leaves dead keys behind).
const MAX_KEYS: usize = 1 << 17;
/// Vertex streams of a draw the cache can hold.
pub(crate) const STREAMS: usize = 6;

/// The multiplicative hash of the Firefox and rustc tables: the keys are few small integers, looked up at every draw.
#[derive(Default)]
pub(crate) struct FxHasher(u64);

impl FxHasher {
    fn add(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        words.iter().for_each(|&w| self.add(u64::from_le_bytes(w)));
        rest.iter().for_each(|&b| self.add(u64::from(b)));
    }
    fn write_u32(&mut self, v: u32) {
        self.add(u64::from(v));
    }
    fn write_u64(&mut self, v: u64) {
        self.add(v);
    }
    fn write_usize(&mut self, v: usize) {
        self.add(v as u64);
    }
    fn finish(&self) -> u64 {
        // The table takes its bucket from the low bits, which a multiplication mixes the least.
        self.0.rotate_left(26)
    }
}

/// The tables looked up at every draw.
pub(crate) type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

/// Everything that decides the converted data, apart from the guest bytes themselves.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    /// Guest address of the first index, 0 for a draw without indices.
    pub ib: u32,
    pub count: u32,
    /// Base vertex of an indexed draw, first vertex of another.
    pub start: u32,
    pub prim: u32,
    /// The draw has computed fetches: its indices are not renumbered to the vertices they reach.
    pub raw_indices: bool,
    pub nstreams: u32,
    /// (stream, guest address, stride), in the order the shader's attributes reach them; unused entries are zero.
    pub streams: [(u32, u32, u32); STREAMS],
}

impl Key {
    pub(crate) fn streams(&self) -> &[(u32, u32, u32)] {
        &self.streams[..self.nstreams as usize]
    }
}

/// The converted data of a draw, as offsets into the buffer.
#[derive(Clone, Copy)]
pub(crate) struct Cached {
    pub vcount: u32,
    /// Guest number of the first vertex held.
    pub first_vertex: u32,
    pub vertex_offset: i32,
    /// (offset, count) of the 16-bit indices.
    pub indices: Option<(u32, u32)>,
    /// Offset of each stream of the key.
    pub streams: [u32; STREAMS],
}

struct Entry {
    /// Generations of the guest granules, and the epoch they were last checked at.
    granules: Vec<(u16, u32)>,
    epoch: u64,
    /// `None` the first time the draw is seen.
    data: Option<Cached>,
}

pub(crate) enum Lookup {
    Hit(Cached),
    /// Not cached: `admit` when its memory has not been written since the last time.
    Miss { admit: bool },
}

pub(crate) struct GeomCache {
    pub enabled: bool,
    pub buffer: vk::Buffer,
    _memory: vk::DeviceMemory,
    ptr: *mut u8,
    used: usize,
    entries: FxMap<Key, Entry>,
}

/// Hits, misses and draws that cannot be cached since the last report (`WN_FPS_LOG`).
pub(crate) static STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
pub(crate) const HIT: usize = 0;
pub(crate) const MISS: usize = 1;
pub(crate) const INELIGIBLE: usize = 2;
/// Bytes of the buffer in use.
pub(crate) static USED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn take_stats() -> [u64; 3] {
    std::array::from_fn(|i| STATS[i].swap(0, Relaxed))
}

pub(crate) fn count(i: usize) {
    STATS[i].fetch_add(1, Relaxed);
}

impl GeomCache {
    /// `ptr` maps the [`SIZE`] bytes of `buffer`.
    pub(crate) fn new(buffer: vk::Buffer, memory: vk::DeviceMemory, ptr: *mut u8) -> GeomCache {
        let enabled = std::env::var_os("WN_NO_GEOM_CACHE").is_none();
        GeomCache { enabled, buffer, _memory: memory, ptr, used: 0, entries: HashMap::default() }
    }

    pub(crate) fn lookup(&mut self, key: &Key) -> Lookup {
        let Some(e) = self.entries.get_mut(key) else { return Lookup::Miss { admit: false } };
        let now = watch::epoch();
        if e.epoch != now {
            if !watch::unchanged(&e.granules) {
                return Lookup::Miss { admit: false };
            }
            e.epoch = now;
        }
        match e.data {
            Some(d) => Lookup::Hit(d),
            None => Lookup::Miss { admit: true },
        }
    }

    /// Records what a miss saw: `granules` as tracked before the guest bytes were read, `data` if it was admitted.
    pub(crate) fn insert(&mut self, key: Key, granules: Vec<(u16, u32)>, epoch: u64, data: Option<Cached>) {
        self.entries.insert(key, Entry { granules, epoch, data });
    }

    pub(crate) fn fits(&self, bytes: usize) -> bool {
        self.used + bytes <= SIZE
    }

    pub(crate) fn alloc(&mut self, size: usize, align: usize) -> Option<usize> {
        let off = self.used.div_ceil(align) * align;
        if off + size > SIZE {
            return None;
        }
        self.used = off + size;
        USED.store(self.used as u64, Relaxed);
        Some(off)
    }

    pub(crate) fn slice(&mut self, off: usize, len: usize) -> &mut [u8] {
        assert!(off + len <= SIZE);
        // SAFETY: inside the mapped buffer; the range was handed out by `alloc` and is written once, before any
        // command reads it.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.add(off), len) }
    }

    pub(crate) fn full(&self) -> bool {
        !self.fits(HEADROOM) || self.entries.len() >= MAX_KEYS
    }

    /// Forgets everything. The GPU must have finished every command that reads the buffer.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.used = 0;
        USED.store(0, Relaxed);
    }
}

/// The granules of the vertices a draw reads: `count` from `first` in each stream, or those of `gather`
/// (ascending). `None` when a stream lies outside physical memory.
pub(crate) fn vertex_granules(key: &Key, first: u32, count: u32, gather: Option<&[u32]>, out: &mut Vec<u16>) -> Option<()> {
    for &(_, base, stride) in key.streams() {
        let base = runtime::mem::physical_address(base);
        match gather {
            None => out.extend(watch::granules(base.checked_add(first.checked_mul(stride)?)?, count.checked_mul(stride)?)?),
            Some(g) => {
                for &v in g {
                    let r = watch::granules(base.checked_add(v.checked_mul(stride)?)?, stride)?;
                    for x in r {
                        if out.last() != Some(&x) {
                            out.push(x);
                        }
                    }
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    Some(())
}
