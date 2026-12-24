//! The 17 translated shaders: `S<n>.spv` + `S<n>.meta` (written by `run`, format in `docs/shaders.md`
//! section 5), plus `index.txt` (`<n> <container address> <VS|PS>` per line). Loaded into
//! `VkShaderModule`s at device creation and keyed by the guest address of their container.

use crate::layout::{self, ShaderObjects};
use ash::vk;
use std::path::Path;

/// Version of the runtime shader translation; the on-disk cache (`<shader dir>/rt-v<N>/`) is keyed by microcode
/// hash only, so bump this whenever `xenos` translates differently to drop stale SPIR-V.
pub const RT_CACHE_VERSION: u32 = 10;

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
    /// Stride in dwords written in the fetch instruction (absent from older caches).
    pub stride: Option<u32>,
    /// Dword offset written in the fetch instruction (absent: 0).
    pub offset: u32,
    /// Slot of a fetch the shader reads from the vertex data buffer (indexed with a computed register): no vertex input.
    pub indexed: Option<u32>,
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
    /// Shared, so that a draw can hold them without copying.
    pub vertex_attrs: std::sync::Arc<Vec<VertexAttr>>,
    pub samplers: std::sync::Arc<Vec<SamplerUse>>,
}

fn kv<'a>(tokens: &[&'a str], key: &str) -> Option<&'a str> {
    tokens.iter().find_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

fn num(s: &str) -> Option<u32> {
    s.strip_prefix("0x").map_or_else(|| s.parse().ok(), |h| u32::from_str_radix(h, 16).ok())
}

impl Meta {
    pub fn parse(text: &str) -> Result<Meta, String> {
        let mut m = Meta { stage: Stage::Vertex, registers: 0, float_constants: Vec::new(), vertex_attrs: Default::default(), samplers: Default::default() };
        let mut have_stage = false;
        let (mut vertex_attrs, mut samplers) = (Vec::new(), Vec::new());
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
                "vertex_attr" => vertex_attrs.push(VertexAttr {
                    location: need("location")?,
                    instr: need("instr")?,
                    fetch_constant: need("fetch_constant")?,
                    dest: kv(&t, "dest").unwrap_or("").to_string(),
                    swizzle: kv(&t, "swizzle").unwrap_or("").to_string(),
                    patch: kv(&t, "patch").and_then(num),
                    usage: kv(&t, "usage").and_then(num),
                    stride: kv(&t, "stride").and_then(num),
                    offset: kv(&t, "offset").and_then(num).unwrap_or(0),
                    indexed: kv(&t, "indexed").and_then(num),
                }),
                "sampler" => samplers.push(SamplerUse {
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
        m.vertex_attrs = vertex_attrs.into();
        m.samplers = samplers.into();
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
    /// Content hash, naming the shader in pipeline keys: of the microcode for a run-time translation (the name of
    /// its `<id>.spv`), else of the SPIR-V words.
    pub id: u64,
    /// Shared, so that a draw can hold it while it changes the images.
    pub meta: std::sync::Arc<Meta>,
    /// Whether it exports `gl_FragDepth` (a pixel shader that does not and writes no colour target has no effect).
    pub writes_depth: bool,
}

/// Whether SPIR-V `words` decorate a variable `BuiltIn FragDepth`.
fn spv_writes_depth(words: &[u32]) -> bool {
    let mut i = 5;
    while i < words.len() {
        let (n, op) = ((words[i] >> 16) as usize, words[i] & 0xFFFF);
        if n == 0 {
            return false;
        }
        // OpDecorate target, Decoration BuiltIn (11), FragDepth (22)
        if op == 71 && n >= 4 && words[i + 2] == 11 && words[i + 3] == 22 {
            return true;
        }
        i += n;
    }
    false
}

/// Reads `index.txt` and the `S<n>` files of `dir` into shader modules, keyed by container address.
pub(crate) fn load(device: &ash::Device, dir: &Path) -> Result<crate::geom::FxMap<u32, Shader>, String> {
    let index = std::fs::read_to_string(dir.join("index.txt")).map_err(|e| format!("{}/index.txt: {e}", dir.display()))?;
    let mut out = crate::geom::FxMap::default();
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
        out.insert(addr, Shader { index: n, address: addr, module, id: fnv_words(&words), meta: meta.into(), writes_depth: spv_writes_depth(&words) });
    }
    Ok(out)
}

fn fnv_words(words: &[u32]) -> u64 {
    words.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &w| (h ^ u64::from(w)).wrapping_mul(0x0000_0100_0000_01b3))
}

fn read_words(ea: u32, n: usize) -> Option<Vec<u32>> {
    Some(runtime::mem::try_read_bytes(ea, 4 * n)?.as_chunks::<4>().0.iter().map(|c| u32::from_be_bytes(*c)).collect())
}

/// The guest words a shader object was read from, and what came of them: while they are the same, so is the shader,
/// and reading them again in one system call is far cheaper than finding it anew at the first bind of every frame.
#[derive(Default)]
pub(crate) struct Seen {
    ranges: Vec<(u32, usize)>,
    bytes: Vec<u8>,
    shader: Option<u32>,
}

impl Seen {
    fn add(&mut self, ea: u32, words: &[u32]) {
        self.ranges.push((ea, 4 * words.len()));
        self.bytes.extend(words.iter().flat_map(|w| w.to_be_bytes()));
    }

