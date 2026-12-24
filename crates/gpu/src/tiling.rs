//! Xenos texture memory layouts: the 32x32-block macro tiles of tiled 2D textures, and the plain linear
//! layouts. Everything is counted in blocks (texels, or 4x4 texel blocks for DXT) and returned as bytes,
//! so one code path serves every format. Tiled 3D textures use 32x16x4 macro tiles (formula of Xenia's
//! `texture_address.h`, `Tiled3D`).

/// Block geometry of a `TextureFormat` code: (block width, block height, bytes per block), `None` when unknown.
pub fn block_info(format: u32) -> Option<(u32, u32, u32)> {
    let bytes = crate::decode::texel_bytes(format)?;
    Some(if matches!(format, 18..=20) { (4, 4, bytes) } else { (1, 1, bytes) })
}

/// Byte offset of block (`x`, `y`) in a tiled 2D texture `aligned_w` blocks wide (a multiple of 32);
/// `log2_bpb` is log2 of the bytes per block. Each 32x32 macro tile is 1024 blocks; inside it, rows are
/// interleaved in groups of 8x2 blocks and the 64-byte rows are rotated by the position in the tile. The
/// layout is the one of the Xbox 360 `XGAddress2DTiledOffset` documentation, checked here as a bijection.
pub fn tiled_offset_2d(x: u32, y: u32, aligned_w: u32, log2_bpb: u32) -> usize {
    let l = log2_bpb;
    let macro_ = (((x >> 5) + (y >> 5) * (aligned_w >> 5)) << (l + 7)) as usize;
    let micro = (((x & 7) + ((y & 6) << 2)) << l) as usize;
    let off = macro_ + ((micro & !15) << 1) + (micro & 15) + (((y & 8) as usize) << (3 + l)) + (((y & 1) as usize) << 4);
    ((off & !511) << 3) + ((off & 448) << 2) + (off & 63) + (((y & 16) as usize) << 7) + (((((y & 8) >> 2) + (x >> 3)) & 3) as usize) * 64
}

/// Byte offset of block (`x`, `y`, `z`) in a tiled 3D texture `aligned_w` x `aligned_h` blocks per slice
/// (both multiples of 32); the depth is stored in groups of 4 slices. Macro tiles are 32x16x4 blocks.
pub fn tiled_offset_3d(x: u32, y: u32, z: u32, aligned_w: u32, aligned_h: u32, log2_bpb: u32) -> usize {
    let outer = (((z >> 2) * (aligned_h >> 4) + (y >> 4)) * (aligned_w >> 5) + (x >> 5)) as u64;
    let inner = (((z & 3) << 5) | (((y >> 1) & 3) << 3) | (x & 7)) as u64;
    let bytes = ((outer << 7) | inner) << log2_bpb;
    let bank = ((y >> 3) ^ (z >> 2)) & 1;
    let pipe = ((x >> 3) & 3) ^ (bank << 1);
    ((u64::from((y & 1) << 4 | pipe << 6 | bank << 11)) | (bytes & 15) | (((bytes >> 4) & 1) << 5) | (((bytes >> 5) & 7) << 8) | (bytes >> 8 << 12)) as usize
}

/// Bytes a tiled 3D texture of `wb` x `hb` x `d` blocks occupies (sizes rounded up to 32, 32 and 4).
pub fn tiled_size_3d(wb: u32, hb: u32, d: u32, bpb: u32) -> usize {
    tiled_size(wb, hb, bpb) * d.next_multiple_of(4) as usize
}

/// Copies a tiled 3D texture to a packed buffer (`wb` x `hb` x `d` blocks of `bpb` bytes).
pub fn untile_3d(src: &[u8], dst: &mut [u8], (wb, hb, d): (u32, u32, u32), bpb: u32) {
    let (aw, ah) = (wb.next_multiple_of(32), hb.next_multiple_of(32));
    let l = bpb.trailing_zeros();
    let b = bpb as usize;
    for z in 0..d {
        for y in 0..hb {
            for x in 0..wb {
                let s = tiled_offset_3d(x, y, z, aw, ah, l);
                let o = ((z as usize * hb as usize + y as usize) * wb as usize + x as usize) * b;
                if let Some(from) = src.get(s..s + b) {
                    dst[o..o + b].copy_from_slice(from);
                }
            }
        }
    }
}

