//! A loaded module: image bytes plus what the analysis needs to know about them.

use xex::xex2::{self, Xex};

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const SCN_MEM_DISCARDABLE: u32 = 0x0200_0000;
const SCN_INITIALIZED_DATA: u32 = 0x40;

/// One import record: a variable slot or a function thunk (spec section 11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// Address of the record in the image.
    pub addr: u32,
    /// Record type 1: a 16-byte function thunk (types 0: a slot filled by the loader).
    pub thunk: bool,
    /// Library name as listed in the XEX (`xam.xex`, `xboxkrnl.exe`).
    pub library: String,
    pub ordinal: u32,
}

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
    /// Initialised, non-executable, non-discardable data ranges `[start, end)` (`.rdata`, `.data`).
    pub data_ranges: Vec<(u32, u32)>,
    pub imports: Vec<Import>,
    /// Exports as `(ordinal, address)`.
    pub exports: Vec<(u32, u32)>,
    /// Module name used in generated symbol names (`export_<module>_<ordinal>`).
    pub module: String,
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
        // The PE header keeps the address the module was linked for; the image itself is already relocated to the
        // load address of the security info (the DLLs of the update), where the entry point and imports are too.
        let base = x.image_base_address.unwrap_or(pe.image_base);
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
        let data_ranges = pe
            .sections
            .iter()
            .filter(|s| {
                s.characteristics & (SCN_MEM_EXECUTE | SCN_MEM_DISCARDABLE) == 0
                    && s.characteristics & SCN_INITIALIZED_DATA != 0
                    && s.name != ".pdata"
                    && s.name != ".edata"
                    && s.name != ".idata"
            })
            .map(|s| {
                let size = (s.virtual_size as usize).min(data.len().saturating_sub(s.virtual_address as usize));
                let start = base.wrapping_add(s.virtual_address);
                (start, start + (size & !3) as u32)
            })
            .collect();
        let exports = xex2::parse_exports(&data, base, x.security.export_table);
        let module = x
            .original_pe_name
            .as_deref()
            .map(|n| n.rsplit('/').next().unwrap_or(n))
            .map(|n| n.split('.').next().unwrap_or(n).to_ascii_lowercase())
            .unwrap_or_else(|| "module".into());
        let mut pdata = xex2::pdata_ranges(&data, &pe);
        pdata.sort_unstable();
        pdata.dedup_by_key(|r| r.0);
        let entry = x.entry_point.or_else(|| (pe.entry_rva != 0).then(|| base.wrapping_add(pe.entry_rva)));
        let mut img = Image { base, data, entry, exec, pdata, data_ranges, imports: vec![], exports, module };
        for lib in &x.import_libraries {
            for &addr in &lib.records {
                let Some(w) = img.word(addr) else { continue };
                img.imports.push(Import { addr, thunk: w >> 24 == 1, library: lib.name.clone(), ordinal: w & 0xffff });
            }
        }
        Ok(img)
    }

    /// A synthetic image made of instruction words at `base`, entirely executable.
    pub fn from_words(base: u32, words: &[u32]) -> Image {
        let data = words.iter().flat_map(|w| w.to_be_bytes()).collect();
        Image {
            base,
            data,
            entry: Some(base),
            exec: vec![(base, base + 4 * words.len() as u32)],
            pdata: vec![],
            data_ranges: vec![],
            imports: vec![],
            exports: vec![],
            module: "synthetic".into(),
        }
    }

    /// The big-endian word at guest address `addr`, if inside the image.
    pub fn word(&self, addr: u32) -> Option<u32> {
        let o = addr.checked_sub(self.base)? as usize;
        let b = self.data.get(o..o.checked_add(4)?)?;
        Some(u32::from_be_bytes(b.try_into().unwrap()))
    }

    /// Addresses of the import thunk records, sorted.
    pub fn thunk_addrs(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.imports.iter().filter(|i| i.thunk).map(|i| i.addr).collect();
        v.sort_unstable();
        v
    }

    /// The big-endian value of `size` (1, 2 or 4) bytes at `addr`, if inside the image.
    pub fn read(&self, addr: u32, size: usize) -> Option<u32> {
        let o = addr.checked_sub(self.base)? as usize;
        let b = self.data.get(o..o.checked_add(size)?)?;
        Some(b.iter().fold(0u32, |v, &x| v << 8 | u32::from(x)))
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