    fn unchanged(&self) -> bool {
        let mut now = vec![0; self.bytes.len()];
        runtime::mem::try_read_ranges(&self.ranges, &mut now) && now == self.bytes
    }
}

/// What a shader object of the D3D runtime keeps (XDK 21173; the creators are inlined in the game, so the
/// objects are read when they are bound): the type word (`6` vertex, `7` pixel) and the microcode, copied into
/// GPU memory, at +0x20 (vertex) or +0x18 (pixel). A pixel shader object also holds its container's header,
/// state and info blocks (not the constant table) from +0x28, which give the literal and code sizes; a vertex
/// shader object keeps nothing of its container, so its code length comes from its control flow and its info
/// block is left empty.
struct ObjectShader {
    kind: xenos::ShaderKind,
    info: Vec<u32>,
    literals: Vec<u32>,
    ucode: Vec<u32>,
}

fn read_object(obj: u32, seen: &mut Seen) -> Option<ObjectShader> {
    match read_object_checked(obj, seen) {
        Ok(o) => Some(o),
        Err(why) => {
            crate::native::warn_once(&format!("read_object {obj:#x}: {why}"));
            None
        }
    }
}

fn read_noted(ea: u32, n: usize, seen: &mut Seen) -> Result<Vec<u32>, String> {
    let words = read_words(ea, n).ok_or_else(|| format!("unmapped read of {n} words at {ea:#x}"))?;
    seen.add(ea, &words);
    Ok(words)
}

/// An object of XDK 2135: the virtual part of its container is in the object, the microcode in GPU memory.
fn read_container_object(obj: u32, [ps_container, ps_code, vs_container, vs_code]: [u32; 4], seen: &mut Seen) -> Result<ObjectShader, String> {
    let mut rd = |ea: u32, n: usize| read_noted(ea, n, seen);
    let (kind, at, code) = if rd(obj + ps_container, 1)?[0] == xenos::container::MAGIC_PS_2135 {
        (xenos::ShaderKind::Pixel, obj + ps_container, obj + ps_code)
    } else if rd(obj + vs_container, 1)?[0] == xenos::container::MAGIC_VS_2135 {
        (xenos::ShaderKind::Vertex, obj + vs_container, obj + vs_code)
    } else {
        return Err("not a shader object (no container magic)".into());
    };
    let head = rd(at, 3)?;
    let (virtual_size, code_size) = (head[1] as usize, head[2] as usize);
    if virtual_size % 4 != 0 || code_size % 4 != 0 || virtual_size > 0x1_0000 || code_size > 0x1_0000 {
        return Err(format!("bad container sizes {virtual_size:#x} + {code_size:#x}"));
    }
    let mut words = rd(at, virtual_size / 4)?;
    let code_at = rd(code, 1)?[0];
    words.extend(rd(code_at, code_size / 4)?);
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    let c = xenos::container::parse(&bytes).map_err(|e| e.to_string())?;
    Ok(ObjectShader { kind, info: c.info, literals: c.literals, ucode: c.ucode })
}

fn read_object_checked(obj: u32, seen: &mut Seen) -> Result<ObjectShader, String> {
    if let ShaderObjects::Container { ps_container, ps_code, vs_container, vs_code } = layout::current().shader_objects {
        return read_container_object(obj, [ps_container, ps_code, vs_container, vs_code], seen);
    }
    let mut rd = |ea: u32, n: usize| read_noted(ea, n, seen);
    match rd(obj, 1)?[0] {
        7 => {
            let head = rd(obj + 0x28, 9)?;
            let (magic, ucode_offset, info_off) = (head[0], head[1] as usize, head[6] as usize);
            if magic != xenos::container::MAGIC_PS || info_off + 8 > ucode_offset || ucode_offset > 0x400 {
                return Err(format!("bad pixel header (magic/ucode_offset/info_off), words {head:08x?}"));
            }
            let info = rd(obj + 0x28 + info_off as u32, (ucode_offset - info_off) / 4)?;
            let (lit, code) = (info[0] as usize, info[1] as usize);
            if code == 0 || code % 12 != 0 || lit % 16 != 0 || lit + code > 0x1_0000 {
                return Err(format!("bad sizes lit={lit:#x} code={code:#x}, header {head:08x?}, info {info:08x?}"));
            }
            let data_at = rd(obj + 0x18, 1)?[0];
            let data = rd(data_at, (lit + code) / 4)?;
            Ok(ObjectShader { kind: xenos::ShaderKind::Pixel, info, literals: data[..lit / 4].to_vec(), ucode: data[lit / 4..].to_vec() })
        }
        6 => {
            let ptr = rd(obj + 0x20, 1)?[0];
            // the code is as long as its control flow says; read the largest window that is mapped
            let window = [0x1000usize, 0x800, 0x400, 0x200, 0x100, 0x80]
                .into_iter()
                .find_map(|n| read_words(ptr, n))
                .ok_or_else(|| format!("vertex code at {ptr:#x} unmapped"))?;
            let (lit, n) = xenos::ucode::locate_vertex_microcode(&window).ok_or("vertex microcode not located")?;
            // What follows the code in the window decides nothing.
            seen.add(ptr, &window[..lit + n]);
            Ok(ObjectShader {
                kind: xenos::ShaderKind::Vertex,
                info: vec![4 * lit as u32, 4 * n as u32],
                literals: window[..lit].to_vec(),
                ucode: window[lit..lit + n].to_vec(),
            })
        }
        t => Err(format!("not a shader object (type word {t:#x})")),
    }
}

impl crate::vk::Gpu {
    /// A shader created at run time (Far Cry 3 builds its shaders from its data files): the object `obj` is
    /// read ([`read_object`]) and its microcode translated (or read back from the disk cache, keyed by the hash of
    /// the code) into a module. Returns the address the shader is registered under (the first object seen with
    /// the same code, so that copies share one module and one pipeline). `None` when `obj` is not a shader object
    /// or its code does not translate (reported once).
    pub fn runtime_shader(&mut self, obj: u32) -> Option<u32> {
        if let Some(s) = self.rt_seen.get(&obj).filter(|s| s.unchanged()) {
            return s.shader;
        }
        let mut seen = Seen::default();
        let o = read_object(obj, &mut seen)?;
        let shader = self.translated_shader(obj, o);
        seen.shader = shader;
        self.rt_seen.insert(obj, seen);
        shader
    }

