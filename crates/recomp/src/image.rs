//! A loaded module: image bytes plus what the analysis needs to know about them.

use xex::xex2::{self, Xex};

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;

/// A reconstructed module image addressed by guest virtual address.
pub struct Image {
    /// Guest address of the first image byte.
    pub base: u32,
    /// Image bytes (sections at their virtual offsets), as in guest memory.
    pub data: Vec<u8>,
    /// Entry point, absolute address.
    pub entry: Option<u32>,
    /// Executable ranges `[start, end)`, absolute addresses.
    pub exec: Vec<(u32, u32)>,
    /// `.pdata` function ranges `[begin, end)`, sorted by begin.
    pub pdata: Vec<(u32, u32)>,
}

impl Image {
    /// Loads a XEX2 file.
    pub fn from_xex(bytes: &[u8]) -> Result<Image, String> {
        let x = Xex::parse(bytes).map_err(|e| format!("XEX2: {e}"))?;
        let data = x.extract_image().map_err(|e| format!("image: {e}"))?;
        let pe = xex2::parse_pe(&data).map_err(|e| format!("PE: {e}"))?;
        if pe.machine != xex2::MACHINE_POWERPC_BE {
            return Err(format!("unexpected PE machine {:#x}", pe.machine));
        }
        let base = pe.image_base;
        let exec = pe
            .sections
            .iter()
            .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
            .map(|s| {
                let size = (s.virtual_size as usize).min(data.len().saturating_sub(s.virtual_address as usize));
                let start = base.wrapping_add(s.virtual_address);
                (start, start + (size & !3) as u32)
            })
            .collect();
        let mut pdata = xex2::pdata_ranges(&data, &pe);
        pdata.sort_unstable();
        pdata.dedup_by_key(|r| r.0);
        let entry = x.entry_point.or_else(|| (pe.entry_rva != 0).then(|| base.wrapping_add(pe.entry_rva)));
        Ok(Image { base, data, entry, exec, pdata })
    }

    /// A synthetic image made of instruction words at `base`, entirely executable.
    pub fn from_words(base: u32, words: &[u32]) -> Image {
        let data = words.iter().flat_map(|w| w.to_be_bytes()).collect();
        Image { base, data, entry: Some(base), exec: vec![(base, base + 4 * words.len() as u32)], pdata: vec![] }
    }

    /// The big-endian word at guest address `addr`, if inside the image.
    pub fn word(&self, addr: u32) -> Option<u32> {
        let o = addr.checked_sub(self.base)? as usize;
        let b = self.data.get(o..o.checked_add(4)?)?;
        Some(u32::from_be_bytes(b.try_into().unwrap()))
    }

    /// The executable range containing `addr`.
    pub fn exec_range(&self, addr: u32) -> Option<(u32, u32)> {
        self.exec.iter().copied().find(|&(s, e)| addr >= s && addr < e)
    }

    /// True when a function can start at `addr`: aligned, executable, and the
    /// first word is a known, non-zero instruction.
    pub fn plausible_start(&self, addr: u32) -> bool {
        addr.is_multiple_of(4)
            && self.exec_range(addr).is_some()
            && self.word(addr).is_some_and(|w| w != 0 && ppc::decode(w, addr).is_valid())
    }
}
