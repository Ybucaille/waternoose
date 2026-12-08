//! The XDK shader container: a big-endian header, a D3D9 constant table, an
//! optional state block, an info block, then the literal constants and the
//! microcode. See `docs/shaders.md` §2 for the layout.

use crate::ctab::Ctab;
use crate::{err, Error, Result, ShaderKind};

pub const MAGIC_VS: u32 = 0x102A_1101;
pub const MAGIC_PS: u32 = 0x102A_1100;

/// Size of the fixed header, in bytes.
const HEADER: usize = 0x24;

/// The block at the `state_offset` header field (pixel shaders only, when
/// present): two 64-bit masks, then a list of records the D3D runtime copies into
/// the device state when the shader is bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateBlock {
    pub mask: u64,
    pub flags: u64,
    pub data: Vec<u32>,
}

/// A parsed shader container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Container {
    pub kind: ShaderKind,
    /// The eight header words after the magic (`ucode_offset`, `data_size`, ...).
    pub header: [u32; 8],
    /// Byte offset of the literal constants and microcode: the header size
    /// field `ucode_offset`.
    pub ucode_offset: u32,
    pub ctab: Ctab,
    pub state: Option<StateBlock>,
    /// Words of the info block (between the end of the chunks and `ucode_offset`).
    pub info: Vec<u32>,
    /// Literal float constants stored in front of the microcode (words, big-endian values).
    pub literals: Vec<u32>,
    /// The microcode words (control flow, then ALU and fetch instructions).
    pub ucode: Vec<u32>,
}

impl Container {
    /// Total size in bytes (`ucode_offset` + literal block + microcode).
    pub fn size(&self) -> u32 {
        self.ucode_offset + 4 * (self.literals.len() + self.ucode.len()) as u32
    }
}

fn word(b: &[u8], o: usize) -> Result<u32> {
    match b.get(o..o + 4) {
        Some(s) => Ok(u32::from_be_bytes(s.try_into().unwrap())),
        None => err(format!("container: read at {o:#x} past the end ({:#x} bytes available)", b.len())),
    }
}

fn words(b: &[u8], from: usize, to: usize, what: &str) -> Result<Vec<u32>> {
    if from > to || to > b.len() || !(to - from).is_multiple_of(4) {
        return err(format!("container: bad {what} range {from:#x}..{to:#x} ({:#x} bytes available)", b.len()));
    }
    (from..to).step_by(4).map(|o| word(b, o)).collect()
}

/// Parses the container that starts at `b[0]`; `b` may extend past its end.
pub fn parse(b: &[u8]) -> Result<Container> {
    let kind = match word(b, 0)? {
        MAGIC_VS => ShaderKind::Vertex,
        MAGIC_PS => ShaderKind::Pixel,
        m => return err(format!("container: bad magic {m:#010x}")),
    };
    let mut header = [0u32; 8];
    for (i, h) in header.iter_mut().enumerate() {
        *h = word(b, 4 + 4 * i)?;
    }
    let [ucode_offset, data_size, _, ctab_off, state_off, info_off, _, _] = header;
    let (ucode_offset_u, data_size_u) = (ucode_offset as usize, data_size as usize);
    if ucode_offset_u < HEADER + 4 || !ucode_offset_u.is_multiple_of(4) || !data_size_u.is_multiple_of(4) {
        return err(format!("container: bad ucode offset {ucode_offset:#x} or size {data_size:#x}"));
    }
    if b.len() < ucode_offset_u + data_size_u {
        return err(format!("container: {:#x} bytes needed, {:#x} available", ucode_offset_u + data_size_u, b.len()));
    }
    let b = &b[..ucode_offset_u + data_size_u];

    // The D3D runtime keeps no constant table in the container copy inside a shader object (offset 0):
    // constants are then unnamed.
    let ctab_off = ctab_off as usize;
    let ctab = if ctab_off == 0 {
        Ctab { creator: String::new(), version: 0, flags: 0, target: String::new(), constants: Vec::new() }
    } else {
        let ctab_len = word(b, ctab_off)? as usize;
        let Some(ctab_bytes) = b.get(ctab_off + 4..ctab_off + 4 + ctab_len) else {
            return err(format!("container: CTAB {ctab_len:#x} bytes at {ctab_off:#x} runs past the end"));
        };
        Ctab::parse(ctab_bytes).map_err(|Error(m)| Error(format!("container: {m}")))?
    };

    let info_off = info_off as usize;
    let state = if state_off != 0 {
        let o = state_off as usize;
        let size = word(b, o + 16)? as usize;
        if o + 20 + size != info_off {
            return err(format!("container: state block {o:#x}+{size:#x} does not end at the info block {info_off:#x}"));
        }
        Some(StateBlock {
            mask: u64::from(word(b, o)?) << 32 | u64::from(word(b, o + 4)?),
            flags: u64::from(word(b, o + 8)?) << 32 | u64::from(word(b, o + 12)?),
            data: words(b, o + 20, o + 20 + size, "state data")?,
        })
    } else {
        None
    };
    if ctab_off != 0 {
        let ctab_end = ctab_off + 4 + word(b, ctab_off)? as usize;
        let next = if state.is_some() { state_off as usize } else { info_off };
        if ctab_end != next {
            return err(format!("container: the CTAB chunk ends at {ctab_end:#x}, the next block starts at {next:#x}"));
        }
    }
    let info = words(b, info_off, ucode_offset_u, "info block")?;
    if info.len() < 2 {
        return err("container: info block shorter than 2 words");
    }
    let (lit_bytes, code_bytes) = (info[0] as usize, info[1] as usize);
    if lit_bytes + code_bytes != data_size_u {
        return err(format!(
            "container: info says {lit_bytes:#x} literal + {code_bytes:#x} microcode bytes, header says {data_size_u:#x}"
        ));
    }
    if !code_bytes.is_multiple_of(12) || !lit_bytes.is_multiple_of(16) {
        return err(format!("container: microcode {code_bytes:#x} bytes (not 12-byte instructions) or literals {lit_bytes:#x}"));
    }
    let literals = words(b, ucode_offset_u, ucode_offset_u + lit_bytes, "literal constants")?;
    let ucode = words(b, ucode_offset_u + lit_bytes, ucode_offset_u + data_size_u, "microcode")?;
    Ok(Container { kind, header, ucode_offset, ctab, state, info, literals, ucode })
}

