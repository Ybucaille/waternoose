//! Xenos (the Xbox 360 GPU): shader container, D3D9 constant table, microcode
//! decoder and disassembler.
//!
//! No I/O and no GPU API: everything works on byte slices and instruction words.
//! The layout of the XDK shader container and the GLSL/SPIR-V translation are documented in
//! `docs/shaders.md`.

pub mod container;
pub mod ctab;
pub mod disasm;
pub mod glsl;
pub mod spirv;
pub mod ucode;

use std::fmt;

/// Vertex or pixel shader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderKind {
    Vertex,
    Pixel,
}

impl ShaderKind {
    pub fn name(self) -> &'static str {
        match self {
            ShaderKind::Vertex => "VS",
            ShaderKind::Pixel => "PS",
        }
    }
}

/// A parse or decode failure: malformed container or constant table, or a word
/// of microcode that has no defined meaning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error(msg.into()))
}
