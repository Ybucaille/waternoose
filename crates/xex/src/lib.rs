//! Parsers for Xbox 360 container formats.
//!
//! * [`stfs`]: STFS packages (`PIRS`, `LIVE`, `CON `), including hash-chain
//!   and signature verification.
//! * [`bootloader`]: the CB/CC/CD/CE/CF/CG bootloader header.
//! * [`xex2`]: XEX2 executables (headers, decryption, decompression, PE image).
//!
//! All parsers work on in-memory byte slices and never copy file contents
//! beyond what verification needs.

#![allow(clippy::chunks_exact_to_as_chunks)] // keeps older toolchains building

pub mod bootloader;
pub mod stfs;
pub mod xex2;

use std::fmt;

/// Errors returned by the parsers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The buffer ended before a structure could be read.
    Truncated { what: &'static str },
    /// The magic bytes are not the expected ones.
    BadMagic,
    /// A field holds a value the parser rejects.
    Invalid(String),
    /// A valid but not yet handled variant of the format.
    Unsupported(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Truncated { what } => write!(f, "truncated data while reading {what}"),
            Error::BadMagic => write!(f, "unexpected magic"),
            Error::Invalid(s) => write!(f, "invalid data: {s}"),
            Error::Unsupported(s) => write!(f, "unsupported: {s}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn be16(d: &[u8], o: usize) -> u16 {
    u16::from_be_bytes(d[o..o + 2].try_into().unwrap())
}
pub(crate) fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(d[o..o + 4].try_into().unwrap())
}
pub(crate) fn be64(d: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(d[o..o + 8].try_into().unwrap())
}
pub(crate) fn le24(d: &[u8], o: usize) -> u32 {
    u32::from(d[o]) | u32::from(d[o + 1]) << 8 | u32::from(d[o + 2]) << 16
}
pub(crate) fn be24(d: &[u8], o: usize) -> u32 {
    u32::from(d[o]) << 16 | u32::from(d[o + 1]) << 8 | u32::from(d[o + 2])
}
