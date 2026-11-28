//! The D3D9 constant table (`D3DXSHADER_CONSTANTTABLE`) embedded in a shader
//! container, big-endian. All offsets are relative to the start of the table
//! (its `Size` field).

use crate::{err, Result};

/// Register file a constant lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterSet {
    Bool,
    Int4,
    Float4,
    Sampler,
}

impl RegisterSet {
    fn from_u16(v: u16) -> Option<Self> {
        Some(match v {
            0 => Self::Bool,
            1 => Self::Int4,
            2 => Self::Float4,
            3 => Self::Sampler,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int4 => "int4",
            Self::Float4 => "float4",
            Self::Sampler => "sampler",
        }
    }

    /// The register letter used by the disassembler.
    pub fn prefix(self) -> char {
        match self {
            Self::Bool => 'b',
            Self::Int4 => 'i',
            Self::Float4 => 'c',
            Self::Sampler => 's',
        }
    }
}

/// `D3DXSHADER_TYPEINFO`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeInfo {
    pub class: u16,
    pub ty: u16,
    pub rows: u16,
    pub columns: u16,
    pub elements: u16,
    pub struct_members: u16,
}

impl TypeInfo {
    pub fn class_name(&self) -> String {
        const N: [&str; 6] = ["scalar", "vector", "matrix_rows", "matrix_columns", "object", "struct"];
        N.get(self.class as usize).map_or_else(|| format!("class{}", self.class), |s| s.to_string())
    }

    pub fn type_name(&self) -> String {
        const N: [&str; 17] = [
            "void", "bool", "int", "float", "string", "texture", "texture1d", "texture2d", "texture3d",
            "texturecube", "sampler", "sampler1d", "sampler2d", "sampler3d", "samplercube", "pixelshader",
            "vertexshader",
        ];
        N.get(self.ty as usize).map_or_else(|| format!("type{}", self.ty), |s| s.to_string())
    }
}

/// `D3DXSHADER_CONSTANTINFO`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Constant {
    pub name: String,
    pub set: RegisterSet,
    pub index: u16,
    pub count: u16,
    pub ty: TypeInfo,
    /// Offset of the default value inside the table, 0 if none.
    pub default_offset: u32,
}

impl Constant {
    /// Name of register `reg` of this constant: `Name` for a single register,
    /// `Name[k]` for the k-th register of an array or matrix.
    pub fn register_name(&self, reg: u32) -> Option<String> {
        let first = u32::from(self.index);
        if reg < first || reg >= first + u32::from(self.count.max(1)) {
            return None;
        }
        Some(if self.count > 1 { format!("{}[{}]", self.name, reg - first) } else { self.name.clone() })
    }
}

/// A parsed constant table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ctab {
    pub creator: String,
    pub version: u32,
    pub flags: u32,
    /// Shader target, e.g. `vs_3_0`.
    pub target: String,
    pub constants: Vec<Constant>,
}

fn be32(b: &[u8], o: usize) -> Result<u32> {
    match b.get(o..o + 4) {
        Some(s) => Ok(u32::from_be_bytes(s.try_into().unwrap())),
        None => err(format!("CTAB: read at {o:#x} outside the table ({:#x} bytes)", b.len())),
    }
}

fn be16(b: &[u8], o: usize) -> Result<u16> {
    match b.get(o..o + 2) {
        Some(s) => Ok(u16::from_be_bytes(s.try_into().unwrap())),
        None => err(format!("CTAB: read at {o:#x} outside the table ({:#x} bytes)", b.len())),
    }
}

fn cstr(b: &[u8], o: usize) -> Result<String> {
    let Some(rest) = b.get(o..) else { return err(format!("CTAB: string at {o:#x} outside the table")) };
    let Some(n) = rest.iter().position(|&c| c == 0) else { return err(format!("CTAB: unterminated string at {o:#x}")) };
    match std::str::from_utf8(&rest[..n]) {
        Ok(s) => Ok(s.to_string()),
        Err(_) => err(format!("CTAB: string at {o:#x} is not UTF-8")),
    }
}

