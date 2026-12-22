//! Which colour surface holds the content of a range of EDRAM. The console identifies a surface by its EDRAM base and
//! pitch, not by its Direct3D object: a game resolves (and draws) through other surface objects over the same memory,
//! with another sample layout or colour format.

use crate::decode::SurfaceHeader;
use std::collections::HashMap;

/// A colour surface's view of EDRAM (`RB_SURFACE_INFO` and `RB_COLOR_INFO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct View {
    /// EDRAM base, in tiles.
    pub base: u32,
    /// Pitch in pixels.
    pub pitch: u32,
    pub samples: u32,
    /// `RB_COLOR_INFO` colour format.
    pub format: u32,
}

impl View {
    pub fn of(h: &SurfaceHeader) -> View {
        View { base: h.color_info & 0xFFF, pitch: h.pitch(), samples: h.samples(), format: h.colour_format() }
    }

    /// Samples per pixel horizontally and vertically: 2x doubles the rows, 4x both.
    pub fn scale(&self) -> (u32, u32) {
        match self.samples {
            4 => (2, 2),
            2 => (1, 2),
            _ => (1, 1),
        }
    }

    /// 2_10_10_10_FLOAT (7e3).
    pub fn float_10(&self) -> bool {
        matches!(self.format, 3 | 12)
    }

    /// 2_10_10_10 unsigned normalised: over 7e3 content it reads the bits of the floats.
    pub fn unorm_10(&self) -> bool {
        matches!(self.format, 2 | 10)
    }

    /// 64 bits per sample.
    fn wide(&self) -> bool {
        matches!(self.format, 5 | 7 | 15)
    }

    /// Views of the same layout address the same bytes at the same sample position: base, pitch in samples, sample size.
    fn layout(&self) -> (u32, u32, bool) {
        (self.base, self.pitch * self.scale().0, self.wide())
    }
}

/// A surface that wrote EDRAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Writer {
    /// Key of its image.
    pub key: u32,
    pub view: View,
}

/// The last writer of each EDRAM layout.
#[derive(Default)]
pub(crate) struct Edram(HashMap<(u32, u32, bool), Writer>);

impl Edram {
    pub fn wrote(&mut self, key: u32, view: View) {
        self.0.insert(view.layout(), Writer { key, view });
    }

    /// The surface drawn most recently over the memory `view` addresses.
    pub fn writer(&self, view: View) -> Option<Writer> {
        self.0.get(&view.layout()).copied()
    }

    pub fn forget(&mut self, key: u32) {
        self.0.retain(|_, w| w.key != key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HDR: View = View { base: 0, pitch: 1280, samples: 1, format: 12 };

    #[test]
    fn the_last_writer_of_the_same_memory_is_the_source() {
        let mut e = Edram::default();
        e.wrote(1, HDR);
        // the 4x view at half the size and the unorm view of the bits both address the HDR scene
        let msaa = View { base: 0, pitch: 640, samples: 4, format: 3 };
        assert_eq!(e.writer(msaa).map(|w| w.key), Some(1));
        assert_eq!(e.writer(View { format: 2, ..HDR }).map(|w| w.key), Some(1));
        // other pitch, base or sample size: other memory
        assert_eq!(e.writer(View { pitch: 640, ..HDR }), None);
        assert_eq!(e.writer(View { base: 0x540, ..HDR }), None);
        assert_eq!(e.writer(View { format: 7, ..HDR }), None);
        e.wrote(2, msaa);
        assert_eq!(e.writer(HDR).map(|w| w.key), Some(2));
        e.forget(2);
        assert_eq!(e.writer(HDR), None);
    }

    #[test]
    fn sample_layouts() {
        assert_eq!(View { samples: 4, ..HDR }.scale(), (2, 2));
        assert_eq!(View { samples: 2, ..HDR }.scale(), (1, 2));
        assert_eq!(HDR.scale(), (1, 1));
    }
}