    fn translated_shader(&mut self, obj: u32, o: ObjectShader) -> Option<u32> {
        let key = fnv_words(&[&[o.kind as u32][..], &o.info, &o.literals, &o.ucode].concat());
        if let Some(&canonical) = self.rt_shaders.get(&key) {
            return (canonical != 0).then_some(canonical); // 0: failed before
        }
        let index = 0x1_0000 + self.rt_shaders.len() as u32;
        match self.translate_runtime(&o, key, index, obj) {
            Ok(shader) => {
                eprintln!("[gpu] shader S{index} ({}) translated from the object at {obj:#x} (key {key:016x})", o.kind.name());
                self.shaders.insert(obj, shader);
                self.rt_shaders.insert(key, obj);
                Some(obj)
            }
            Err(e) => {
                crate::native::warn_once(&format!("shader object {obj:#x} ({}): {e}", o.kind.name()));
                self.rt_shaders.insert(key, 0);
                None
            }
        }
    }

    fn translate_runtime(&self, o: &ObjectShader, key: u64, index: u32, addr: u32) -> Result<Shader, String> {
        let cached = self.rt_dir.as_ref().map(|d| (d.join(format!("{key:016x}.spv")), d.join(format!("{key:016x}.meta"))));
        // Diagnostic: WN_RT_GLSL_DIR=<dir> retranslates and writes `<key>.glsl` (with the source instructions).
        let glsl_dir = std::env::var_os("WN_RT_GLSL_DIR").map(std::path::PathBuf::from);
        // Diagnostic: WN_RT_GLSL_OVERRIDE=<dir> compiles `<dir>/<key>.glsl`, when present, in place of the translation.
        let over = std::env::var_os("WN_RT_GLSL_OVERRIDE")
            .and_then(|d| std::fs::read_to_string(std::path::Path::new(&d).join(format!("{key:016x}.glsl"))).ok());
        if let Some(glsl) = over {
            let words = xenos::spirv::glsl_to_spirv(&glsl, o.kind).map_err(|e| e.to_string())?;
            let meta_text = {
                let p = xenos::ucode::Program::decode(&o.ucode, o.kind).map_err(|e| e.to_string())?;
                let ctab = xenos::ctab::Ctab { creator: String::new(), version: 0, flags: 0, target: String::new(), constants: Vec::new() };
                xenos::glsl::translate_parts(o.kind, &p, &ctab, &o.literals, &o.info).map_err(|e| e.to_string())?.meta
            };
            return self.shader_from_words(&words, &meta_text, key, index, addr);
        }
        let from_disk = cached.as_ref().filter(|_| glsl_dir.is_none()).and_then(|(spv, meta)| Some((std::fs::read(spv).ok()?, std::fs::read_to_string(meta).ok()?)));
        let (spv, meta_text) = match from_disk {
            Some(x) => x,
            None => {
                let p = xenos::ucode::Program::decode(&o.ucode, o.kind).map_err(|e| e.to_string())?;
                let ctab = xenos::ctab::Ctab { creator: String::new(), version: 0, flags: 0, target: String::new(), constants: Vec::new() };
                let t = xenos::glsl::translate_parts(o.kind, &p, &ctab, &o.literals, &o.info).map_err(|e| e.to_string())?;
                if let Some(d) = &glsl_dir {
                    let _ = std::fs::create_dir_all(d);
                    let _ = std::fs::write(d.join(format!("{key:016x}.glsl")), &t.glsl);
                }
                let words = xenos::spirv::glsl_to_spirv(&t.glsl, o.kind).map_err(|e| e.to_string())?;
                let spv = xenos::spirv::spirv_bytes(&words);
                if let Some((spv_path, meta_path)) = &cached {
                    if let Some(dir) = spv_path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    // the `.meta` goes last: a half-written pair is never read back
                    let _ = std::fs::write(spv_path, &spv).and_then(|()| std::fs::write(meta_path, &t.meta));
                }
                (spv, t.meta)
            }
        };
        if spv.len() % 4 != 0 || spv.is_empty() {
            return Err(format!("cached SPIR-V of {} bytes", spv.len()));
        }
        let words: Vec<u32> = spv.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
        self.shader_from_words(&words, &meta_text, key, index, addr)
    }

    fn shader_from_words(&self, words: &[u32], meta_text: &str, id: u64, index: u32, addr: u32) -> Result<Shader, String> {
        let meta = Meta::parse(meta_text)?;
        // SAFETY: valid device and SPIR-V words.
        let module = unsafe { self.device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(words), None) }
            .map_err(|e| format!("vkCreateShaderModule {e:?}"))?;
        Ok(Shader { index, address: addr, module, id, meta: meta.into(), writes_depth: spv_writes_depth(words) })
    }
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

#[cfg(test)]
mod seen_tests {
    use super::*;
    use runtime::mem;

    #[test]
    fn a_shader_object_is_the_same_while_its_words_are() {
        mem::init().unwrap();
        let p = mem::sys_alloc(0x100, 0x1000);
        mem::w32(p, 6);
        mem::w32(p + 0x40, 0x1234);
        let mut seen = Seen::default();
        read_noted(p, 1, &mut seen).unwrap();
        read_noted(p + 0x40, 2, &mut seen).unwrap();
        assert!(seen.unchanged());
        mem::w32(p + 8, 1);
        assert!(seen.unchanged(), "a word that was not read");
        mem::w32(p + 0x44, 1);
        assert!(!seen.unchanged());
    }
}