impl Ctab {
    /// Parses a table; `b` starts at its `Size` field (28 for the header).
    pub fn parse(b: &[u8]) -> Result<Ctab> {
        let size = be32(b, 0)?;
        if size != 28 {
            return err(format!("CTAB: header size {size}, expected 28"));
        }
        let creator = cstr(b, be32(b, 4)? as usize)?;
        let version = be32(b, 8)?;
        let n = be32(b, 12)? as usize;
        let info = be32(b, 16)? as usize;
        let flags = be32(b, 20)?;
        let target = cstr(b, be32(b, 24)? as usize)?;
        let mut constants = Vec::new();
        for i in 0..n {
            let o = info + 20 * i;
            let name = cstr(b, be32(b, o)? as usize)?;
            let set_raw = be16(b, o + 4)?;
            let Some(set) = RegisterSet::from_u16(set_raw) else {
                return err(format!("CTAB: constant {name}: unknown register set {set_raw}"));
            };
            let t = be32(b, o + 12)? as usize;
            let ty = TypeInfo {
                class: be16(b, t)?,
                ty: be16(b, t + 2)?,
                rows: be16(b, t + 4)?,
                columns: be16(b, t + 6)?,
                elements: be16(b, t + 8)?,
                struct_members: be16(b, t + 10)?,
            };
            constants.push(Constant {
                name,
                set,
                index: be16(b, o + 6)?,
                count: be16(b, o + 8)?,
                ty,
                default_offset: be32(b, o + 16)?,
            });
        }
        Ok(Ctab { creator, version, flags, target, constants })
    }

    /// The name of register `reg` of `set`, if the table declares one.
    pub fn name_of(&self, set: RegisterSet, reg: u32) -> Option<String> {
        self.constants.iter().filter(|c| c.set == set).find_map(|c| c.register_name(reg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table with one float4 constant `M` of 4 registers from c4, hand-built.
    pub(crate) fn sample() -> Vec<u8> {
        let mut w: Vec<u32> = vec![
            28, 0x3c, 0xfffe0300, 1, 28, 0x10, 0x44, // header: size, creator, version, n, info, flags, target
            0x34, 0x0002_0004, 0x0004_0000, 0x40, 0, // constant: name, set|index, count|0, type, default
            0x4d00_0000, // "M\0.."
            0x0003_0003, 0x0004_0004, 0x0001_0000, 0, // type: matrix_columns float 4x4, 1 element
            0x6e6f_0000, // creator "no"
            0x7673_5f33, 0x5f30_0000, // "vs_3_0"
        ];
        // Patch offsets: header 28, constant at 28..48, name at 48, type at 52..68,
        // creator at 68, target at 72.
        w[1] = 68;
        w[6] = 72;
        w[7] = 48;
        w[10] = 52;
        w.iter().flat_map(|x| x.to_be_bytes()).collect()
    }

    #[test]
    fn parses_hand_built_table() {
        let t = Ctab::parse(&sample()).unwrap();
        assert_eq!(t.creator, "no");
        assert_eq!(t.target, "vs_3_0");
        assert_eq!(t.constants.len(), 1);
        let c = &t.constants[0];
        assert_eq!((c.name.as_str(), c.set, c.index, c.count), ("M", RegisterSet::Float4, 4, 4));
        assert_eq!(c.ty.class_name(), "matrix_columns");
        assert_eq!(t.name_of(RegisterSet::Float4, 6).as_deref(), Some("M[2]"));
        assert_eq!(t.name_of(RegisterSet::Float4, 8), None);
        assert_eq!(t.name_of(RegisterSet::Bool, 4), None);
    }

    #[test]
    fn rejects_truncated_table() {
        let b = sample();
        assert!(Ctab::parse(&b[..40]).is_err());
        assert!(Ctab::parse(&[]).is_err());
    }
}
