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
    let aligned = (wb + origin.0).next_multiple_of(32);
    let l = bpb.trailing_zeros();
    let b = bpb as usize;
    for y in 0..hb {
        for x in 0..wb {
            let s = tiled_offset_2d(x + origin.0, y + origin.1, aligned, l);
            let d = (y as usize * wb as usize + x as usize) * b;
            // Narrow formats can address a little past the 32-aligned area: those blocks stay zero.
            if let Some(from) = src.get(s..s + b) {
                dst[d..d + b].copy_from_slice(from);
            }
        }
    }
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
}
