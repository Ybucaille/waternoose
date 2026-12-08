//! A range allocator over 32-bit guest addresses.

use std::collections::BTreeMap;

/// First-fit allocator over `[start, end)`; free ranges are kept coalesced.
pub struct RangeAlloc {
    free: BTreeMap<u32, u32>, // start -> size
}

impl RangeAlloc {
    pub fn new(start: u32, size: u32) -> RangeAlloc {
        let mut free = BTreeMap::new();
        free.insert(start, size);
        RangeAlloc { free }
    }

    /// Allocates `size` bytes aligned to `align` (a power of two).
    pub fn alloc(&mut self, size: u32, align: u32) -> Option<u32> {
        self.alloc_between(size, align, 0, u32::MAX)
    }

    /// As [`alloc`](Self::alloc), inside `[min, max]` (inclusive): the first fitting place.
    pub fn alloc_between(&mut self, size: u32, align: u32, min: u32, max: u32) -> Option<u32> {
        let (size, align) = (size.max(1), align.max(1));
        let hit = self.free.iter().find_map(|(&s, &len)| {
            let a = ((s.max(min) as u64 + align as u64 - 1) & !(align as u64 - 1)) as u32;
            let (pad, end) = (a.wrapping_sub(s), a as u64 + size as u64);
            (a >= s && (a as u64) < s as u64 + len as u64 && end <= s as u64 + len as u64 && end - 1 <= max as u64 && len >= pad)
                .then_some((s, len, a))
        })?;
        let (s, len, a) = hit;
        self.free.remove(&s);
        if a > s {
            self.free.insert(s, a - s);
        }
        let used_end = a + size;
        if s + len > used_end {
            self.free.insert(used_end, s + len - used_end);
        }
        Some(a)
    }

    /// Allocates exactly `[addr, addr + size)`; fails when any part is taken.
    pub fn alloc_at(&mut self, addr: u32, size: u32) -> bool {
        let Some((&s, &len)) = self.free.range(..=addr).next_back() else { return false };
        let end = addr as u64 + size as u64;
        if (s as u64 + len as u64) < end {
            return false;
        }
        self.free.remove(&s);
        if addr > s {
            self.free.insert(s, addr - s);
        }
        if (s as u64 + len as u64) > end {
            self.free.insert(end as u32, (s as u64 + len as u64 - end) as u32);
        }
        true
    }

    /// Returns a range to the pool, merging with its neighbours.
    pub fn free(&mut self, addr: u32, size: u32) {
        let mut start = addr;
        let mut len = size;
        if let Some((&s, &l)) = self.free.range(..addr).next_back() {
            if s + l == addr {
                self.free.remove(&s);
                start = s;
                len += l;
            }
        }
        if let Some(&l) = self.free.get(&(addr + size)) {
            self.free.remove(&(addr + size));
            len += l;
        }
        self.free.insert(start, len);
    }

    /// Total free bytes.
    pub fn free_bytes(&self) -> u64 {
        self.free.values().map(|&l| l as u64).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_inside_a_window() {
        let mut a = RangeAlloc::new(0x1000, 0x100000);
        assert_eq!(a.alloc_between(0x2000, 0x1000, 0x8000, 0xbfff), Some(0x8000));
        assert_eq!(a.alloc_between(0x2000, 0x1000, 0x8000, 0xbfff), Some(0xa000));
        assert_eq!(a.alloc_between(0x1000, 0x1000, 0x8000, 0xbfff), None);
        assert_eq!(a.alloc_between(0x1000, 0x1000, 0x20000, 0xffff_ffff), Some(0x20000));
    }

    #[test]
    fn alloc_align_free_merge() {
        let mut a = RangeAlloc::new(0x1000, 0x10000);
        let p = a.alloc(0x100, 0x1000).unwrap();
        assert_eq!(p, 0x1000);
        let q = a.alloc(0x10, 0x100).unwrap();
        assert_eq!(q, 0x1100);
        assert!(a.alloc_at(0x5000, 0x1000));
        assert!(!a.alloc_at(0x5800, 0x10));
        a.free(0x5000, 0x1000);
        a.free(q, 0x10);
        a.free(p, 0x100);
        assert_eq!(a.free_bytes(), 0x10000);
        assert_eq!(a.free.len(), 1);
    }

    #[test]
    fn exhaustion() {
        let mut a = RangeAlloc::new(0, 0x100);
        assert!(a.alloc(0x101, 1).is_none());
        assert!(a.alloc(0x100, 1).is_some());
        assert!(a.alloc(1, 1).is_none());
    }
}