/// Bytes a tiled 2D texture of `wb` x `hb` blocks occupies in memory (both sizes rounded up to 32).
pub fn tiled_size(wb: u32, hb: u32, bpb: u32) -> usize {
    (wb.next_multiple_of(32) as usize) * (hb.next_multiple_of(32) as usize) * bpb as usize
}

/// Offset in blocks of the base level inside its tile when the texture is so small (shortest side of 16
/// texels or less) that the whole mip chain is packed into one tile: the chain is laid out along the long
/// side, with the base level 16 texels in. Measured on Far Cry 3's 16x256, 128x4 and 32x256 BC3 gradients
/// (the first two sit at block (4, 0) and (0, 4), the last one, wider than 16, at (0, 0)).
pub fn packed_base_offset(width: u32, height: u32, bw: u32, bh: u32) -> (u32, u32) {
    if width.min(height) > 16 {
        (0, 0)
    } else if width > height {
        (0, 16 / bh)
    } else {
        (16 / bw, 0)
    }
}

/// Copies a tiled 2D texture to a packed row-major buffer (`wb` x `hb` blocks of `bpb` bytes), the base
/// level starting at block `origin` of the tiled area.
pub fn untile_2d(src: &[u8], dst: &mut [u8], wb: u32, hb: u32, bpb: u32, origin: (u32, u32)) {
    untile_2d_in(src, dst, wb, hb, bpb, origin, (wb + origin.0).next_multiple_of(32));
}

/// Like [`untile_2d`] for an area `aligned_w` blocks wide (a multiple of 32), shared with other levels.
pub fn untile_2d_in(src: &[u8], dst: &mut [u8], wb: u32, hb: u32, bpb: u32, origin: (u32, u32), aligned_w: u32) {
    // One instance per block size: the copies are then plain moves, not calls with a length.
    match bpb {
        1 => untile::<1>(src, dst, wb, hb, origin, aligned_w),
        2 => untile::<2>(src, dst, wb, hb, origin, aligned_w),
        4 => untile::<4>(src, dst, wb, hb, origin, aligned_w),
        8 => untile::<8>(src, dst, wb, hb, origin, aligned_w),
        _ => untile::<16>(src, dst, wb, hb, origin, aligned_w),
    }
}

fn untile<const B: usize>(src: &[u8], dst: &mut [u8], wb: u32, hb: u32, origin: (u32, u32), aligned_w: u32) {
    let l = B.trailing_zeros();
    // Blocks that follow each other in memory: 16 bytes' worth, from a multiple of that, never past 8 blocks.
    let run = (16 / B).min(8);
    for (y, row) in dst.as_chunks_mut::<B>().0.chunks_exact_mut(wb.max(1) as usize).take(hb as usize).enumerate() {
        let y = y as u32 + origin.1;
        let mut x = 0;
        while x < row.len() {
            let at = x as u32 + origin.0;
            let s = tiled_offset_2d(at, y, aligned_w, l);
            let n = (run - at as usize % run).min(row.len() - x);
            // Narrow formats can address a little past the 32-aligned area: those blocks stay zero.
            match src.get(s..s + n * B) {
                Some(from) if n == run => row[x..x + run].as_flattened_mut().copy_from_slice(from),
                _ => {
                    for (k, to) in row[x..x + n].iter_mut().enumerate() {
                        if let Some(from) = src.get(s + k * B..s + (k + 1) * B) {
                            to.copy_from_slice(from);
                        }
                    }
                }
            }
            x += n;
        }
    }
}

/// Writes texels back into the guest memory of a 2D texture: `src` holds the `w` x `h` rectangle at (`x0`, `y0`), packed
/// row by row in host byte order, `bpb` (2, 4, 8 or 16) bytes per texel; `dst` is the texture's memory, `pitch` texels
/// per row, tiled or linear, with the fetch constant's endian swap `endian` (0 none, 1 8in16, 2 8in32, 3 16in32).
pub fn store_2d(src: &[u8], dst: &mut [u8], (x0, y0, w, h): (u32, u32, u32, u32), bpb: u32, pitch: u32, tiled: bool, endian: u32) {
    // Each swap mode is an exclusive or on the byte address.
    let swap = [0, 1, 3, 2][(endian & 3) as usize];
    let at = (x0, y0, w, h, pitch, tiled, swap);
    match bpb {
        1 => store::<1>(src, dst, at),
        2 => store::<2>(src, dst, at),
        4 => store::<4>(src, dst, at),
        8 => store::<8>(src, dst, at),
        _ => store::<16>(src, dst, at),
    }
}

