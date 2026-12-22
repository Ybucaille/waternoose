//! Copies in the upload ring of the streams that shaders index with a computed register and that cannot stay in
//! the geometry cache. Such a stream is read up to the end of its buffer (the bound of the index is not known),
//! and a game that streams its instance data gives every draw its own start in one buffer: copying each of those
//! overlapping ranges again cost more than the draws. One copy per buffer end is kept for the chunk being
//! recorded, and only the blocks whose guest bytes changed are written into it.

use crate::geom::FxMap;
use crate::swap::swap_copy;

/// Bytes compared and copied at a time.
const BLOCK: usize = 256;
/// Buffers ending in the same page share an entry (a stream is cut to whole strides).
const END_ALIGN: u32 = 4096;

struct Mirror {
    /// Guest address of the first byte of the copy, and the highest start served from it.
    lo: u32,
    last: u32,
    /// Offset of the copy in the ring.
    off: usize,
    /// The guest bytes as they were copied.
    shadow: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct Mirrors(FxMap<u32, Mirror>);

/// Writes into `dst` (swapped, 8 in 32) the blocks of `guest` that differ from `shadow`, blocks being counted from
/// `shadow`'s start so that the words line up; the first compared byte is `from`. With `patch` false nothing is
/// written and false is returned at the first difference. `written` adds up the bytes written.
fn update(shadow: &mut [u8], dst: &mut [u8], guest: &[u8], from: usize, patch: bool, written: &mut usize) -> bool {
    let end = from + guest.len();
    let mut a = from;
    while a < end {
        let b = ((a / BLOCK + 1) * BLOCK).min(end);
        let now = &guest[a - from..b - from];
        if shadow[a..b] != *now {
            if !patch {
                return false;
            }
            shadow[a..b].copy_from_slice(now);
            // The copy is made of the shadow, which the guest cannot change meanwhile.
            swap_copy(&mut dst[a..b], &shadow[a..b], 2);
            *written += b - a;
        }
        a = b;
    }
    true
}

impl Mirrors {
    /// Forgets every copy: the ring they were in is being refilled.
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// The ring offset of a copy of `guest`, the bytes at guest address `base`, if one can be brought up to date.
    ///
    /// Draws recorded earlier read the same copy when the GPU runs them, so it is only changed under the start of a
    /// later draw than any served so far: a game appends the data of a draw after those of the draws before it, and
    /// the console's GPU would read the memory as it is now. `ring` is the whole ring.
    pub(crate) fn reuse(&mut self, ring: &mut [u8], base: u32, guest: &[u8], written: &mut usize) -> Option<usize> {
        let m = self.0.get_mut(&(base + guest.len() as u32).next_multiple_of(END_ALIGN))?;
        let from = base.checked_sub(m.lo)? as usize;
        if !from.is_multiple_of(4) || from + guest.len() > m.shadow.len() || base < m.last {
            return None;
        }
        let dst = &mut ring[m.off..m.off + m.shadow.len()];
        if !update(&mut m.shadow, dst, guest, from, base > m.last, written) {
            return None;
        }
        m.last = base;
        Some(m.off + from)
    }

    /// Copies `guest` (at guest address `base`) into the ring at `off` and remembers the copy.
    pub(crate) fn insert(&mut self, ring: &mut [u8], off: usize, base: u32, guest: &[u8]) {
        let shadow = guest.to_vec();
        swap_copy(&mut ring[off..off + shadow.len()], &shadow, 2);
        self.0.insert((base + guest.len() as u32).next_multiple_of(END_ALIGN), Mirror { lo: base, last: base, off, shadow });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn swapped(b: &[u8]) -> Vec<u8> {
        let mut out = vec![0; b.len()];
        swap_copy(&mut out, b, 2);
        out
    }

    #[test]
    fn later_streams_of_a_buffer_share_its_copy() {
        let mut guest: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let mut ring = vec![0u8; 8192];
        let mut m = Mirrors::default();
        let mut written = 0;
        assert!(m.reuse(&mut ring, 0x1000, &guest, &mut written).is_none());
        m.insert(&mut ring, 16, 0x1000, &guest);
        assert_eq!(ring[16..16 + 4096], swapped(&guest)[..]);
        // The game appends and reads from further on: the new bytes are patched in.
        guest[700] ^= 0xFF;
        guest[3000] ^= 0xFF;
        assert_eq!(m.reuse(&mut ring, 0x1000 + 512, &guest[512..], &mut written), Some(16 + 512));
        assert_eq!(ring[16..16 + 4096], swapped(&guest)[..]);
        assert_eq!(written, 2 * BLOCK);
        // Same start again, unchanged.
        assert_eq!(m.reuse(&mut ring, 0x1000 + 512, &guest[512..], &mut written), Some(16 + 512));
        // Same start, rewritten: earlier draws keep the old copy.
        guest[600] ^= 0xFF;
        let before = ring.clone();
        assert!(m.reuse(&mut ring, 0x1000 + 512, &guest[512..], &mut written).is_none());
        // A start before one already served (the buffer wrapped) is copied anew too.
        assert!(m.reuse(&mut ring, 0x1000 + 256, &guest[256..], &mut written).is_none());
        assert_eq!(ring, before);
        // A cut to whole strides still finds the copy; a start off the word grid does not.
        assert!(m.reuse(&mut ring, 0x1000 + 1024, &guest[1024..4080], &mut written).is_some());
        assert!(m.reuse(&mut ring, 0x1000 + 1026, &guest[1026..], &mut written).is_none());
    }
}
