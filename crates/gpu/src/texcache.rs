//! Textures without the work: a CPU-filled texture is read again only when its guest memory has been written
//! (`runtime::watch`), and what a sampler slot resolved to is remembered until an image changes.
//! `WN_NO_TEX_CACHE=1` turns both off (textures are then hashed as before).

use crate::geom::FxMap;
use ash::vk;
use runtime::watch;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Slots remembered before everything is forgotten.
const MAX_SLOTS: usize = 1 << 14;

/// The last upload of a CPU-filled texture.
pub(crate) struct CpuTex {
    /// Everything that decides the upload apart from the guest bytes.
    pub desc: [u32; 9],
    pub hash: u64,
    /// Changes at every upload: a slot remembered for an earlier one is stale.
    pub serial: u64,
    /// Generations of the guest granules as tracked before the bytes were read, empty when they are not tracked.
    pub granules: Vec<(u16, u32)>,
    /// Epoch the granules were last found unwritten at.
    pub epoch: u64,
    /// Frame the bytes were last hashed in.
    pub checked: u64,
    /// Last item queued at that hash: those up to it need no other (see `native::Stamp`). 0 when unknown.
    pub seen: u64,
}

impl CpuTex {
    /// True while the guest bytes are known to be those that were hashed.
    pub(crate) fn clean(&mut self) -> bool {
        if self.granules.is_empty() {
            return false;
        }
        let now = watch::epoch();
        if self.epoch != now {
            if !watch::unchanged(&self.granules) {
                return false;
            }
            self.epoch = now;
        }
        true
    }
}

/// The inputs of a sampler slot: the texture object bound, the words of its header and of the device's fetch
/// constant, and the dimension the shader samples.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SlotKey {
    pub obj: u32,
    pub header: [u32; 6],
    pub fetch: [u32; 6],
    pub dimension: u8,
}

#[derive(Clone, Copy)]
pub(crate) struct SlotMemo {
    /// [`TexCache::generation`] when this was found.
    pub generation: u64,
    /// The image sampled, and how.
    pub key: u32,
    pub view: vk::ImageView,
    pub sampler: vk::Sampler,
    pub word: u32,
    /// Another image the slot keeps in use: the depth resolve target whose stencil `key` holds.
    pub target: Option<u32>,
    /// The upload `key` must still hold, for a CPU-filled texture.
    pub serial: Option<u64>,
    /// Header of the resolve target sampled in place of the bound object: it is read too.
    pub alias: Option<(u32, [u32; 6])>,
}

#[derive(Default)]
pub(crate) struct TexCache {
    pub enabled: bool,
    pub cpu: FxMap<u32, CpuTex>,
    pub slots: FxMap<SlotKey, SlotMemo>,
    /// Bumped whenever an image is created or destroyed, or a Resolve changes what an address stands for.
    pub generation: u64,
    pub serial: u64,
}

impl TexCache {
    pub(crate) fn new() -> TexCache {
        TexCache { enabled: std::env::var_os("WN_NO_TEX_CACHE").is_none(), ..Default::default() }
    }

    pub(crate) fn changed(&mut self) {
        self.generation += 1;
    }

    /// What `key` resolved to, while nothing it depends on has changed (the alias header is checked by the caller).
    pub(crate) fn lookup(&mut self, key: &SlotKey) -> Option<SlotMemo> {
        let m = *self.slots.get(key)?;
        if m.generation != self.generation {
            return None;
        }
        if let Some(serial) = m.serial {
            let c = self.cpu.get_mut(&m.key)?;
            if c.serial != serial || !c.clean() {
                return None;
            }
        }
        Some(m)
    }

    pub(crate) fn remember(&mut self, key: SlotKey, memo: SlotMemo) {
        if self.slots.len() >= MAX_SLOTS {
            self.slots.clear();
        }
        self.slots.insert(key, memo);
    }
}

/// Slot hits and misses, textures found unwritten and hashed, since the last report (`WN_FPS_LOG`).
pub(crate) static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
pub(crate) const HIT: usize = 0;
pub(crate) const MISS: usize = 1;
pub(crate) const CLEAN: usize = 2;
pub(crate) const HASHED: usize = 3;

pub(crate) fn count(i: usize) {
    STATS[i].fetch_add(1, Relaxed);
}

pub(crate) fn take_stats() -> [u64; 4] {
    std::array::from_fn(|i| STATS[i].swap(0, Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use runtime::mem;

    fn memo(t: &TexCache, serial: Option<u64>) -> SlotMemo {
        SlotMemo { generation: t.generation, key: 7, view: vk::ImageView::null(), sampler: vk::Sampler::null(), word: 3, target: None, serial, alias: None }
    }

    #[test]
    fn a_slot_is_forgotten_when_its_memory_or_an_image_changes() {
        mem::init().unwrap();
        runtime::rt::install_fault_handler();
        let p = mem::phys_alloc(watch::GRANULE, watch::GRANULE).unwrap();
        let mut granules = Vec::new();
        let epoch = watch::epoch();
        assert!(watch::track(&watch::granules(p, 64).unwrap().collect::<Vec<_>>(), &mut granules));
        let mut t = TexCache::new();
        t.cpu.insert(7, CpuTex { desc: [0; 9], hash: 1, serial: 5, granules, epoch, checked: 0, seen: 0 });
        let key = SlotKey { obj: 1, header: [2; 6], fetch: [3; 6], dimension: 0 };
        t.remember(key, memo(&t, Some(5)));
        assert_eq!(t.lookup(&key).map(|m| m.word), Some(3));
        // Other words of the same object are another slot.
        assert!(t.lookup(&SlotKey { fetch: [4; 6], ..key }).is_none());
        // A later upload of the same image.
        t.remember(key, memo(&t, Some(4)));
        assert!(t.lookup(&key).is_none());
        // A Resolve, a new or an evicted image.
        t.remember(key, memo(&t, Some(5)));
        t.changed();
        assert!(t.lookup(&key).is_none());
        // A write to the texture's memory; a slot that does not depend on it stays.
        t.remember(key, memo(&t, Some(5)));
        mem::w32(mem::physical_to_view(p, 0) + 4, 1);
        assert!(t.lookup(&key).is_none());
        assert!(!t.cpu.get_mut(&7).unwrap().clean());
        t.remember(key, memo(&t, None));
        assert!(t.lookup(&key).is_some());
        mem::phys_free(p, watch::GRANULE);
    }
}