fn store<const B: usize>(src: &[u8], dst: &mut [u8], (x0, y0, w, h, pitch, tiled, swap): (u32, u32, u32, u32, u32, bool, usize)) {
    for (i, texel) in src.as_chunks::<B>().0.iter().take(w as usize * h as usize).enumerate() {
        let (x, y) = (x0 + i as u32 % w, y0 + i as u32 / w);
        let at = if tiled { tiled_offset_2d(x, y, pitch.next_multiple_of(32), B.trailing_zeros()) } else { (y as usize * pitch as usize + x as usize) * B };
        // Blocks start at a multiple of their size: a swap narrower than one stays inside it.
        match dst.get_mut(at..at + B) {
            Some(to) if swap < B => {
                for (k, v) in to.iter_mut().enumerate() {
                    *v = texel[(k ^ swap) % B];
                }
            }
            _ => {
                for (k, &v) in texel.iter().enumerate() {
                    if let Some(to) = dst.get_mut((at + k) ^ swap) {
                        *to = v;
                    }
                }
            }
        }
    }
}

/// Where one mip level of a tiled 2D texture sits in guest memory (see [`mip_chain`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MipLevel {
    /// Size in texels, and in blocks.
    pub width: u32,
    pub height: u32,
    pub wb: u32,
    pub hb: u32,
    /// In the memory of the base level (`true`: only when the whole chain is packed into the base's tile) or in the mip chain's.
    pub in_base: bool,
    /// Byte offset of the tiled area holding the level, from the start of its region.
    pub offset: usize,
    /// Block offset of the level inside that area, and the area's width in blocks (a multiple of 32).
    pub origin: (u32, u32),
    pub aligned_w: u32,
}

impl MipLevel {
    /// Bytes of its region the level's blocks can address, from the start of the region.
    pub fn end(&self, bpb: u32) -> usize {
        self.offset + tiled_size(self.aligned_w, self.origin.1 + self.hb, bpb)
    }
}

/// Position, in blocks, of the `k`-th level of the packed tail (the levels whose smaller side is 16 texels or less, which
/// share one tile) inside the tail's area, for 4x4-texel blocks. The first three sit 4, 2 and 1 blocks (16, 8, 4 texels)
/// along the smaller side of the texture (x for a taller or square one, y for a wider one); the following ones sit
/// along the larger side, as many blocks in as the level has texels on its larger side (so they halve each time). Measured
/// on 115 real Far Cry 3 DXT textures (the `tail` tests below keep the geometry; the data check is in the journal).
fn tail_position(k: u32, (lw, lh): (u32, u32), wide: bool) -> (u32, u32) {
    if k < 3 {
        let p = 4 >> k;
        if wide { (0, p) } else { (p, 0) }
    } else {
        let p = lw.max(lh);
        if wide { (p, 0) } else { (0, p) }
    }
}

/// Memory layout of the first `wanted` mip levels of a tiled 2D texture of `width` x `height` texels, power-of-two sizes,
/// formats with 4x4-texel blocks (DXT) only: `None` for the rest (only level 0 is known there). Level 0 is first. The
/// chain is limited to the levels that exist (down to 1x1). Level n >= 1 of the chain is stored after level n-1, each in
/// its own 32x32-block tiled area, until the levels whose smaller side is 16 texels or less: those share a single tile
/// (the base's own when the base level is already that small, else the one following the last separate level).
pub fn mip_chain(width: u32, height: u32, bw: u32, bh: u32, bpb: u32, wanted: u32) -> Option<Vec<MipLevel>> {
    if bw != 4 || bh != 4 || !width.is_power_of_two() || !height.is_power_of_two() {
        return None;
    }
    let full = width.max(height).ilog2() + 1;
    let n = wanted.clamp(1, full);
    let dims = |l: u32| ((width >> l).max(1), (height >> l).max(1));
    let blocks = |(w, h): (u32, u32)| (w.div_ceil(bw), h.div_ceil(bh));
    let tail_from = (0..n).find(|&l| {
        let (w, h) = dims(l);
        w.min(h) <= 16
    });
    let t = tail_from.unwrap_or(n);
    let wide = width > height;
    let mut out = Vec::with_capacity(n as usize);
    let mut offset = 0;
    for l in 0..t {
        let (w, h) = dims(l);
        let (wb, hb) = blocks((w, h));
        let aligned_w = wb.next_multiple_of(32);
        out.push(MipLevel { width: w, height: h, wb, hb, in_base: l == 0, offset: if l == 0 { 0 } else { offset }, origin: (0, 0), aligned_w });
        if l > 0 {
            offset += tiled_size(wb, hb, bpb);
        }
    }
    if t < n {
        // Level 0 itself in the tail: its origin is `packed_base_offset`, the area is as wide as the base plus that.
        let first = blocks(dims(t));
        let base_origin = packed_base_offset(width, height, bw, bh);
        let aligned_w = if t == 0 { (first.0 + base_origin.0).next_multiple_of(32) } else { first.0.next_multiple_of(32) };
        for l in t..n {
            let (w, h) = dims(l);
            let (wb, hb) = blocks((w, h));
            let origin = tail_position(l - t, (w, h), wide);
            out.push(MipLevel { width: w, height: h, wb, hb, in_base: t == 0, offset: if t == 0 { 0 } else { offset }, origin, aligned_w });
        }
    }
    Some(out)
}