/// Addresses (guest, `base` + offset) of every aligned word of `image` that
/// equals a container magic. Each is a candidate for [`parse`].
pub fn find(image: &[u8], base: u32) -> Vec<u32> {
    (0..image.len() / 4)
        .filter(|&i| {
            let v = u32::from_be_bytes(image[4 * i..4 * i + 4].try_into().unwrap());
            v == MAGIC_VS || v == MAGIC_PS
        })
        .map(|i| base + 4 * i as u32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A vertex shader container: one CTAB (empty), no state, 2 literal words*2... hand-built.
    fn build(kind_magic: u32) -> Vec<u8> {
        // CTAB: header only, 0 constants; creator at 28 ("c"), target at 30 ("t").
        let ctab_words = [28u32, 28, 0xfffe0300, 0, 28, 0, 30, 0x6300_7400];
        let ctab: Vec<u8> = ctab_words.iter().flat_map(|x| x.to_be_bytes()).collect();
        let ctab_len = ctab.len() as u32; // 32
        let info_off = 0x24 + 4 + ctab_len;
        let info = [16u32, 12, 0, 0];
        let ucode_off = info_off + 4 * info.len() as u32;
        let mut w = vec![kind_magic, ucode_off, 28, 0, 0x24, 0, info_off, 0, 0, ctab_len];
        let mut out: Vec<u8> = w.drain(..).flat_map(|x| x.to_be_bytes()).collect();
        out.extend(ctab);
        out.extend(info.iter().flat_map(|x| x.to_be_bytes()));
        out.extend([1u32, 2, 3, 4, 0xaa, 0xbb, 0xcc].iter().flat_map(|x| x.to_be_bytes()));
        out
    }

    #[test]
    fn parses_hand_built_container() {
        let b = build(MAGIC_VS);
        let c = parse(&b).unwrap();
        assert_eq!(c.kind, ShaderKind::Vertex);
        assert_eq!(c.literals, vec![1, 2, 3, 4]);
        assert_eq!(c.ucode, vec![0xaa, 0xbb, 0xcc]);
        assert_eq!(c.size() as usize, b.len());
        assert_eq!(parse(&build(MAGIC_PS)).unwrap().kind, ShaderKind::Pixel);
        assert_eq!(find(&b, 0x1000), vec![0x1000]);
    }

    #[test]
    fn parses_a_container_without_constant_table() {
        // the copy inside a shader object of the D3D runtime: CTAB offset 0, info block right after the header
        let w = [MAGIC_PS, 0x34, 28, 0, 0, 0, 0x24, 0, 0, 16, 12, 0, 0, 1, 2, 3, 4, 0xaa, 0xbb, 0xcc];
        let b: Vec<u8> = w.iter().flat_map(|x| x.to_be_bytes()).collect();
        let c = parse(&b).unwrap();
        assert!(c.ctab.constants.is_empty());
        assert_eq!((c.literals.len(), c.ucode.len()), (4, 3));
    }

    #[test]
    fn rejects_malformed_containers() {
        let b = build(MAGIC_VS);
        assert!(parse(&b[..b.len() - 4]).is_err());
        let mut bad = b.clone();
        bad[0] = 0;
        assert!(parse(&bad).is_err());
        let mut bad = b.clone();
        bad[11] = 0x30; // data size no longer matches the info block
        assert!(parse(&bad).is_err());
    }
}
