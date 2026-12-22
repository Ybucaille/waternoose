//! Byte swapping of guest data (big-endian) on the draw path: AVX2 when the host has it, chosen at run time,
//! with the scalar loop as the fallback and for the tail of a slice.

/// Copies `src` to `dst` with the Xenos endian swap `mode` (0 none, 1 8in16, 2 8in32, 3 16in32).
pub(crate) fn swap_copy(dst: &mut [u8], src: &[u8], mode: u32) {
    if !(1..=3).contains(&mode) {
        return dst.copy_from_slice(src);
    }
    let mut done = 0;
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: the feature was just detected.
        done = unsafe { avx2::swap_copy(dst, src, mode) };
    }
    scalar_swap(&mut dst[done..], &src[done..], mode);
}

fn scalar_swap(dst: &mut [u8], src: &[u8], mode: u32) {
    match mode {
        1 => dst.as_chunks_mut::<2>().0.iter_mut().zip(src.as_chunks::<2>().0).for_each(|(d, s)| *d = [s[1], s[0]]),
        2 => dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0).for_each(|(d, s)| *d = [s[3], s[2], s[1], s[0]]),
        _ => dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0).for_each(|(d, s)| *d = [s[2], s[3], s[0], s[1]]),
    }
}

/// The big-endian 16-bit indices of `src` in host order, with their smallest and largest value, the restart
/// index 0xFFFF left out (`(0, 0)` when there is nothing else).
pub(crate) fn indices(src: &[u8]) -> (Vec<u16>, u16, u16) {
    let words = src.as_chunks::<2>().0;
    let mut out: Vec<u16> = Vec::with_capacity(words.len());
    // `high` is the largest index plus one: the restart index wraps to zero and so never wins.
    let (mut min, mut high) = (u16::MAX, 0u16);
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: the feature was just detected.
        (min, high) = unsafe { avx2::indices(words, &mut out) };
    }
    for c in &words[out.len()..] {
        let i = u16::from_be_bytes(*c);
        min = min.min(i);
        high = high.max(i.wrapping_add(1));
        out.push(i);
    }
    match high {
        0 => (out, 0, 0),
        h => (out, min, h - 1),
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    /// Swaps the whole 32-byte blocks of `src`; returns the bytes done.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn swap_copy(dst: &mut [u8], src: &[u8], mode: u32) -> usize {
        let order: [i8; 4] = match mode {
            1 => [1, 0, 3, 2],
            2 => [3, 2, 1, 0],
            _ => [2, 3, 0, 1],
        };
        let mask: [i8; 32] = std::array::from_fn(|i| (i % 16 / 4 * 4) as i8 + order[i % 4]);
        let n = dst.len().min(src.len()) / 32 * 32;
        // SAFETY: unaligned loads and stores inside the first `n` bytes of both slices.
        unsafe {
            let mask = _mm256_loadu_si256(mask.as_ptr().cast());
            for k in (0..n).step_by(32) {
                let v = _mm256_loadu_si256(src.as_ptr().add(k).cast());
                _mm256_storeu_si256(dst.as_mut_ptr().add(k).cast(), _mm256_shuffle_epi8(v, mask));
            }
        }
        n
    }

    /// Appends the whole blocks of 16 indices to `out` (which has room for `words.len()`); returns the
    /// smallest index and the largest one plus one (wrapping).
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn indices(words: &[[u8; 2]], out: &mut Vec<u16>) -> (u16, u16) {
        let n = words.len() / 16 * 16;
        assert!(out.is_empty() && out.capacity() >= n);
        let mask: [i8; 32] = std::array::from_fn(|i| (i % 16) as i8 ^ 1);
        let (mut lo, mut hi) = ([u16::MAX; 16], [0u16; 16]);
        // SAFETY: loads inside `words`, stores inside the capacity of `out`, whose length covers what was written.
        unsafe {
            let mask = _mm256_loadu_si256(mask.as_ptr().cast());
            let one = _mm256_set1_epi16(1);
            let (mut min, mut high) = (_mm256_set1_epi16(-1), _mm256_setzero_si256());
            for k in (0..n).step_by(16) {
                let v = _mm256_shuffle_epi8(_mm256_loadu_si256(words.as_ptr().add(k).cast()), mask);
                _mm256_storeu_si256(out.as_mut_ptr().add(k).cast(), v);
                min = _mm256_min_epu16(min, v);
                high = _mm256_max_epu16(high, _mm256_add_epi16(v, one));
            }
            out.set_len(n);
            _mm256_storeu_si256(lo.as_mut_ptr().cast(), min);
            _mm256_storeu_si256(hi.as_mut_ptr().cast(), high);
        }
        (lo.into_iter().min().unwrap_or(u16::MAX), hi.into_iter().max().unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 8) as u8
            })
            .collect()
    }

    #[test]
    fn swap_copy_matches_the_scalar_loop() {
        for mode in 0..4 {
            for len in [0, 2, 4, 30, 32, 36, 64, 100, 4096 + 12, 101] {
                let src = noise(len, 7 + len as u32);
                let (mut a, mut b) = (vec![0xAAu8; len], vec![0xAAu8; len]);
                swap_copy(&mut a, &src, mode);
                if mode == 0 {
                    b.copy_from_slice(&src);
                } else {
                    scalar_swap(&mut b, &src, mode);
                }
                assert_eq!(a, b, "mode {mode} len {len}");
            }
        }
    }

    #[test]
    fn indices_match_the_scalar_definition() {
        for count in [0, 1, 3, 15, 16, 17, 48, 1001] {
            for seed in 0..4 {
                let mut src = noise(2 * count, seed * 31 + count as u32);
                // Restart indices here and there, and a draw made of them only.
                for c in src.chunks_mut(2).step_by(if seed == 3 { 1 } else { 5 }) {
                    c.fill(0xFF);
                }
                let want: Vec<u16> = src.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                let real = || want.iter().copied().filter(|&i| i != 0xFFFF);
                let (got, min, max) = indices(&src);
                assert_eq!(got, want);
                assert_eq!((min, max), (real().min().unwrap_or(0), real().max().unwrap_or(0)), "count {count} seed {seed}");
            }
        }
    }
}