/// Copies a linear 3D texture (rows `pitch_b` blocks apart, slices `slice_rows` rows apart) to a packed buffer.
pub fn linear_3d(src: &[u8], dst: &mut [u8], (wb, hb, d): (u32, u32, u32), pitch_b: u32, slice_rows: u32, bpb: u32) {
    let (row, b) = (wb as usize * bpb as usize, bpb as usize);
    for z in 0..d as usize {
        for y in 0..hb as usize {
            let s = ((z * slice_rows as usize + y) * pitch_b as usize) * b;
            let o = (z * hb as usize + y) * row;
            dst[o..o + row].copy_from_slice(&src[s..s + row]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mip_chain_of_a_square_dxt_texture() {
        // 512x512 DXT1: levels 1-4 (256..32 texels) have their own 32x32-block areas, levels 5-9 share one tile.
        let c = mip_chain(512, 512, 4, 4, 8, 10).unwrap();
        assert_eq!(c.len(), 10);
        assert_eq!((c[1].width, c[1].offset), (256, 0));
        assert_eq!(c[2].offset, 64 * 64 * 8); // level 1 is 64x64 blocks (2x2 tiles)
        assert!(c[1..5].iter().all(|l| l.origin == (0, 0) && !l.in_base));
        let tail: Vec<_> = c[5..].iter().map(|l| (l.width, l.origin, l.offset)).collect();
        assert!(tail.iter().all(|t| t.2 == tail[0].2));
        assert_eq!(tail.iter().map(|t| t.1).collect::<Vec<_>>(), [(4, 0), (2, 0), (1, 0), (0, 2), (0, 1)]);
        // The tail starts right after the last separate level (32x32 texels: one tile).
        assert_eq!(tail[0].2, c[4].offset + 32 * 32 * 8);
    }

    #[test]
    fn mip_chain_of_wide_tall_and_tiny_textures() {
        // 512x256: tail from level 4 (32x16), along y first, then along x.
        let c = mip_chain(512, 256, 4, 4, 16, 10).unwrap();
        let pos: Vec<_> = c[4..].iter().map(|l| l.origin).collect();
        assert_eq!(pos, [(0, 4), (0, 2), (0, 1), (4, 0), (2, 0), (1, 0)]);
        // 16x256: the whole chain is in the base's tile, the base at block (4, 0), the small levels down the first column.
        let c = mip_chain(16, 256, 4, 4, 8, 9).unwrap();
        assert!(c.iter().all(|l| l.in_base && l.offset == 0 && l.aligned_w == 32));
        assert_eq!(c[0].origin, packed_base_offset(16, 256, 4, 4));
        assert_eq!(c[3].origin, (0, 32));
        assert_eq!(c[8].origin, (0, 1));
        // The chain stops at 1x1 whatever the fetch constant says.
        assert_eq!(mip_chain(4, 4, 4, 4, 8, 15).unwrap().len(), 3);
        // Unknown layouts: no chain.
        assert!(mip_chain(100, 64, 4, 4, 8, 4).is_none());
        assert!(mip_chain(64, 64, 1, 1, 4, 4).is_none());
    }

    #[test]
    fn mip_levels_stay_inside_their_area() {
        for (w, h) in [(512, 512), (1024, 256), (64, 128), (16, 16), (256, 16), (32, 512)] {
            let c = mip_chain(w, h, 4, 4, 8, 12).unwrap();
            let mut seen = std::collections::HashSet::new();
            for l in &c {
                assert_eq!(l.aligned_w % 32, 0);
                // No two levels of the same tile claim the same block.
                for y in 0..l.hb {
                    for x in 0..l.wb {
                        let key = (l.in_base, l.offset, l.origin.0 + x, l.origin.1 + y);
                        assert!(seen.insert(key), "{w}x{h}: level {}x{} overlaps at {key:?}", l.width, l.height);
                    }
                }
            }
        }
    }

    #[test]
    fn tiled_2d_is_a_permutation_of_the_aligned_area() {
        for l in 0..5u32 {
            let (w, h) = (64u32, 64u32);
            let mut seen = vec![false; (w * h) as usize];
            for y in 0..h {
                for x in 0..w {
                    let o = tiled_offset_2d(x, y, w, l);
                    assert_eq!(o % (1 << l), 0);
                    let slot = o >> l;
                    assert!(slot < seen.len(), "log {l} ({x},{y}) -> {o}");
                    assert!(!seen[slot], "log {l}: ({x},{y}) collides");
                    seen[slot] = true;
                }
            }
        }
    }

    #[test]
    fn tiled_3d_is_a_permutation_of_the_aligned_volume() {
        for l in 0..5u32 {
            let (w, h, d) = (64u32, 32u32, 8u32);
            let mut seen = vec![false; (w * h * d) as usize];
            for z in 0..d {
                for y in 0..h {
                    for x in 0..w {
                        let o = tiled_offset_3d(x, y, z, w, h, l);
                        assert_eq!(o % (1 << l), 0);
                        let slot = o >> l;
                        assert!(slot < seen.len(), "log {l} ({x},{y},{z}) -> {o}");
                        assert!(!seen[slot], "log {l}: ({x},{y},{z}) collides");
                        seen[slot] = true;
                    }
                }
            }
        }
    }

    #[test]
    fn tiled_2d_known_positions() {
        // 32-bit blocks: neighbours in a row are adjacent, the next row is 16 bytes on, and the 8-block column
        // groups rotate by 64 bytes.
        assert_eq!(tiled_offset_2d(0, 0, 32, 2), 0);
        assert_eq!(tiled_offset_2d(1, 0, 32, 2), 4);
        assert_eq!(tiled_offset_2d(0, 1, 32, 2), 16);
        // The second 32x32 tile of a row starts one tile (4 KiB) later.
        assert_eq!(tiled_offset_2d(32, 0, 64, 2), 4096);
        // Tiles of the next tile row follow the whole first row of tiles.
        assert_eq!(tiled_offset_2d(0, 32, 64, 2), 2 * 4096);
        assert_eq!(tiled_size(33, 1, 4), 64 * 32 * 4);
    }

    #[test]
    fn untile_round_trip() {
        let (wb, hb, bpb) = (40u32, 35u32, 4u32);
        let a = wb.next_multiple_of(32);
        let mut tiled = vec![0u8; tiled_size(wb, hb, bpb)];
        for y in 0..hb {
            for x in 0..wb {
                let o = tiled_offset_2d(x, y, a, 2);
                tiled[o..o + 4].copy_from_slice(&(y * 1000 + x).to_le_bytes());
            }
        }
        let mut out = vec![0u8; (wb * hb * bpb) as usize];
        untile_2d(&tiled, &mut out, wb, hb, bpb, (0, 0));
        for y in 0..hb {
            for x in 0..wb {
                let i = ((y * wb + x) * 4) as usize;
                assert_eq!(u32::from_le_bytes(out[i..i + 4].try_into().unwrap()), y * 1000 + x);
            }
        }
    }

    #[test]
    fn linear_volume_skips_row_and_slice_padding() {
        // 2x2x2 blocks of 1 byte, pitch 4, slices 3 rows apart.
        let mut src = vec![0u8; 4 * 3 * 2];
        for z in 0..2 {
            for y in 0..2 {
                for x in 0..2 {
                    src[(z * 3 + y) * 4 + x] = (z * 4 + y * 2 + x + 1) as u8;
                }
            }
        }
        let mut dst = [0u8; 8];
        linear_3d(&src, &mut dst, (2, 2, 2), 4, 3, 1);
        assert_eq!(dst, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn store_2d_is_the_inverse_of_the_upload() {
        // An 80x44 R16G16 float target as Far Cry 3 reads it back: tiled, 96 texels per row, 8in32.
        let (w, h, bpb, pitch) = (80u32, 44u32, 4u32, 96u32);
        let src: Vec<u8> = (0..w * h * bpb).map(|i| (i % 251) as u8).collect();
        let mut guest = vec![0u8; tiled_size(pitch, h, bpb)];
        store_2d(&src, &mut guest, (0, 0, w, h), bpb, pitch, true, 2);
        let mut words = guest.clone();
        words.as_chunks_mut::<4>().0.iter_mut().for_each(|t| t.reverse());
        let mut back = vec![0u8; src.len()];
        untile_2d(&words, &mut back, w, h, bpb, (0, 0));
        assert_eq!(back, src);

        // Linear, a rectangle inside the texture, 16-bit texels.
        let mut guest = vec![0u8; 8 * 4 * 2];
        store_2d(&[1, 2, 3, 4], &mut guest, (1, 2, 2, 1), 2, 8, false, 1);
        assert_eq!(&guest[34..38], &[2, 1, 4, 3]);
        assert_eq!(guest.iter().filter(|&&v| v != 0).count(), 4);
    }

    fn noise(len: usize) -> Vec<u8> {
        (0..len as u32).map(|i| (i.wrapping_mul(0x9E37_79B1) >> 24) as u8).collect()
    }

    #[test]
    fn untile_matches_the_block_by_block_definition() {
        for bpb in [1u32, 2, 4, 8, 16] {
            for (wb, hb, origin) in [(1u32, 1u32, (0u32, 0u32)), (40, 35, (0, 0)), (13, 7, (4, 0)), (3, 33, (16, 16)), (64, 32, (5, 3))] {
                let aligned_w = (wb + origin.0).next_multiple_of(32);
                let b = bpb as usize;
                // Short of the whole area: the blocks past the end stay as they were.
                for cut in [0, tiled_size(aligned_w, hb + origin.1, bpb) / 3] {
                    let src = noise(tiled_size(aligned_w, hb + origin.1, bpb) - cut);
                    let mut want = vec![0u8; (wb * hb) as usize * b];
                    for y in 0..hb {
                        for x in 0..wb {
                            let s = tiled_offset_2d(x + origin.0, y + origin.1, aligned_w, bpb.trailing_zeros());
                            let d = (y * wb + x) as usize * b;
                            if let Some(from) = src.get(s..s + b) {
                                want[d..d + b].copy_from_slice(from);
                            }
                        }
                    }
                    let mut got = vec![0u8; want.len()];
                    untile_2d_in(&src, &mut got, wb, hb, bpb, origin, aligned_w);
                    assert!(got == want, "{bpb} bytes, {wb}x{hb} at {origin:?}, cut {cut}");
                }
            }
        }
    }

    #[test]
    fn store_matches_the_byte_by_byte_definition() {
        for (bpb, endian, tiled) in [1u32, 2, 4, 8, 16].into_iter().flat_map(|b| (0..4).flat_map(move |e| [(b, e, false), (b, e, true)])) {
            let (x0, y0, w, h, pitch) = (3u32, 5u32, 30u32, 9u32, 40u32);
            let b = bpb as usize;
            let src = noise((w * h) as usize * b);
            let len = tiled_size(pitch, y0 + h, bpb);
            let swap = [0, 1, 3, 2][endian as usize];
            let mut want = vec![0u8; len];
            for (i, texel) in src.chunks_exact(b).enumerate() {
                let (x, y) = (x0 + i as u32 % w, y0 + i as u32 / w);
                let at = if tiled { tiled_offset_2d(x, y, pitch.next_multiple_of(32), bpb.trailing_zeros()) } else { (y * pitch + x) as usize * b };
                for (k, &v) in texel.iter().enumerate() {
                    want[(at + k) ^ swap] = v;
                }
            }
            let mut got = vec![0u8; len];
            store_2d(&src, &mut got, (x0, y0, w, h), bpb, pitch, tiled, endian);
            assert!(got == want, "{bpb} bytes, endian {endian}, tiled {tiled}");
        }
    }
}
