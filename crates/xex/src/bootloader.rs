//! Xbox 360 bootloader headers (CB, CC, CD, CE, CF, CG).
//!
//! Layout (big-endian), see the Free60 bootloader documentation:
//!
//! | offset | size | field                         |
//! |--------|------|-------------------------------|
//! | 0x00   | 2    | magic `"C?"` (`CB`, `CD`, ...) |
//! | 0x02   | 2    | build number                  |
//! | 0x04   | 2    | qfe / pairing data            |
//! | 0x06   | 2    | flags                         |
//! | 0x08   | 4    | entry point                   |
//! | 0x0C   | 4    | total size of the image       |
//! | 0x10   | 16   | salt / nonce                  |
//!
//! The expected-checksum convention of xeBuild (CRC-32 of the image
//! truncated to the size field, with a type-specific range zeroed) is
//! implemented by [`bls_crc32`].

use crate::{be16, be32, Error, Result};

/// Size of the fixed header prefix this module parses.
pub const HEADER_LEN: usize = 0x20;

/// The kind of bootloader stage, taken from the second magic byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Cb,
    Cc,
    Cd,
    Ce,
    Cf,
    Cg,
}

impl Stage {
    fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            b'B' => Stage::Cb,
            b'C' => Stage::Cc,
            b'D' => Stage::Cd,
            b'E' => Stage::Ce,
            b'F' => Stage::Cf,
            b'G' => Stage::Cg,
            _ => return None,
        })
    }

    /// Two-letter name such as `"CE"`.
    pub fn name(self) -> &'static str {
        match self {
            Stage::Cb => "CB",
            Stage::Cc => "CC",
            Stage::Cd => "CD",
            Stage::Ce => "CE",
            Stage::Cf => "CF",
            Stage::Cg => "CG",
        }
    }

    /// Range zero-filled before the xeBuild CRC (`(offset, length)`).
    fn crc_zero_range(self) -> Option<(usize, usize)> {
        match self {
            Stage::Cb => Some((0x10, 0x30)),
            Stage::Cc => None,
            Stage::Cd | Stage::Ce | Stage::Cg => Some((0x10, 0x10)),
            Stage::Cf => Some((0x20, 0x210)),
        }
    }
}

/// Parsed bootloader header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub stage: Stage,
    /// Build number (for example 1888 for `CE`).
    pub version: u16,
    pub qfe: u16,
    pub flags: u16,
    pub entry: u32,
    /// Image size in bytes, as stored in the header.
    pub size: u32,
    pub salt: [u8; 16],
}

impl Header {
    /// Parses the header at the start of `data`.
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < HEADER_LEN {
            return Err(Error::Truncated { what: "bootloader header" });
        }
        if data[0] != b'C' {
            return Err(Error::BadMagic);
        }
        let stage = Stage::from_byte(data[1]).ok_or(Error::BadMagic)?;
        Ok(Header {
            stage,
            version: be16(data, 2),
            qfe: be16(data, 4),
            flags: be16(data, 6),
            entry: be32(data, 8),
            size: be32(data, 0xC),
            salt: data[0x10..0x20].try_into().unwrap(),
        })
    }
}

/// CRC-32 of a bootloader as xeBuild computes it for its `.ini` files:
/// truncate to the size stored at 0xC, zero-fill the stage-specific range,
/// then CRC-32 (IEEE). Returns `None` when the file is shorter than its
/// declared size, or for stages without a defined rule.
pub fn bls_crc32(data: &[u8]) -> Option<u32> {
    let h = Header::parse(data).ok()?;
    let size = h.size as usize;
    if size < HEADER_LEN || size > data.len() {
        return None;
    }
    let (off, len) = h.stage.crc_zero_range()?;
    let mut buf = data[..size].to_vec();
    let end = (off + len).min(buf.len());
    buf[off..end].fill(0);
    Some(crc32fast::hash(&buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic(stage: u8, size: u32, total: usize) -> Vec<u8> {
        let mut v = vec![0xAAu8; total];
        v[0] = b'C';
        v[1] = stage;
        v[2..4].copy_from_slice(&1888u16.to_be_bytes());
        v[4..8].fill(0);
        v[8..0xC].copy_from_slice(&0x1234u32.to_be_bytes());
        v[0xC..0x10].copy_from_slice(&size.to_be_bytes());
        v
    }

    #[test]
    fn parses_fields() {
        let d = synthetic(b'E', 64, 80);
        let h = Header::parse(&d).unwrap();
        assert_eq!(h.stage, Stage::Ce);
        assert_eq!(h.stage.name(), "CE");
        assert_eq!(h.version, 1888);
        assert_eq!(h.entry, 0x1234);
        assert_eq!(h.size, 64);
        assert_eq!(h.salt, [0xAA; 16]);
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(Header::parse(b"CE"), Err(Error::Truncated { what: "bootloader header" }));
        let mut d = synthetic(b'E', 64, 64);
        d[0] = b'X';
        assert_eq!(Header::parse(&d), Err(Error::BadMagic));
        d[0] = b'C';
        d[1] = b'Z';
        assert_eq!(Header::parse(&d), Err(Error::BadMagic));
    }

    #[test]
    fn crc_truncates_and_zero_fills() {
        let d = synthetic(b'E', 64, 80);
        let mut expect = d[..64].to_vec();
        expect[0x10..0x20].fill(0);
        assert_eq!(bls_crc32(&d), Some(crc32fast::hash(&expect)));
        // Trailing bytes and the salt do not influence the result.
        let mut d2 = d.clone();
        d2[0x10] = 0x55;
        d2[70] = 0x11;
        assert_eq!(bls_crc32(&d2), bls_crc32(&d));
        // Shorter than declared size.
        assert_eq!(bls_crc32(&d[..60]), None);
    }
}
