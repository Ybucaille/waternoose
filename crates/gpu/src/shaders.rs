//! The 17 translated shaders: `S<n>.spv` + `S<n>.meta` (written by `run`, format in `docs/shaders.md`
//! section 5), plus `index.txt` (`<n> <container address> <VS|PS>` per line). Loaded into
//! `VkShaderModule`s at device creation and keyed by the guest address of their container.

use ash::vk;
use std::collections::HashMap;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Pixel,
}

/// One `vertex_attr` line of a `.meta`: Vulkan input `location`, the declaration element it takes its
/// format from (`usage`, when the container lists it), the fetch constant it reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VertexAttr {
    pub location: u32,
    pub instr: u32,
    pub fetch_constant: u32,
    pub dest: String,
    pub swizzle: String,
    pub patch: Option<u32>,
    pub usage: Option<u32>,
}

/// One `sampler` line: the image is at binding `texture_binding`, the sampler at `sampler_binding`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SamplerUse {
    pub texture_binding: u32,
    pub sampler_binding: u32,
    pub fetch_constant: u32,
    pub dimension: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    pub stage: Stage,
    pub registers: u32,
    /// `(register, CTAB name)`.
    pub float_constants: Vec<(u32, String)>,
    pub vertex_attrs: Vec<VertexAttr>,
    pub samplers: Vec<SamplerUse>,
}

fn kv<'a>(tokens: &[&'a str], key: &str) -> Option<&'a str> {
    tokens.iter().find_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

fn num(s: &str) -> Option<u32> {
    s.strip_prefix("0x").map_or_else(|| s.parse().ok(), |h| u32::from_str_radix(h, 16).ok())
}

impl Meta {
    pub fn parse(text: &str) -> Result<Meta, String> {
        let mut m = Meta { stage: Stage::Vertex, registers: 0, float_constants: Vec::new(), vertex_attrs: Vec::new(), samplers: Vec::new() };
        let mut have_stage = false;
        for line in text.lines() {
            let t: Vec<&str> = line.split_whitespace().collect();
            let Some(&head) = t.first() else { continue };
            let need = |key: &str| kv(&t, key).and_then(num).ok_or_else(|| format!("meta: no {key} in {line:?}"));
            match head {
                "stage" => {
                    m.stage = match t.get(1).copied() {
                        Some("VS") => Stage::Vertex,
                        Some("PS") => Stage::Pixel,
                        s => return Err(format!("meta: stage {s:?}")),
                    };
                    have_stage = true;
                }
                "registers" => m.registers = t.get(1).and_then(|s| s.parse().ok()).ok_or("meta: registers")?,
                "float_constant" => {
                    let reg = t.get(1).and_then(|s| s.strip_prefix('c')).and_then(|s| s.parse().ok()).ok_or("meta: float_constant")?;
                    m.float_constants.push((reg, t.get(2).copied().unwrap_or("").to_string()));
                }
                "vertex_attr" => m.vertex_attrs.push(VertexAttr {
                    location: need("location")?,
                    instr: need("instr")?,
                    fetch_constant: need("fetch_constant")?,
                    dest: kv(&t, "dest").unwrap_or("").to_string(),
                    swizzle: kv(&t, "swizzle").unwrap_or("").to_string(),
                    patch: kv(&t, "patch").and_then(num),
                    usage: kv(&t, "usage").and_then(num),
                }),
                "sampler" => m.samplers.push(SamplerUse {
                    texture_binding: need("texture_binding")?,
                    sampler_binding: need("sampler_binding")?,
                    fetch_constant: need("fetch_constant")?,
                    dimension: kv(&t, "dimension").unwrap_or("").to_string(),
                    name: kv(&t, "name").unwrap_or("").to_string(),
                }),
                _ => {}
            }
        }
        if !have_stage {
            return Err("meta: no stage line".into());
        }
        Ok(m)
    }
}

/// A shader loaded on the device.
pub struct Shader {
    /// `S<n>`.
    pub index: u32,
    /// Guest address of its container.
    pub address: u32,
    pub module: vk::ShaderModule,
    pub meta: Meta,
}

/// Reads `index.txt` and the `S<n>` files of `dir` into shader modules, keyed by container address.
pub fn load(device: &ash::Device, dir: &Path) -> Result<HashMap<u32, Shader>, String> {
    let index = std::fs::read_to_string(dir.join("index.txt")).map_err(|e| format!("{}/index.txt: {e}", dir.display()))?;
    let mut out = HashMap::new();
    for line in index.lines().filter(|l| !l.trim().is_empty()) {
        let t: Vec<&str> = line.split_whitespace().collect();
        let (Some(n), Some(addr)) = (t.first().and_then(|s| s.parse::<u32>().ok()), t.get(1).and_then(|s| num(s))) else {
            return Err(format!("index.txt: bad line {line:?}"));
        };
        let spv = std::fs::read(dir.join(format!("S{n}.spv"))).map_err(|e| format!("S{n}.spv: {e}"))?;
        if spv.len() % 4 != 0 || spv.is_empty() {
            return Err(format!("S{n}.spv: bad size {}", spv.len()));
        }
        let words: Vec<u32> = spv.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
        let text = std::fs::read_to_string(dir.join(format!("S{n}.meta"))).map_err(|e| format!("S{n}.meta: {e}"))?;
        let meta = Meta::parse(&text).map_err(|e| format!("S{n}: {e}"))?;
        // SAFETY: valid device and SPIR-V words.
        let module = unsafe { device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None) }
            .map_err(|e| format!("S{n}: vkCreateShaderModule {e:?}"))?;
        out.insert(addr, Shader { index: n, address: addr, module, meta });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_meta() {
        let m = Meta::parse(
            "stage VS\nregisters 2\nfloat_constant c0 mWorldViewProj[0]\nfloat_constant c1 mWorldViewProj[1]\nbool_constants none\n\
             vertex_attr location=1 instr=4 fetch_constant=95 dest=r0 swizzle=xy__ patch=0x305004 usage=5 format=from_draw\n\
             export position gl_Position\n",
        )
        .unwrap();
        assert_eq!(m.stage, Stage::Vertex);
        assert_eq!(m.registers, 2);
        assert_eq!(m.float_constants, vec![(0, "mWorldViewProj[0]".into()), (1, "mWorldViewProj[1]".into())]);
        let a = &m.vertex_attrs[0];
        assert_eq!((a.location, a.instr, a.fetch_constant, a.patch, a.usage), (1, 4, 95, Some(0x305004), Some(5)));
        assert_eq!(a.swizzle, "xy__");
    }

    #[test]
    fn parse_pixel_meta() {
        let m = Meta::parse("stage PS\nregisters 10\nsampler texture_binding=17 sampler_binding=33 fetch_constant=1 dimension=D2 name=GlwTex1\n").unwrap();
        assert_eq!(m.stage, Stage::Pixel);
        assert_eq!(m.samplers[0].texture_binding, 17);
        assert_eq!(m.samplers[0].name, "GlwTex1");
        assert!(Meta::parse("registers 1\n").is_err());
    }
}
