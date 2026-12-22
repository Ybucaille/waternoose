//! GLSL 450 emission from decoded Xenos microcode, and the shader metadata.
//! The rules are in `docs/shaders.md` §4 and §5.
//!
//! The generated source is meant for `naga`'s GLSL front end (see `spirv.rs`):
//! one `main`, one `vec4` variable per temporary register, every instruction in
//! its own block so that the two halves of an ALU instruction read their
//! sources before either one writes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use crate::container::Container;
use crate::ctab::{Ctab, RegisterSet};
use crate::disasm;
use crate::ucode::*;
use crate::{err, Result, ShaderKind};

/// First binding of the sampled images (`16 + fetch constant`).
pub const TEXTURE_BINDING_BASE: u32 = 16;
/// First binding of the samplers (`32 + fetch constant`): naga's GLSL front end
/// has no combined image samplers, so image and sampler are two bindings.
pub const SAMPLER_BINDING_BASE: u32 = 32;
/// Binding of the float constants uniform block of vertex shaders.
pub const VS_CONSTANTS_BINDING: u32 = 0;
/// Binding of the float constants uniform block of pixel shaders.
pub const PS_CONSTANTS_BINDING: u32 = 1;
/// Binding of the boolean and loop constants block, shared by both stages: 10 `uvec4` (40 words) copied from the
/// device's register shadows 0x4900.. and 0x4908... Words 0-7: booleans (bit `i % 32` of word `i / 32`), 8-39: loop
/// constants (count bits 0-7, start 8-15, signed step 16-23). The indices of the microcode address the whole
/// array: a vertex shader uses booleans 0-127 and loops 0-15, a pixel shader 128-255 and 16-31.
pub const BOOL_LOOP_BINDING: u32 = 2;
/// First word of the per-texture-slot sampling words in the block above (`bl[10..14]`, words 40-55, one per
/// fetch constant): bits `2k..2k+2` the signedness of component `k` of the sampled value as the shader sees it
/// (after the view's swizzle; 0 unsigned = unchanged, 2 biased = `2x - 1`, 3 PWL gamma to linear; 1, signed, is done
/// by the view's SNORM format), bits 8-13 the signed exponent adjust (the result is scaled by `2^n`).
pub const TEXTURE_WORDS_BASE: u32 = 40;
/// Sampling-word flag: the texel is the 7e3 encoding (2_10_10_10_FLOAT) of the float sampled, read as unorm.
pub const TEXTURE_FLOAT_BITS: u32 = 1 << 14;
/// Binding of the read-only storage buffer (`uint[]`, the draw's upload ring) that indexed vertex fetches read.
pub const VERTEX_DATA_BINDING: u32 = 3;
/// `uvec4` of `bl[]` holding the screen-space transform of a vertex shader, as float bits: xy the scale minus one, zw
/// the offset (all zero: none). Used when `PA_CL_VTE_CNTL` turns the viewport transform off and positions are pixels.
pub const SCREEN_WORDS: u32 = 14;
/// First `uvec4` of `bl[]` holding the per-fetch words of the indexed vertex fetches (`bl[15 + k]`, `k` = the `indexed=`
/// slot of the `vertex_attr` line): x byte address of element 0 of the stream in the buffer, y stride in bytes, z number of
/// whole vertices available, w the declaration element's `ty` (bits 0-5 format, 0x100 signed, 0x200 integer). The `uvec4`
/// after the last slot holds the vertex bias in x: the guest index of vertex 0 of the draw, added to `r0.x`.
pub const INDEXED_WORDS_BASE: u32 = 15;
/// Most indexed fetches in one vertex shader.
pub const MAX_INDEXED_FETCHES: u32 = 16;

/// The result of translating one shader.
#[derive(Clone, Debug)]
pub struct Translation {
    pub kind: ShaderKind,
    /// The GLSL 450 source (entry point `main`).
    pub glsl: String,
    /// The `S<n>.meta` text.
    pub meta: String,
    /// Interpolators written by a vertex shader (`layout(location = i) out`).
    pub interpolators_written: BTreeSet<u32>,
    /// Interpolators a pixel shader takes as input (`layout(location = i) in`).
    pub interpolators_read: BTreeSet<u32>,
}

/// The GLSL vector comparison function of a comparison operator.
fn glsl_cmp(op: &str) -> &'static str {
    match op {
        "==" => "equal",
        ">" => "greaterThan",
        ">=" => "greaterThanEqual",
        _ => "notEqual",
    }
}

fn unsupported<T>(what: impl std::fmt::Display) -> Result<T> {
    err(format!("unsupported: {what}"))
}

/// Translates a parsed container and its decoded program.
pub fn translate(c: &Container, p: &Program) -> Result<Translation> {
    translate_parts(c.kind, p, &c.ctab, &c.literals, &c.info)
}

/// Like [`translate`], from the parts of a container.
pub fn translate_parts(kind: ShaderKind, p: &Program, ctab: &Ctab, literals: &[u32], info: &[u32]) -> Result<Translation> {
    let mut g = Gen::new(kind, ctab, literals);
    g.program(p)?;
    g.finish(info)
}

struct VertexAttr {
    location: u32,
    instr: usize,
    fetch_constant: u32,
    dest: u32,
    swizzle: String,
    /// Stride of the fetch instruction, in dwords (0: left to the draw).
    stride: u32,
    /// Dword offset of the fetch instruction inside the vertex.
    offset: i32,
    /// Slot of an indexed fetch (its index is a computed register, not the vertex number): read explicitly from the
    /// vertex data buffer instead of a vertex attribute.
    indexed: Option<u32>,
}

struct Gen<'a> {
    kind: ShaderKind,
    ctab: &'a Ctab,
    literals: &'a [u32],
    body: String,
    max_reg: i32,
    float_consts: BTreeSet<u32>,
    literal_consts: BTreeSet<u32>,
    samplers: BTreeMap<u32, Dimension>,
    attrs: Vec<VertexAttr>,
    /// Written component mask of each interpolator (VS) and colour (PS).
    interp_out: BTreeMap<u32, u8>,
    color_out: BTreeMap<u32, u8>,
    position_written: bool,
    depth_written: bool,
    /// Fetch constant of the last full vertex fetch (what a mini fetch reuses).
    last_full_fetch: Option<u32>,
    last_full_stride: u32,
    /// Index group (`vix<g>` variable) of the last full fetch when it is indexed.
    last_full_group: Option<u32>,
    index_groups: u32,
    indexed_slots: u32,
    /// Instruction addresses (of the program) that may write `r0.x`, and whether the program loops.
    r0x_writers: Vec<usize>,
    has_loop: bool,
    uses_lod_state: bool,
    point_size_written: bool,
    /// Boolean and loop constants read (indices, per stage).
    bool_consts: BTreeSet<u32>,
    loop_consts: BTreeSet<u32>,
    /// A register is addressed relative to `aL`: registers live in an array.
    rel_regs: bool,
}

/// GLSL of the indexed vertex fetches: little-endian reads of the byte-swapped stream copy in `vfb` and the decoding of
/// the declaration element's format the way a Vulkan vertex attribute would (missing components 0, 0, 0, 1).
const INDEXED_FETCH_GLSL: &str = r#"uint wnb(uint a) { return (vfb[a >> 2u] >> ((a & 3u) * 8u)) & 255u; }
uint wnh(uint a) { return wnb(a) | (wnb(a + 1u) << 8u); }
uint wnw(uint a) { return wnh(a) | (wnh(a + 2u) << 16u); }
float wnc(uint v, uint bits, bool sg, bool it) {
    if (sg) {
        int s = int(v << (32u - bits)) >> (32u - bits);
        return it ? float(s) : max(float(s) / float((1u << (bits - 1u)) - 1u), -1.0);
    }
    return it ? float(v) : float(v) / float((1u << bits) - 1u);
}
vec4 wnfetch(uint ix, uvec4 p) {
    if (ix >= p.z) return vec4(0.0);
    uint a = p.x + ix * p.y;
    uint fmt = p.w & 63u;
    bool sg = (p.w & 256u) != 0u;
    bool it = (p.w & 512u) != 0u;
    vec4 r = vec4(0.0, 0.0, 0.0, 1.0);
    if (fmt == 6u) {
        for (uint k = 0u; k < 4u; k++) r[k] = wnc(wnb(a + k), 8u, sg, it);
    } else if (fmt == 7u) {
        uint w = wnw(a);
        r = vec4(wnc(w & 1023u, 10u, sg, it), wnc((w >> 10u) & 1023u, 10u, sg, it), wnc((w >> 20u) & 1023u, 10u, sg, it), wnc(w >> 30u, 2u, sg, it));
    } else if (fmt == 25u || fmt == 26u) {
        uint n = fmt == 25u ? 2u : 4u;
        for (uint k = 0u; k < n; k++) r[k] = wnc(wnh(a + 2u * k), 16u, sg, it);
    } else if (fmt == 31u) {
        r = vec4(unpackHalf2x16(wnw(a)), 0.0, 1.0);
    } else if (fmt == 32u) {
        r = vec4(unpackHalf2x16(wnw(a)), unpackHalf2x16(wnw(a + 4u)));
    } else if (fmt == 36u || fmt == 37u || fmt == 38u || fmt == 57u) {
        uint n = fmt == 36u ? 1u : (fmt == 37u ? 2u : (fmt == 57u ? 3u : 4u));
        for (uint k = 0u; k < n; k++) r[k] = uintBitsToFloat(wnw(a + 4u * k));
    } else {
        return vec4(0.0);
    }
    return r;
}
"#;

fn comp_ch(k: usize) -> char {
    ['x', 'y', 'z', 'w'][k]
}

fn mask_text(mask: u8) -> String {
    (0..4).filter(|k| mask >> k & 1 != 0).map(comp_ch).collect()
}

fn float_lit(v: f32) -> String {
    if v.is_finite() {
        format!("{v:?}")
    } else {
        format!("uintBitsToFloat({:#x}u)", v.to_bits())
    }
}

/// Helper functions of the generated source; each is emitted only when used.
/// A helper may only use the ones before it.
pub(crate) const HELPERS: &[(&str, &str)] = &[
    // Texture fetch constant sampling word (see `TEXTURE_WORDS_BASE`): the Xenos PWL gamma curve (four linear
    // segments with breakpoints 64, 96 and 192 of 255, slopes 1/4, 1/2, 1, 2; not sRGB), bias and exponent.
    ("texfix", "float texpwl(float g) {\n    if (g < 0.25) return g * 0.25;\n    if (g < 0.375) return g * 0.5 - 0.0625;\n    if (g < 0.75) return g - 0.25;\n    return g * 2.0 - 1.0;\n}\nfloat texfix1(float v, uint m) {\n    if (m == 2u) return v * 2.0 - 1.0;\n    if (m == 3u) return texpwl(v);\n    return v;\n}\nfloat to7e3(float x) {\n    x = x > 0.0 ? min(x, 31.875) : 0.0;\n    if (x < 0.25) return floor(x * 512.0 + 0.5) / 1023.0;\n    return float(((floatBitsToUint(x) + 0x8000u) >> 16) - 15872u) / 1023.0;\n}\nvec4 texfix(vec4 v, uint w) {\n    if (w == 0u) return v;\n    if ((w & 0x4000u) != 0u) v = vec4(to7e3(v.x), to7e3(v.y), to7e3(v.z), floor(clamp(v.w, 0.0, 1.0) * 3.0 + 0.5) / 3.0);\n    v = vec4(texfix1(v.x, w & 3u), texfix1(v.y, (w >> 2) & 3u), texfix1(v.z, (w >> 4) & 3u), texfix1(v.w, (w >> 6) & 3u));\n    int e = (int((w >> 8) & 63u) << 26) >> 26;\n    return e != 0 ? v * exp2(float(e)) : v;\n}"),
    // Shader Model 3 multiply: 0 * x is 0 even when x is infinite or NaN.
    ("lmul1", "float lmul1(float a, float b) { return (a == 0.0 || b == 0.0) ? 0.0 : a * b; }"),
    ("lmul4", "vec4 lmul4(vec4 a, vec4 b) { return vec4(lmul1(a.x, b.x), lmul1(a.y, b.y), lmul1(a.z, b.z), lmul1(a.w, b.w)); }"),
    ("dp4x", "float dp4x(vec4 a, vec4 b) { return ((lmul1(a.x, b.x) + lmul1(a.y, b.y)) + lmul1(a.z, b.z)) + lmul1(a.w, b.w); }"),
    ("dp3x", "float dp3x(vec4 a, vec4 b) { return (lmul1(a.x, b.x) + lmul1(a.y, b.y)) + lmul1(a.z, b.z); }"),
    ("dp2x", "float dp2x(vec4 a, vec4 b) { return lmul1(a.x, b.x) + lmul1(a.y, b.y); }"),
    // cube: the face coordinates of the direction (x, y, z) = (b.y, b.x, b.z); the result is
    // (tc, sc, 2 * major axis, face) with the faces ordered +x, -x, +y, -y, +z, -z.
    // cube fetch: (s, t, face) as produced from the cubev result (s and t in 1..2) to the direction to sample;
    // the inverse of cubev (Xenia's spirv_shader_translator_fetch.cc, kCube).
    ("cubedir", "vec3 cubedir(vec3 c) {\n    float sc = c.x * 2.0 - 3.0;\n    float tc = c.y * 2.0 - 3.0;\n    int f = int(clamp(c.z, 0.0, 5.0));\n    bool neg = (f & 1) != 0;\n    float sg = neg ? -1.0 : 1.0;\n    int axis = f >> 1;\n    if (axis == 0) return vec3(sg, -tc, neg ? sc : -sc);\n    if (axis == 1) return vec3(sc, sg, neg ? -tc : tc);\n    return vec3(neg ? -sc : sc, -tc, sg);\n}"),
    ("cubev", "vec4 cubev(vec4 a, vec4 b) {\n    vec3 p = vec3(b.y, b.x, b.z);\n    vec3 q = abs(p);\n    if (q.z >= q.x && q.z >= q.y) return vec4(-p.y, p.z < 0.0 ? -p.x : p.x, 2.0 * p.z, p.z < 0.0 ? 5.0 : 4.0);\n    if (q.y >= q.x) return vec4(p.y < 0.0 ? -p.z : p.z, p.x, 2.0 * p.y, p.y < 0.0 ? 3.0 : 2.0);\n    return vec4(-p.y, p.x < 0.0 ? p.z : -p.z, 2.0 * p.x, p.x < 0.0 ? 1.0 : 0.0);\n}"),
    // max/min as `a op b ? a : b`: the Shader Model 3 NaN behaviour.
    ("vmax", "vec4 vmax(vec4 a, vec4 b) { return vec4(a.x >= b.x ? a.x : b.x, a.y >= b.y ? a.y : b.y, a.z >= b.z ? a.z : b.z, a.w >= b.w ? a.w : b.w); }"),
    ("vmin", "vec4 vmin(vec4 a, vec4 b) { return vec4(a.x < b.x ? a.x : b.x, a.y < b.y ? a.y : b.y, a.z < b.z ? a.z : b.z, a.w < b.w ? a.w : b.w); }"),
    ("vseq", "vec4 vseq(vec4 a, vec4 b) { return vec4(a.x == b.x ? 1.0 : 0.0, a.y == b.y ? 1.0 : 0.0, a.z == b.z ? 1.0 : 0.0, a.w == b.w ? 1.0 : 0.0); }"),
    ("vsgt", "vec4 vsgt(vec4 a, vec4 b) { return vec4(a.x > b.x ? 1.0 : 0.0, a.y > b.y ? 1.0 : 0.0, a.z > b.z ? 1.0 : 0.0, a.w > b.w ? 1.0 : 0.0); }"),
    ("vsge", "vec4 vsge(vec4 a, vec4 b) { return vec4(a.x >= b.x ? 1.0 : 0.0, a.y >= b.y ? 1.0 : 0.0, a.z >= b.z ? 1.0 : 0.0, a.w >= b.w ? 1.0 : 0.0); }"),
    ("vsne", "vec4 vsne(vec4 a, vec4 b) { return vec4(a.x != b.x ? 1.0 : 0.0, a.y != b.y ? 1.0 : 0.0, a.z != b.z ? 1.0 : 0.0, a.w != b.w ? 1.0 : 0.0); }"),
    ("vcndeq", "vec4 vcndeq(vec4 a, vec4 b, vec4 c) { return vec4(a.x == 0.0 ? b.x : c.x, a.y == 0.0 ? b.y : c.y, a.z == 0.0 ? b.z : c.z, a.w == 0.0 ? b.w : c.w); }"),
    ("vcndge", "vec4 vcndge(vec4 a, vec4 b, vec4 c) { return vec4(a.x >= 0.0 ? b.x : c.x, a.y >= 0.0 ? b.y : c.y, a.z >= 0.0 ? b.z : c.z, a.w >= 0.0 ? b.w : c.w); }"),
    ("vcndgt", "vec4 vcndgt(vec4 a, vec4 b, vec4 c) { return vec4(a.x > 0.0 ? b.x : c.x, a.y > 0.0 ? b.y : c.y, a.z > 0.0 ? b.z : c.z, a.w > 0.0 ? b.w : c.w); }"),
    // Reciprocal and reciprocal square root: clamped to +-FLT_MAX (`c`) or
    // infinities flushed to +-0 (`f`).
    ("clampinf", "float clampinf(float r) { return isinf(r) ? (r > 0.0 ? 3.4028235e38 : -3.4028235e38) : r; }"),
    ("flushinf", "float flushinf(float r) { return isinf(r) ? (r > 0.0 ? 0.0 : -0.0) : r; }"),
    ("logclamp", "float logclamp(float r) { return (isinf(r) && r < 0.0) ? -3.4028235e38 : r; }"),
    // muls_prev2: the product of `a` and `ps`, or -FLT_MAX unless both are finite and `b` is positive.
    (
        "mulsprev2",
        "float mulsprev2(float a, float b, float ps) { return (ps != -3.4028235e38 && -abs(ps) >= -3.4028235e38 && -abs(b) >= -3.4028235e38 && b > 0.0) ? lmul1(a, ps) : -3.4028235e38; }",
    ),
];

impl<'a> Gen<'a> {
    fn new(kind: ShaderKind, ctab: &'a Ctab, literals: &'a [u32]) -> Gen<'a> {
        Gen {
            kind,
            ctab,
            literals,
            body: String::new(),
            max_reg: -1,
            float_consts: BTreeSet::new(),
            literal_consts: BTreeSet::new(),
            samplers: BTreeMap::new(),
            attrs: Vec::new(),
            interp_out: BTreeMap::new(),
            color_out: BTreeMap::new(),
            position_written: false,
            depth_written: false,
            last_full_fetch: None,
            last_full_stride: 0,
            last_full_group: None,
            index_groups: 0,
            indexed_slots: 0,
            r0x_writers: Vec::new(),
            has_loop: false,
            uses_lod_state: false,
            point_size_written: false,
            bool_consts: BTreeSet::new(),
            loop_consts: BTreeSet::new(),
            rel_regs: false,
        }
    }

    /// A GLSL `bool` expression reading boolean constant `index`.
    fn bool_const(&mut self, index: u32) -> Result<String> {
        if index >= 256 {
            return unsupported("boolean constant index above 255");
        }
        self.bool_consts.insert(index);
        let w = index >> 5;
        Ok(format!("((bl[{}].{} >> {}u) & 1u) != 0u", w >> 2, comp_ch((w & 3) as usize), index & 31))
    }

    /// A GLSL `uint` expression reading loop constant `id`.
    fn loop_const(&mut self, id: u32) -> Result<String> {
        if id >= 32 {
            return unsupported("loop constant index above 31");
        }
        self.loop_consts.insert(id);
        let w = 8 + id;
        Ok(format!("bl[{}].{}", w >> 2, comp_ch((w & 3) as usize)))
    }

    fn literal_count(&self) -> u32 {
        (self.literals.len() / 4) as u32
    }

    fn reg(&mut self, n: u32) -> String {
        self.max_reg = self.max_reg.max(n as i32);
        format!("r{n}")
    }

    fn const_ref(&mut self, n: u32) -> String {
        if n >= 256 - self.literal_count() {
            self.literal_consts.insert(n);
            format!("c{n}")
        } else {
            self.float_consts.insert(n);
            format!("fc[{n}]")
        }
    }

    /// The vec4 an operand reads, before the swizzle and the modifiers.
    fn operand_base(&mut self, o: &Operand) -> Result<String> {
        if o.mode == IndexMode::A0 && o.file == SrcFile::Constant {
            // Skinning matrices and the like: `c[index + a0]`, a0 set by `maxas`.
            self.float_consts.insert(o.index);
            return Ok(format!("fc[clamp({} + a0, 0, 255)]", o.index));
        }
        if o.mode == IndexMode::Loop && o.file == SrcFile::Constant {
            self.float_consts.insert(o.index);
            return Ok(format!("fc[clamp({} + aL, 0, 255)]", o.index));
        }
        if o.mode == IndexMode::Loop && o.file == SrcFile::Register {
            self.rel_regs = true;
            return Ok(format!("r[clamp({} + aL, 0, 127)]", o.index));
        }
        if o.mode != IndexMode::Absolute {
            return unsupported(format!(
                "relative {} addressing ({})",
                if o.file == SrcFile::Register { "register" } else { "constant" },
                if o.mode == IndexMode::A0 { "a0" } else { "aL" }
            ));
        }
        Ok(match o.file {
            SrcFile::Register => self.reg(o.index),
            SrcFile::Constant => self.const_ref(o.index),
        })
    }

    /// The whole operand as a vec4 with its literal swizzle: absolute value
    /// first, then negation.
    fn vec_operand(&mut self, o: &Operand) -> Result<String> {
        let base = self.operand_base(o)?;
        let base = if o.abs { format!("abs({base})") } else { base };
        let swz: String = o.comps.iter().map(|c| c.ch()).collect();
        Ok(format!("({}{base}.{swz})", if o.negate { "-" } else { "" }))
    }

    /// Component `k` of a scalar operand, as a float.
    fn scalar_operand(&mut self, o: &Operand, k: usize) -> Result<String> {
        let base = self.operand_base(o)?;
        let e = format!("{base}.{}", o.comps[k].ch());
        let e = if o.abs { format!("abs({e})") } else { e };
        Ok(format!("({}{e})", if o.negate { "-" } else { "" }))
    }

    fn line(&mut self, s: impl AsRef<str>) {
        self.body.push_str("    ");
        self.body.push_str(s.as_ref());
        self.body.push('\n');
    }

    /// Finds the instructions that may write `r0.x` (a vertex shader starts with the vertex number there).
    fn scan_r0x_writers(&mut self, p: &Program) {
        self.has_loop = p.cf.iter().any(|c| matches!(c.op, CfOp::LoopStart { .. }));
        let kind = self.kind;
        let writes = |r: &AluResult| r.target == Target::Register && r.mask & 1 != 0 && (r.index == 0 || r.mode != IndexMode::Absolute);
        for (i, ins) in p.instrs.iter().enumerate() {
            let w = match ins {
                Some(Instr::Alu(a)) => {
                    (!a.vector_is_default_nop(kind) && a.vector_result(kind).map_or(true, |r| writes(&r)))
                        || (!a.scalar_is_default_nop(kind) && a.scalar_result(kind).map_or(true, |r| writes(&r)))
                }
                Some(Instr::VertexFetch(v)) => (v.dest == 0 || v.dest_rel) && matches!(v.dest_swizzle[0], FetchDest::Comp(_)),
                Some(Instr::TextureFetch(t)) => (t.dest == 0 || t.dest_rel) && matches!(t.dest_swizzle[0], FetchDest::Comp(_)),
                None => false,
            };
            if w {
                self.r0x_writers.push(i);
            }
        }
    }

    fn program(&mut self, p: &Program) -> Result<()> {
        if self.kind == ShaderKind::Vertex {
            self.scan_r0x_writers(p);
        }
        // Forward jumps are lowered to a pending target: `jmp` holds the control-flow index being skipped to
        // (0: running), every clause runs only while it is 0, and a label clears it on arrival.
        let mut targets = BTreeSet::new();
        for (i, c) in p.cf.iter().enumerate() {
            if let CfOp::Jump { address, .. } = c.op {
                if address as usize <= i || address as usize > p.cf.len() {
                    return unsupported("backward or out of range jump");
                }
                targets.insert(address as usize);
            }
        }
        let jumps = !targets.is_empty();
        // Open loops: (control-flow index of the `loop`, loop id, index the skip jumps to).
        let mut loops: Vec<(usize, u32)> = Vec::new();
        for (i, c) in p.cf.iter().enumerate() {
            if targets.contains(&i) {
                self.line(format!("if (jmp == {i}) jmp = 0;"));
            }
            match c.op {
                CfOp::Nop | CfOp::Alloc { .. } => {}
                CfOp::Jump { address, cond } => {
                    let when = match cond {
                        JumpCond::Always => "true".to_string(),
                        JumpCond::Predicate { condition } => (if condition { "p0" } else { "!p0" }).to_string(),
                        JumpCond::Bool { index, condition } => {
                            let b = self.bool_const(index)?;
                            if condition { format!("({b})") } else { format!("!({b})") }
                        }
                    };
                    self.line(format!("if (jmp == 0 && {when}) jmp = {address};"));
                }
                CfOp::LoopStart { address, loop_id, .. } => {
                    // The loop runs `count` times, `aL` going from `start` by `step`; `address` is where it
                    // jumps when the count is 0, i.e. just past the matching `endloop`.
                    let lv = self.loop_const(loop_id)?;
                    let depth = loops.len();
                    loops.push((i, address));
                    let count = if jumps { format!("(jmp == 0 ? int({lv} & 255u) : 0)") } else { format!("int({lv} & 255u)") };
                    self.line(format!("for (int lc{depth} = {count}, aL{depth} = int(({lv} >> 8) & 255u), ls{depth} = (int({lv} >> 16) << 24) >> 24; lc{depth} > 0; lc{depth}--, aL{depth} += ls{depth}) {{"));
                    self.line(format!("int aL = aL{depth};"));
                }
                CfOp::LoopEnd { loop_id, predicated_break, condition, .. } => {
                    let Some((start, _)) = loops.pop() else { return unsupported("endloop without loop") };
                    if !matches!(p.cf[start].op, CfOp::LoopStart { loop_id: l, .. } if l == loop_id) {
                        return unsupported("mismatched loop and endloop");
                    }
                    if predicated_break {
                        self.line(format!("if ({}p0) break;", if condition { "" } else { "!" }));
                    }
                    self.line("}");
                }
                CfOp::Exec(e) => {
                    let mut guards = Vec::new();
                    if jumps {
                        guards.push("jmp == 0".to_string());
                    }
                    match e.cond {
                        ExecCond::Always => {}
                        ExecCond::Predicate { condition } => guards.push((if condition { "p0" } else { "!p0" }).to_string()),
                        ExecCond::Bool { index, condition } => {
                            let b = self.bool_const(index)?;
                            guards.push(if condition { format!("({b})") } else { format!("!({b})") });
                        }
                    }
                    let open = !guards.is_empty();
                    if open {
                        self.line(format!("if ({}) {{", guards.join(" && ")));
                    }
                    for k in 0..e.count {
                        let a = (e.address + k) as usize;
                        let Some(Some(ins)) = p.instrs.get(a) else { return err(format!("cf {i}: no instruction at {a}")) };
                        self.instruction(a, ins)?;
                    }
                    if e.end && (jumps || !loops.is_empty()) {
                        self.line("return;");
                    }
                    if open {
                        self.line("}");
                    }
                    if e.end && !jumps && !open && loops.is_empty() {
                        break;
                    }
                }
                _ => return unsupported(format!("control flow {}", c.kind_name())),
            }
        }
        if !loops.is_empty() {
            return unsupported("loop without endloop");
        }
        Ok(())
    }

    fn instruction(&mut self, index: usize, ins: &Instr) -> Result<()> {
        let text = match ins {
            Instr::Alu(a) => disasm::alu_lines(a, self.kind, Some(self.ctab)).join("  "),
            Instr::VertexFetch(v) => disasm::vertex_fetch_text(v),
            Instr::TextureFetch(t) => disasm::texture_fetch_text(t, Some(self.ctab)),
        };
        self.line(format!("// [{index}] {}", text.replace("*/", "").replace("/*", "")));
        match ins {
            Instr::Alu(a) => self.alu(a),
            Instr::VertexFetch(v) => self.vertex_fetch(index, v),
            Instr::TextureFetch(t) => self.texture_fetch(t),
        }
    }

    // -----------------------------------------------------------------
    // Fetches
    // -----------------------------------------------------------------

    /// Writes the components of `src` (a vec4 expression) to a register
    /// following a fetch destination swizzle.
    fn fetch_store(&mut self, dest: u32, rel: bool, swz: &[FetchDest; 4], src: &str, indent: &str) -> Result<()> {
        if rel {
            return unsupported("relative fetch destination");
        }
        let r = self.reg(dest);
        for (k, d) in swz.iter().enumerate() {
            let v = match d {
                FetchDest::Keep => continue,
                FetchDest::Comp(Sw::Zero) => "0.0".to_string(),
                FetchDest::Comp(Sw::One) => "1.0".to_string(),
                FetchDest::Comp(c) => format!("{src}.{}", c.ch()),
            };
            self.line(format!("{indent}{r}.{} = {v};", comp_ch(k)));
        }
        Ok(())
    }

    /// A full vertex fetch is indexed when its index is not the vertex number: another register, or `r0.x` after
    /// something may have rewritten it (anything earlier in the program, or anything at all in a loop).
    fn fetch_is_indexed(&self, index: usize, v: &VertexFetch) -> bool {
        v.src_rel || v.src != 0 || v.src_comp != Sw::X || self.r0x_writers.iter().any(|&w| w < index || self.has_loop)
    }

    fn vertex_fetch(&mut self, index: usize, v: &VertexFetch) -> Result<()> {
        if v.predicated {
            return unsupported("predicated vfetch");
        }
        // A mini fetch reads the vertex of the previous full fetch (same fetch constant, same stride).
        let fetch_constant = if v.is_mini {
            match self.last_full_fetch {
                Some(c) => c,
                None => return unsupported("vfetch_mini before any full fetch"),
            }
        } else {
            self.last_full_fetch = Some(v.fetch_constant);
            self.last_full_stride = v.stride;
            self.last_full_group = None;
            if self.fetch_is_indexed(index, v) {
                if v.src_rel {
                    return unsupported("relative vfetch index");
                }
                // The index is captured now: the destination may overwrite the register before a mini fetch.
                let g = self.index_groups;
                self.index_groups += 1;
                self.last_full_group = Some(g);
                let src = self.reg(v.src);
                let x = format!("{src}.{}", v.src_comp.ch());
                let f = if v.index_rounded { format!("floor({x} + 0.5)") } else { format!("floor({x})") };
                self.line(format!("{{ float fi = {f}; vix{g} = fi > 0.0 ? uint(min(fi, 4294967040.0)) : 0u; }}"));
            }
            v.fetch_constant
        };
        let location = self.attrs.len() as u32;
        let swizzle: String = v
            .dest_swizzle
            .iter()
            .map(|d| match d {
                FetchDest::Keep => '_',
                FetchDest::Comp(c) => c.ch(),
            })
            .collect();
        let indexed = self.last_full_group.map(|_| self.indexed_slots);
        self.attrs.push(VertexAttr { location, instr: index, fetch_constant, dest: v.dest, swizzle, stride: self.last_full_stride, offset: v.offset, indexed });
        if let (Some(k), Some(g)) = (indexed, self.last_full_group) {
            if k >= MAX_INDEXED_FETCHES {
                return unsupported("too many indexed vertex fetches");
            }
            self.indexed_slots += 1;
            self.line(format!("vec4 vf{k} = wnfetch(vix{g}, bl[{}]);", INDEXED_WORDS_BASE + k));
            return self.fetch_store(v.dest, v.dest_rel, &v.dest_swizzle, &format!("vf{k}"), "");
        }
        self.fetch_store(v.dest, v.dest_rel, &v.dest_swizzle, &format!("vin_{location}"), "")
    }

    fn texture_fetch(&mut self, t: &TextureFetch) -> Result<()> {
        if matches!(t.op, TexOp::SetLod | TexOp::SetGradientsH | TexOp::SetGradientsV) {
            if t.src_rel {
                return unsupported("relative fetch source");
            }
            // The LOD and the gradients are state of the shader, read by later fetches that ask for them.
            self.uses_lod_state = true;
            let src = self.reg(t.src);
            let c = |k: usize| format!("{src}.{}", t.src_swizzle[k].ch());
            self.open_block(t.predicated, t.pred_condition);
            match t.op {
                TexOp::SetLod => self.line(format!("  tex_lod = {};", c(0))),
                TexOp::SetGradientsH => self.line(format!("  tex_gh = vec3({}, {}, {});", c(0), c(1), c(2))),
                _ => self.line(format!("  tex_gv = vec3({}, {}, {});", c(0), c(1), c(2))),
            }
            self.line("}");
            return Ok(());
        }
        if t.op != TexOp::Fetch && t.op != TexOp::Weights {
            return unsupported(format!("texture fetch operation {:?}", t.op));
        }
        if t.dimension == Dimension::Cube && t.op == TexOp::Weights {
            return unsupported("cube map filter weights");
        }
        if t.unnormalized {
            return unsupported("unnormalized texture coordinates");
        }
        if t.src_rel {
            return unsupported("relative fetch source");
        }
        if let Some(d) = self.samplers.insert(t.fetch_constant, t.dimension) {
            if d != t.dimension {
                return unsupported(format!("fetch constant {} sampled with two dimensions", t.fetch_constant));
            }
        }
        let n = t.dimension.components() as usize;
        let src = self.reg(t.src);
        let coords: Vec<String> = t.src_swizzle[..n].iter().map(|c| format!("{src}.{}", c.ch())).collect();
        let cube = t.dimension == Dimension::Cube;
        let coord = if n == 1 { coords[0].clone() } else { format!("vec{n}({})", coords.join(", ")) };
        let sampler = if cube { format!("samplerCube(tex{}, smp{})", t.fetch_constant, t.fetch_constant) } else { format!("sampler{}D(tex{}, smp{})", n, t.fetch_constant, t.fetch_constant) };
        let size = if cube { String::new() } else if n == 1 { format!("float(textureSize({sampler}, 0))") } else { format!("vec{n}(textureSize({sampler}, 0))") };
        if t.op == TexOp::Weights {
            // The bilinear filter weights of the coordinate: the fraction of its position between texel centres.
            self.open_block(t.predicated, t.pred_condition);
            self.line("  vec4 tx = vec4(0.0);");
            self.line(format!("  tx.{} = fract({coord} * {size} - 0.5);", &"xyz"[..n]));
            self.fetch_store(t.dest, t.dest_rel, &t.dest_swizzle, "tx", "  ")?;
            self.line("}");
            return Ok(());
        }
        // Offsets are in texels.
        let coord = if cube {
            // Only the face index takes an offset (Xenia).
            let c = if t.offset[2] != 0.0 { format!("({coord} + vec3(0.0, 0.0, {}))", float_lit(t.offset[2])) } else { coord };
            format!("cubedir({c})")
        } else if t.offset[..n].iter().any(|&o| o != 0.0) {
            let off: Vec<String> = t.offset[..n].iter().map(|&o| float_lit(o)).collect();
            let off = if n == 1 { off[0].clone() } else { format!("vec{n}({})", off.join(", ")) };
            format!("({coord} + {off} / {size})")
        } else {
            coord
        };
        let bias = float_lit(t.lod_bias);
        let sample = if t.use_register_gradients {
            self.uses_lod_state = true;
            let sw = &"xyz"[..n];
            format!("textureGrad({sampler}, {coord}, tex_gh.{sw}, tex_gv.{sw})")
        } else if t.use_register_lod {
            self.uses_lod_state = true;
            format!("textureLod({sampler}, {coord}, tex_lod + {bias})")
        } else if self.kind == ShaderKind::Vertex || !t.use_computed_lod {
            format!("textureLod({sampler}, {coord}, {bias})")
        } else if t.lod_bias != 0.0 {
            format!("texture({sampler}, {coord}, {})", float_lit(t.lod_bias))
        } else {
            format!("texture({sampler}, {coord})")
        };
        self.open_block(t.predicated, t.pred_condition);
        // Only the 16 slots with a descriptor binding have a sampling word.
        if t.fetch_constant < 16 {
            self.line(format!("  vec4 tx = texfix({sample}, bl[{}].{});", (TEXTURE_WORDS_BASE + t.fetch_constant) >> 2, comp_ch(((TEXTURE_WORDS_BASE + t.fetch_constant) & 3) as usize)));
        } else {
            self.line(format!("  vec4 tx = {sample};"));
        }
        self.fetch_store(t.dest, t.dest_rel, &t.dest_swizzle, "tx", "  ")?;
        self.line("}");
        Ok(())
    }

    // -----------------------------------------------------------------
    // ALU
    // -----------------------------------------------------------------

    fn alu(&mut self, a: &Alu) -> Result<()> {
        let kind = self.kind;
        let (vnop, snop) = (a.vector_is_default_nop(kind), a.scalar_is_default_nop(kind));
        if vnop && snop {
            return Ok(());
        }
        let vres = a.vector_result(kind)?;
        let sres = a.scalar_result(kind)?;
        self.open_block(a.predicated, a.pred_condition);
        // Read every source before anything is written.
        let mut vexpr = None;
        let vkill = match a.vector_op {
            VectorOp::KillEq => Some("=="),
            VectorOp::KillGt => Some(">"),
            VectorOp::KillGe => Some(">="),
            VectorOp::KillNe => Some("!="),
            _ => None,
        };
        if !vnop && (vres.mask != 0 || vkill.is_some()) {
            let ops = a.vector_operands();
            let mut names = Vec::new();
            for (i, o) in ops.iter().enumerate() {
                let n = ["va", "vb", "vc"][i];
                let e = self.vec_operand(o)?;
                self.line(format!("  vec4 {n} = {e};"));
                names.push(n);
            }
            if let (Some(cmp), true) = (vkill, self.kind == ShaderKind::Pixel) {
                // kill_*: the pixel is discarded when any component compares true; the result is 1.0 or 0.0.
                let (x, y) = (names[0], names[1]);
                self.line(format!("  bool killed = any({}(vec4({x}), vec4({y})));", glsl_cmp(cmp)));
                self.line("  if (killed) discard;");
                vexpr = Some("vec4(killed ? 1.0 : 0.0)".to_string());
            } else {
                vexpr = Some(self.vector_expr(a.vector_op, &names)?);
            }
        }
        let mut sexpr = None;
        if !snop {
            let ops = a.scalar_operands();
            let (mut sa, mut sb) = (String::new(), String::new());
            match (ops.len(), ops.first().map(|o| o.count)) {
                (0, _) => {}
                (1, Some(2)) => {
                    sa = self.scalar_operand(&ops[0], 0)?;
                    sb = self.scalar_operand(&ops[0], 1)?;
                }
                (1, _) => sa = self.scalar_operand(&ops[0], 0)?,
                _ => {
                    sa = self.scalar_operand(&ops[0], 0)?;
                    sb = self.scalar_operand(&ops[1], 0)?;
                }
            }
            let e = self.scalar_expr(a.scalar_op, &sa, &sb)?;
            if let Some(e) = e {
                self.line(format!("  float sr = {e};"));
                sexpr = Some(());
            } else {
                // retain_prev: the result is the previous scalar result.
                self.line("  float sr = ps;");
                sexpr = Some(());
            }
        }
        if let Some(e) = vexpr {
            self.line(format!("  vec4 vr = {e};"));
            if vres.clamp {
                self.line("  vr = clamp(vr, 0.0, 1.0);");
            }
            self.store_vector(&vres)?;
        }
        if sexpr.is_some() {
            if a.scalar_op != ScalarOp::RetainPrev {
                self.line("  ps = sr;");
            }
            if sres.mask != 0 {
                if sres.clamp {
                    self.line("  sr = clamp(sr, 0.0, 1.0);");
                }
                self.store_scalar(&sres)?;
            }
        }
        self.line("}");
        Ok(())
    }

    /// Opens a block: plain, or running only when the predicate has the given value.
    fn open_block(&mut self, predicated: bool, condition: bool) {
        match (predicated, condition) {
            (false, _) => self.line("{"),
            (true, true) => self.line("if (p0) {"),
            (true, false) => self.line("if (!p0) {"),
        }
    }

    fn vector_expr(&mut self, op: VectorOp, v: &[&str]) -> Result<String> {
        let (a, b, c) = (v.first().copied().unwrap_or(""), v.get(1).copied().unwrap_or(""), v.get(2).copied().unwrap_or(""));
        Ok(match op {
            VectorOp::Add => format!("{a} + {b}"),
            VectorOp::Mul => format!("lmul4({a}, {b})"),
            VectorOp::Mad => format!("lmul4({a}, {b}) + {c}"),
            VectorOp::Max => format!("vmax({a}, {b})"),
            VectorOp::Min => format!("vmin({a}, {b})"),
            VectorOp::Seq => format!("vseq({a}, {b})"),
            VectorOp::Sgt => format!("vsgt({a}, {b})"),
            VectorOp::Sge => format!("vsge({a}, {b})"),
            VectorOp::Sne => format!("vsne({a}, {b})"),
            VectorOp::Frc => format!("fract({a})"),
            VectorOp::Trunc => format!("trunc({a})"),
            VectorOp::Floor => format!("floor({a})"),
            VectorOp::CndEq => format!("vcndeq({a}, {b}, {c})"),
            VectorOp::CndGe => format!("vcndge({a}, {b}, {c})"),
            VectorOp::CndGt => format!("vcndgt({a}, {b}, {c})"),
            VectorOp::Dp4 => format!("vec4(dp4x({a}, {b}))"),
            VectorOp::Dp3 => format!("vec4(dp3x({a}, {b}))"),
            VectorOp::Dp2Add => format!("vec4(dp2x({a}, {b}) + {c}.x)"),
            VectorOp::Cube => format!("cubev({a}, {b})"),
            VectorOp::Max4 => format!("vec4(max(max({a}.x, {a}.y), max({a}.z, {a}.w)))"),
            other => return unsupported(format!("vector opcode {}", other.name())),
        })
    }

    /// The scalar result, or `None` for `retain_prev`.
    fn scalar_expr(&mut self, op: ScalarOp, a: &str, b: &str) -> Result<Option<String>> {
        Ok(Some(match op {
            ScalarOp::Adds => format!("{a} + {b}"),
            ScalarOp::Subs => format!("{a} - {b}"),
            ScalarOp::AddsPrev => format!("{a} + ps"),
            ScalarOp::SubsPrev => format!("{a} - ps"),
            ScalarOp::Muls => format!("lmul1({a}, {b})"),
            ScalarOp::MulsPrev => format!("lmul1({a}, ps)"),
            ScalarOp::MulsPrev2 => format!("mulsprev2({a}, {b}, ps)"),
            ScalarOp::Maxs => format!("({a} >= {b} ? {a} : {b})"),
            // Sets the address register from `a` (rounded to nearest, or down for `maxasf`) and returns max(a, b).
            ScalarOp::MaxAs | ScalarOp::MaxAsf => {
                let round = if op == ScalarOp::MaxAs { format!("floor({a} + 0.5)") } else { format!("floor({a})") };
                self.line(format!("  a0 = clamp(int({round}), -256, 255);"));
                format!("({a} >= {b} ? {a} : {b})")
            }
            ScalarOp::Mins => format!("({a} < {b} ? {a} : {b})"),
            ScalarOp::Seqs => format!("({a} == 0.0 ? 1.0 : 0.0)"),
            ScalarOp::Sgts => format!("({a} > 0.0 ? 1.0 : 0.0)"),
            ScalarOp::Sges => format!("({a} >= 0.0 ? 1.0 : 0.0)"),
            ScalarOp::Snes => format!("({a} != 0.0 ? 1.0 : 0.0)"),
            ScalarOp::Frcs => format!("fract({a})"),
            ScalarOp::Truncs => format!("trunc({a})"),
            ScalarOp::Floors => format!("floor({a})"),
            ScalarOp::Exp => format!("exp2({a})"),
            ScalarOp::Log => format!("log2({a})"),
            ScalarOp::Logc => format!("logclamp(log2({a}))"),
            ScalarOp::Rcp => format!("(1.0 / {a})"),
            ScalarOp::Rcpc => format!("clampinf(1.0 / {a})"),
            ScalarOp::Rcpf => format!("flushinf(1.0 / {a})"),
            ScalarOp::Rsq => format!("inversesqrt({a})"),
            ScalarOp::Rsqc => format!("clampinf(inversesqrt({a}))"),
            ScalarOp::Rsqf => format!("flushinf(inversesqrt({a}))"),
            ScalarOp::Sqrt => format!("sqrt({a})"),
            ScalarOp::Sin => format!("sin({a})"),
            ScalarOp::Cos => format!("cos({a})"),
            ScalarOp::Mulsc0 | ScalarOp::Mulsc1 => format!("lmul1({a}, {b})"),
            ScalarOp::Addsc0 | ScalarOp::Addsc1 => format!("{a} + {b}"),
            ScalarOp::Subsc0 | ScalarOp::Subsc1 => format!("{a} - {b}"),
            ScalarOp::RetainPrev => return Ok(None),
            // Set the predicate from the comparison with zero; the result is 0.0 when it holds, 1.0 otherwise.
            ScalarOp::SetpEq | ScalarOp::SetpNe | ScalarOp::SetpGt | ScalarOp::SetpGe => {
                let cmp = match op {
                    ScalarOp::SetpEq => "==",
                    ScalarOp::SetpNe => "!=",
                    ScalarOp::SetpGt => ">",
                    _ => ">=",
                };
                self.line(format!("  p0 = {a} {cmp} 0.0;"));
                "(p0 ? 0.0 : 1.0)".to_string()
            }
            // Discard the pixel when the comparison with zero (kills_one: with one) holds; the result is 1.0 or 0.0.
            ScalarOp::KillsEq | ScalarOp::KillsGt | ScalarOp::KillsGe | ScalarOp::KillsNe | ScalarOp::KillsOne if self.kind == ShaderKind::Pixel => {
                let cond = match op {
                    ScalarOp::KillsEq => format!("{a} == 0.0"),
                    ScalarOp::KillsGt => format!("{a} > 0.0"),
                    ScalarOp::KillsGe => format!("{a} >= 0.0"),
                    ScalarOp::KillsNe => format!("{a} != 0.0"),
                    _ => format!("{a} == 1.0"),
                };
                self.line(format!("  bool skilled = {cond};"));
                self.line("  if (skilled) discard;");
                "(skilled ? 1.0 : 0.0)".to_string()
            }
            other => return unsupported(format!("scalar opcode {}", other.name())),
        }))
    }

    /// The assignable GLSL lvalue of a destination, for the components `mask`.
    fn target(&mut self, r: &AluResult, mask: u8) -> Result<String> {
        if r.mode == IndexMode::Loop && r.target == Target::Register {
            self.rel_regs = true;
            return Ok(format!("r[clamp({} + aL, 0, 127)]", r.index));
        }
        if r.mode != IndexMode::Absolute {
            return unsupported("relative register destination");
        }
        Ok(match r.target {
            Target::Register => self.reg(r.index),
            Target::Interpolator => {
                *self.interp_out.entry(r.index).or_default() |= mask;
                format!("o{}", r.index)
            }
            Target::Position => {
                self.position_written = true;
                "gl_Position".into()
            }
            Target::Color => {
                *self.color_out.entry(r.index).or_default() |= mask;
                format!("oC{}", r.index)
            }
            Target::PointSize => {
                if mask & !1 != 0 {
                    return unsupported("edge flag or kill vertex export");
                }
                self.point_size_written = true;
                "gl_PointSize".into()
            }
            Target::Depth => {
                if mask & !1 != 0 {
                    return unsupported("depth export of other components than x");
                }
                self.depth_written = true;
                "gl_FragDepth".into()
            }
            Target::ExportAddress | Target::ExportData => return unsupported("memory export"),
        })
    }

    fn store_vector(&mut self, r: &AluResult) -> Result<()> {
        let t = self.target(r, r.mask)?;
        let scalar_target = matches!(r.target, Target::PointSize | Target::Depth);
        let varying: u8 = (0..4).filter(|&k| r.mask >> k & 1 != 0 && !matches!(r.comps[k], Sw::Zero | Sw::One)).fold(0, |m, k| m | 1 << k);
        if varying != 0 {
            let m = mask_text(varying);
            if scalar_target {
                self.line(format!("  {t} = vr.{m};"));
            } else {
                self.line(format!("  {t}.{m} = vr.{m};"));
            }
        }
        for k in 0..4 {
            match r.comps[k] {
                Sw::Zero | Sw::One if r.mask >> k & 1 != 0 => {
                    let v = if r.comps[k] == Sw::One { "1.0" } else { "0.0" };
                    if scalar_target {
                        return unsupported("constant export to the point size");
                    }
                    self.line(format!("  {t}.{} = {v};", comp_ch(k)));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn store_scalar(&mut self, r: &AluResult) -> Result<()> {
        let t = self.target(r, r.mask)?;
        if matches!(r.target, Target::PointSize | Target::Depth) {
            self.line(format!("  {t} = sr;"));
            return Ok(());
        }
        for k in 0..4 {
            if r.mask >> k & 1 != 0 {
                self.line(format!("  {t}.{} = sr;", comp_ch(k)));
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------
    // Output
    // -----------------------------------------------------------------

    /// Patch words of the vertex fetches in the info block (VS only): the
    /// `info[7]` words that follow `info[9]`.
    fn fetch_patches(&self, info: &[u32]) -> Vec<Option<u32>> {
        let n = info.get(7).copied().unwrap_or(0) as usize;
        let words = if self.kind == ShaderKind::Vertex && info.len() >= 10 + n { &info[10..10 + n] } else { &[][..] };
        self.attrs.iter().map(|a| words.iter().copied().find(|w| (w & 0xfff) as usize == a.instr)).collect()
    }

    fn finish(self, info: &[u32]) -> Result<Translation> {
        let kind = self.kind;
        let ps = kind == ShaderKind::Pixel;
        // Pixel shader interpolators arrive in r0..: the mask of the info block.
        let interp_in: BTreeSet<u32> = if ps { (0..16).filter(|&i| info.get(6).copied().unwrap_or(0) >> i & 1 != 0).collect() } else { BTreeSet::new() };
        // `SQ_PROGRAM_CNTL.param_gen` (info[2] bit 18): the register `SQ_CONTEXT_MISC.param_gen_pos` (info[3] bits 8..16)
        // holds the pixel position (VPOS) instead of an interpolator.
        let param_gen: Option<u32> = (ps && info.get(2).copied().unwrap_or(0) & 0x4_0000 != 0).then(|| info.get(3).copied().unwrap_or(0) >> 8 & 0xff);
        let mut reg_count = (self.max_reg + 1) as u32;
        if let Some(&m) = interp_in.iter().next_back() {
            reg_count = reg_count.max(m + 1);
        }
        if let Some(g) = param_gen {
            reg_count = reg_count.max(g + 1);
        }
        if self.max_reg < 0 && interp_in.is_empty() {
            reg_count = 1;
        }

        let mut s = String::from("#version 450\n");
        let _ = writeln!(s, "// {} translated from Xenos microcode", kind.name());
        if !self.float_consts.is_empty() {
            let b = if ps { PS_CONSTANTS_BINDING } else { VS_CONSTANTS_BINDING };
            let _ = writeln!(s, "layout(set = 0, binding = {b}, std140) uniform FloatConstants {{ vec4 fc[256]; }};");
        }
        let screen = !ps && self.position_written;
        let bl_len = if self.indexed_slots > 0 { INDEXED_WORDS_BASE + self.indexed_slots + 1 } else if screen { SCREEN_WORDS + 1 } else { 14 };
        if !self.bool_consts.is_empty() || !self.loop_consts.is_empty() || !self.samplers.is_empty() || self.indexed_slots > 0 || screen {
            let _ = writeln!(s, "layout(set = 0, binding = {BOOL_LOOP_BINDING}, std140) uniform BoolLoopConstants {{ uvec4 bl[{bl_len}]; }};");
        }
        if self.indexed_slots > 0 {
            let _ = writeln!(s, "layout(std430, set = 0, binding = {VERTEX_DATA_BINDING}) readonly buffer VertexData {{ uint vfb[]; }};");
            s.push_str(INDEXED_FETCH_GLSL);
        }
        for &n in &self.literal_consts {
            let i = (n - (256 - self.literal_count())) as usize * 4;
            let v: Vec<String> = self.literals[i..i + 4].iter().map(|&w| float_lit(f32::from_bits(w))).collect();
            let _ = writeln!(s, "const vec4 c{n} = vec4({});", v.join(", "));
        }
        for (&t, &d) in &self.samplers {
            let ty = match d {
                Dimension::D1 => "texture1D",
                Dimension::D2 => "texture2D",
                Dimension::D3 => "texture3D",
                Dimension::Cube => "textureCube",
            };
            let _ = writeln!(s, "layout(set = 0, binding = {}) uniform {ty} tex{t};", TEXTURE_BINDING_BASE + t);
            let _ = writeln!(s, "layout(set = 0, binding = {}) uniform sampler smp{t};", SAMPLER_BINDING_BASE + t);
        }
        for a in self.attrs.iter().filter(|a| a.indexed.is_none()) {
            let _ = writeln!(s, "layout(location = {}) in vec4 vin_{};", a.location, a.location);
        }
        for &i in &interp_in {
            let _ = writeln!(s, "layout(location = {i}) in vec4 ps_in{i};");
        }
        for &i in self.interp_out.keys() {
            let _ = writeln!(s, "layout(location = {i}) out vec4 o{i};");
        }
        for &i in self.color_out.keys() {
            let _ = writeln!(s, "layout(location = {i}) out vec4 oC{i};");
        }
        // Helpers.
        let mut used: BTreeSet<usize> = BTreeSet::new();
        loop {
            let before = used.len();
            for (i, (name, _)) in HELPERS.iter().enumerate() {
                let call = format!("{name}(");
                if used.contains(&i) {
                    continue;
                }
                if self.body.contains(&call) || used.iter().any(|&j| HELPERS[j].1.contains(&call)) {
                    used.insert(i);
                }
            }
            if used.len() == before {
                break;
            }
        }
        for &i in &used {
            s.push_str(HELPERS[i].1);
            s.push('\n');
        }
        s.push_str("void main() {\n");
        if self.rel_regs {
            // Registers addressed with `aL` need an array; the plain names alias its elements.
            let _ = writeln!(s, "    vec4 r[128];\n    for (int k = 0; k < 128; k++) r[k] = vec4(0.0);");
            for i in 0..reg_count {
                let _ = writeln!(s, "#define r{i} r[{i}]");
                if interp_in.contains(&i) {
                    let _ = writeln!(s, "    r[{i}] = ps_in{i};");
                } else if param_gen == Some(i) {
                    let _ = writeln!(s, "    r[{i}] = vec4(floor(gl_FragCoord.xy), 0.0, 0.0);");
                }
            }
        }
        for i in (0..reg_count).filter(|_| !self.rel_regs) {
            if interp_in.contains(&i) {
                let _ = writeln!(s, "    vec4 r{i} = ps_in{i};");
            } else if param_gen == Some(i) {
                let _ = writeln!(s, "    vec4 r{i} = vec4(floor(gl_FragCoord.xy), 0.0, 0.0);");
            } else {
                let _ = writeln!(s, "    vec4 r{i} = vec4(0.0);");
            }
        }
        if !ps {
            if self.indexed_slots > 0 {
                let _ = writeln!(s, "    r0.x = float(gl_VertexIndex) + float(bl[{}].x);", INDEXED_WORDS_BASE + self.indexed_slots);
                for g in 0..self.index_groups {
                    let _ = writeln!(s, "    uint vix{g} = 0u;");
                }
            } else {
                s.push_str("    r0.x = float(gl_VertexIndex);\n");
            }
        }
        if self.uses_lod_state {
            s.push_str("    float tex_lod = 0.0;\n    vec3 tex_gh = vec3(0.0);\n    vec3 tex_gv = vec3(0.0);\n");
        }
        s.push_str("    float ps = 0.0;\n    bool p0 = false;\n    int jmp = 0;\n    int a0 = 0;\n    int aL = 0;\n");
        if self.position_written {
            s.push_str("    gl_Position = vec4(0.0);\n");
        }
        if self.depth_written {
            s.push_str("    gl_FragDepth = gl_FragCoord.z;\n");
        }
        for &i in self.interp_out.keys() {
            let _ = writeln!(s, "    o{i} = vec4(0.0);");
        }
        for &i in self.color_out.keys() {
            let _ = writeln!(s, "    oC{i} = vec4(0.0);");
        }
        s.push_str(&self.body);
        if screen {
            let _ = writeln!(s, "    vec4 screen = uintBitsToFloat(bl[{SCREEN_WORDS}]);");
            s.push_str("    gl_Position.xy = gl_Position.xy * (1.0 + screen.xy) + screen.zw * gl_Position.w;\n");
        }
        s.push_str("}\n");

        // Metadata.
        let mut m = String::new();
        let _ = writeln!(m, "stage {}", kind.name());
        let _ = writeln!(m, "registers {reg_count}");
        for &n in &self.float_consts {
            match self.ctab.name_of(RegisterSet::Float4, n) {
                Some(name) => {
                    let _ = writeln!(m, "float_constant c{n} {name}");
                }
                None => {
                    let _ = writeln!(m, "float_constant c{n}");
                }
            }
        }
        for &n in &self.literal_consts {
            let _ = writeln!(m, "literal_constant c{n}");
        }
        let list = |set: &BTreeSet<u32>| if set.is_empty() { "none".to_string() } else { set.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(",") };
        let _ = writeln!(m, "bool_constants {}", list(&self.bool_consts));
        let _ = writeln!(m, "loop_constants {}", list(&self.loop_consts));
        let patches = self.fetch_patches(info);
        for (a, patch) in self.attrs.iter().zip(&patches) {
            let _ = write!(
                m,
                "vertex_attr location={} instr={} fetch_constant={} dest=r{} swizzle={}",
                a.location, a.instr, a.fetch_constant, a.dest, a.swizzle
            );
            if let Some(w) = patch {
                let _ = write!(m, " patch={w:#x} usage={}", (w >> 12) & 0xf);
            }
            if a.stride != 0 {
                let _ = write!(m, " stride={}", a.stride);
            }
            if a.offset > 0 {
                let _ = write!(m, " offset={}", a.offset);
            }
            if let Some(k) = a.indexed {
                let _ = write!(m, " indexed={k}");
            }
            let _ = writeln!(m, " format=from_draw");
        }
        for (&t, &d) in &self.samplers {
            let _ = write!(m, "sampler texture_binding={} sampler_binding={} fetch_constant={t} dimension={:?}", TEXTURE_BINDING_BASE + t, SAMPLER_BINDING_BASE + t, d);
            if let Some(name) = self.ctab.name_of(RegisterSet::Sampler, t) {
                let _ = write!(m, " name={name}");
            }
            m.push('\n');
        }
        for &i in &interp_in {
            let _ = writeln!(m, "interpolator_in location={i}");
        }
        if self.position_written {
            let _ = writeln!(m, "export position gl_Position");
        }
        if self.point_size_written {
            let _ = writeln!(m, "export point_size gl_PointSize");
        }
        for (&i, &mask) in &self.interp_out {
            let _ = writeln!(m, "export interpolator location={i} mask={}", mask_text(mask));
        }
        for (&i, &mask) in &self.color_out {
            let _ = writeln!(m, "export color location={i} mask={}", mask_text(mask));
        }
        Ok(Translation {
            kind,
            glsl: s,
            meta: m,
            interpolators_written: self.interp_out.keys().copied().collect(),
            interpolators_read: interp_in,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctab::Ctab;

    fn ctab() -> Ctab {
        Ctab { creator: String::new(), version: 0, flags: 0, target: "vs_3_0".into(), constants: vec![] }
    }

    /// One source operand of a hand-built ALU instruction.
    struct Src {
        temp: bool,
        reg: u8,
        swizzle: u8,
        negate: bool,
    }

    fn src(temp: bool, reg: u8) -> Src {
        Src { temp, reg, swizzle: 0, negate: false }
    }

    /// Builds the 3 words of an ALU instruction.
    #[allow(clippy::too_many_arguments)]
    fn alu_words(vop: u32, sop: u32, export: bool, vdest: u32, vmask: u32, sdest: u32, smask: u32, srcs: [&Src; 3]) -> [u32; 3] {
        let w0 = vdest | sdest << 8 | (export as u32) << 15 | vmask << 16 | smask << 20 | sop << 26;
        let mut w1 = 0;
        let mut w2 = vop << 24;
        for (i, s) in srcs.iter().enumerate() {
            let shift = 8 * (2 - i as u32);
            w1 |= u32::from(s.swizzle) << shift | (s.negate as u32) << (26 - i as u32);
            w2 |= u32::from(s.reg) << shift | (s.temp as u32) << (31 - i as u32);
        }
        [w0, w1, w2]
    }

    /// A program of one `exece` clause holding the given ALU instructions.
    fn program(kind: ShaderKind, alus: &[[u32; 3]]) -> Program {
        let mut words = vec![1 | (alus.len() as u32) << 12, 0x2000, 0];
        for a in alus {
            words.extend_from_slice(a);
        }
        Program::decode(&words, kind).unwrap()
    }

    /// A program from control-flow instructions `(d0, d1)` (padded to whole triplets) followed by the instructions
    /// of its exec clauses, which must start at address `ceil(cfs / 2)`.
    fn cf_program(kind: ShaderKind, cfs: &[(u32, u32)], alus: &[[u32; 3]]) -> Program {
        let mut cfs = cfs.to_vec();
        if cfs.len() % 2 == 1 {
            cfs.push((0, 0));
        }
        let mut words = Vec::new();
        for pair in cfs.chunks(2) {
            let ((a0, a1), (b0, b1)) = (pair[0], pair[1]);
            words.extend_from_slice(&[a0, a1 & 0xffff | b0 << 16, b0 >> 16 | b1 << 16]);
        }
        for a in alus {
            words.extend_from_slice(a);
        }
        Program::decode(&words, kind).unwrap()
    }

    const ADD: u32 = 0;
    const CF_EXEC: u32 = 1 << 12;
    const CF_EXEC_END: u32 = 2 << 12;
    const CF_CEXEC: u32 = 3 << 12;
    const CF_LOOP: u32 = 7 << 12;
    const CF_ENDLOOP: u32 = 8 << 12;
    const CF_JUMP: u32 = 11 << 12;

    const NOP_SCALAR: u32 = 50; // retain_prev
    const NOP_VECTOR: u32 = 2; // max

    fn translate_alus(kind: ShaderKind, alus: &[[u32; 3]], lits: &[u32]) -> Result<Translation> {
        translate_parts(kind, &program(kind, alus), &ctab(), lits, &[])
    }

    /// `r1.xyz = r1 + fc[3 + aL]` as a loop body.
    fn add_indexed_alu() -> [u32; 3] {
        let mut w = alu_words(ADD, NOP_SCALAR, false, 1, 0b0111, 0, 0, [&src(false, 3), &src(true, 1), &src(true, 0)]);
        w[1] |= 1 << 31; // source 0 is addressed; bit 29 clear: with aL
        w
    }

    #[test]
    fn loop_runs_the_loop_constant_and_indexes_with_al() {
        // 0: loop i2 (skip to 3)   1: exec 1 instr at 2   2: endloop i2 (body at 1)   3: exece (no instruction)
        // cf 0: loop id 2, skip to 3; cf 1: exec, 1 instruction at address 2; cf 2: endloop id 2; cf 3: exece
        let cfs = [(3 | 2 << 16, CF_LOOP), (2 | 1 << 12, CF_EXEC), (1 | 2 << 16, CF_ENDLOOP), (2, CF_EXEC_END)];
        let p = cf_program(ShaderKind::Vertex, &cfs, &[add_indexed_alu()]);
        let t = translate_parts(ShaderKind::Vertex, &p, &ctab(), &[], &[]).unwrap();
        // loop constants start at word 8: loop 2 is word 10, in bl[2].z
        assert!(t.glsl.contains("lc0 = int(bl[2].z & 255u)"), "{}", t.glsl);
        assert!(t.glsl.contains("aL0 = int((bl[2].z >> 8) & 255u)"), "{}", t.glsl);
        assert!(t.glsl.contains("ls0 = (int(bl[2].z >> 16) << 24) >> 24"), "{}", t.glsl);
        assert!(t.glsl.contains("int aL = aL0;"), "{}", t.glsl);
        assert!(t.glsl.contains("fc[clamp(3 + aL, 0, 255)]"), "{}", t.glsl);
        assert!(t.glsl.contains("uniform BoolLoopConstants { uvec4 bl[14]; }"));
        assert!(t.meta.contains("loop_constants 2\n") && t.meta.contains("bool_constants none"), "{}", t.meta);
    }

    #[test]
    fn pixel_loops_use_the_upper_indices_and_predicated_break_ends_the_body() {
        let cfs = [(3 | 17 << 16, CF_LOOP), (2 | 1 << 12, CF_EXEC), (1 | 17 << 16 | 1 << 21, CF_ENDLOOP | 1 << 10), (2, CF_EXEC_END)];
        let p = cf_program(ShaderKind::Pixel, &cfs, &[add_indexed_alu()]);
        let t = translate_parts(ShaderKind::Pixel, &p, &ctab(), &[], &[]).unwrap();
        // pixel loop 17 is word 25, in bl[6].y
        assert!(t.glsl.contains("lc0 = int(bl[6].y & 255u)"), "{}", t.glsl);
        assert!(t.glsl.contains("if (p0) break;"), "{}", t.glsl);
    }

    #[test]
    fn nested_loops_keep_their_own_counters_and_al() {
        let cfs = [
            (5, CF_LOOP),
            (4 | 1 << 16, CF_LOOP),
            (3 | 2 << 12, CF_EXEC),
            (2 | 1 << 16, CF_ENDLOOP),
            (1, CF_ENDLOOP),
            (3, CF_EXEC_END),
        ];
        let p = cf_program(ShaderKind::Vertex, &cfs, &[add_indexed_alu(), add_indexed_alu()]);
        let t = translate_parts(ShaderKind::Vertex, &p, &ctab(), &[], &[]).unwrap();
        assert!(t.glsl.contains("lc0 =") && t.glsl.contains("lc1 =") && t.glsl.contains("int aL = aL1;"), "{}", t.glsl);
        assert_eq!(t.glsl.matches("break;").count(), 0);
        assert!(t.meta.contains("loop_constants 0,1"), "{}", t.meta);
    }

    #[test]
    fn unbalanced_loops_are_rejected() {
        let cfs = [(1, CF_LOOP), (1, CF_EXEC_END)];
        let p = cf_program(ShaderKind::Vertex, &cfs, &[]);
        assert!(translate_parts(ShaderKind::Vertex, &p, &ctab(), &[], &[]).is_err());
    }

    #[test]
    fn register_addressed_by_al_uses_a_register_array() {
        let w = alu_words(ADD, NOP_SCALAR, false, 1, 0b0111, 0, 0, [&src(true, 0x40 | 2), &src(true, 1), &src(true, 0)]);
        let cfs = [(3, CF_LOOP), (2 | 1 << 12, CF_EXEC), (1, CF_ENDLOOP), (2, CF_EXEC_END)];
        let p = cf_program(ShaderKind::Vertex, &cfs, &[w]);
        let t = translate_parts(ShaderKind::Vertex, &p, &ctab(), &[], &[]).unwrap();
        assert!(t.glsl.contains("r[clamp(2 + aL, 0, 127)]") && t.glsl.contains("vec4 r[128];") && t.glsl.contains("#define r1 r[1]"), "{}", t.glsl);
    }

    #[test]
    fn conditional_exec_and_jump_on_boolean_constants() {
        // 0: cexec b165 (true) 1 instr at 2   1: jump if !b131 to 3   2: (exec at 2 reused)  3: exece
        let alu = alu_words(ADD, NOP_SCALAR, false, 1, 0b0111, 0, 0, [&src(true, 0), &src(true, 1), &src(true, 0)]);
        let cfs = [(2 | 1 << 12, CF_CEXEC | 165 << 2 | 1 << 10), (3, CF_JUMP | 131 << 2), (2 | 1 << 12, CF_EXEC), (2, CF_EXEC_END)];
        let p = cf_program(ShaderKind::Pixel, &cfs, &[alu]);
        let t = translate_parts(ShaderKind::Pixel, &p, &ctab(), &[], &[]).unwrap();
        // b165 is word 5 (bl[1].y) bit 5, b131 is word 4 (bl[1].x) bit 3
        assert!(t.glsl.contains("((bl[1].y >> 5u) & 1u) != 0u"), "{}", t.glsl);
        assert!(t.glsl.contains("jmp = 3;") && t.glsl.contains("!(((bl[1].x >> 3u) & 1u) != 0u)"), "{}", t.glsl);
        assert!(t.meta.contains("bool_constants 131,165"), "{}", t.meta);
    }

    #[test]
    fn add_masks_and_swizzles_literally() {
        let mut s0 = src(true, 2);
        s0.swizzle = 0b01_00_11_10;
        let w = alu_words(0, NOP_SCALAR, false, 1, 0b0111, 0, 0, [&s0, &src(false, 3), &src(true, 0)]);
        let t = translate_alus(ShaderKind::Vertex, &[w], &[]).unwrap();
        assert!(t.glsl.contains("vec4 va = (r2."), "{}", t.glsl);
        assert!(t.glsl.contains("vec4 vb = (fc[3].xyzw);"), "{}", t.glsl);
        assert!(t.glsl.contains("vec4 vr = va + vb;"), "{}", t.glsl);
        assert!(t.glsl.contains("r1.xyz = vr.xyz;"), "{}", t.glsl);
        assert!(t.glsl.contains("layout(set = 0, binding = 0, std140) uniform FloatConstants"));
        assert!(t.meta.contains("float_constant c3"));
        assert!(t.meta.contains("registers 3"));
    }

    #[test]
    fn legacy_multiply_and_negation() {
        let mut b = src(true, 1);
        b.negate = true;
        let w = alu_words(1, NOP_SCALAR, false, 4, 0b1111, 0, 0, [&src(true, 0), &b, &src(true, 0)]);
        let t = translate_alus(ShaderKind::Pixel, &[w], &[]).unwrap();
        assert!(t.glsl.contains("vec4 vr = lmul4(va, vb);"), "{}", t.glsl);
        assert!(t.glsl.contains("vec4 vb = (-r1.xyzw);"), "{}", t.glsl);
        assert!(t.glsl.contains("float lmul1(float a, float b) { return (a == 0.0 || b == 0.0) ? 0.0 : a * b; }"));
        assert!(t.glsl.contains("r4.xyzw = vr.xyzw;"));
    }

    #[test]
    fn co_issue_reads_sources_before_writing() {
        // add r1.x, r1, r2   +   adds r1.y, r1.x(a), r1.y(b)
        let w = alu_words(0, 0, false, 1, 0b0001, 1, 0b0010, [&src(true, 1), &src(true, 2), &src(true, 1)]);
        let t = translate_alus(ShaderKind::Vertex, &[w], &[]).unwrap();
        let g = &t.glsl;
        let (read_v, read_s) = (g.find("vec4 va").unwrap(), g.find("float sr").unwrap());
        let (write_v, write_s) = (g.find("r1.x = vr.x;").unwrap(), g.find("r1.y = sr;").unwrap());
        assert!(read_v < write_v && read_s < write_v && write_v < write_s, "{g}");
        assert!(g.contains("ps = sr;"));
    }

    #[test]
    fn export_constants_and_literals() {
        // mov oC0.xyz1: vector mask xyz|w from the scalar export mask: vector mask 0b1111, scalar mask 0b1000.
        let w = alu_words(NOP_VECTOR, NOP_SCALAR, true, 0, 0b1111, 0, 0b1000, [&src(true, 3), &src(true, 3), &src(false, 255)]);
        let lits = [0, 0, 0, 0, 0, 0, 0, 0, 0x3f00_0000, 0x3f80_0000, 0, 0, 0, 0, 0, 0];
        let t = translate_alus(ShaderKind::Pixel, &[w], &lits).unwrap();
        assert!(t.glsl.contains("layout(location = 0) out vec4 oC0;"), "{}", t.glsl);
        assert!(t.glsl.contains("oC0.xyz = vr.xyz;"), "{}", t.glsl);
        assert!(t.glsl.contains("oC0.w = 1.0;"), "{}", t.glsl);
        assert!(t.meta.contains("export color location=0 mask=xyzw"), "{}", t.meta);
        // The literal block overrides c252..c255.
        let w = alu_words(0, NOP_SCALAR, false, 0, 0b1111, 0, 0, [&src(false, 254), &src(false, 255), &src(true, 0)]);
        let t = translate_alus(ShaderKind::Pixel, &[w], &lits).unwrap();
        assert!(t.glsl.contains("const vec4 c254 = vec4(0.5, 1.0, 0.0, 0.0);"), "{}", t.glsl);
        assert!(!t.glsl.contains("uniform FloatConstants"));
        assert!(t.meta.contains("literal_constant c254"));
    }

    #[test]
    fn unsupported_opcodes_are_named() {
        let w = alu_words(28, NOP_SCALAR, false, 1, 0b1111, 0, 0, [&src(true, 0), &src(true, 0), &src(true, 0)]);
        let e = translate_alus(ShaderKind::Vertex, &[w], &[]).unwrap_err();
        assert!(e.0.contains("unsupported") && e.0.contains("dst"), "{e}");
        let w = alu_words(NOP_VECTOR, 31, false, 1, 0, 1, 0b0001, [&src(true, 0), &src(true, 0), &src(true, 0)]);
        let e = translate_alus(ShaderKind::Vertex, &[w], &[]).unwrap_err();
        assert!(e.0.contains("setp_inv"), "{e}");
    }

    #[test]
    fn predicates_set_by_setp_guard_later_instructions() {
        let setp = alu_words(NOP_VECTOR, 29, false, 1, 0, 1, 0, [&src(true, 0), &src(true, 0), &src(true, 0)]); // setp_gt r0.x
        let mut guarded = alu_words(0, NOP_SCALAR, false, 2, 0b1111, 0, 0, [&src(true, 0), &src(true, 1), &src(true, 0)]);
        guarded[1] |= 1 << 28 | 1 << 27; // (p0)
        let mut inverted = guarded;
        inverted[1] &= !(1 << 27); // (!p0)
        let t = translate_alus(ShaderKind::Pixel, &[setp, guarded, inverted], &[]).unwrap();
        assert!(t.glsl.contains("p0 = (r0.w) > 0.0;"), "{}", t.glsl);
        assert!(t.glsl.contains("if (p0) {") && t.glsl.contains("if (!p0) {"), "{}", t.glsl);
    }

    #[test]
    fn pixel_shader_exports_depth() {
        let w = alu_words(0, NOP_SCALAR, true, 61, 0b0001, 0, 0, [&src(true, 0), &src(true, 1), &src(true, 0)]);
        let t = translate_alus(ShaderKind::Pixel, &[w], &[]).unwrap();
        assert!(t.glsl.contains("gl_FragDepth = gl_FragCoord.z;") && t.glsl.contains("gl_FragDepth = vr.x;"), "{}", t.glsl);
    }

    #[test]
    fn forward_jumps_skip_clauses_until_their_label() {
        let alu = program(ShaderKind::Pixel, &[alu_words(0, NOP_SCALAR, false, 1, 0b1111, 0, 0, [&src(true, 0), &src(true, 0), &src(true, 0)])]).instrs[1].clone().unwrap();
        let exec = Exec { cond: ExecCond::Always, address: 0, count: 1, sequence: 0, end: false, predicate_clean: true, yield_: false };
        let cf = |op| Cf { op, abs_addressing: false };
        let mut p = Program {
            kind: ShaderKind::Pixel,
            cf: vec![
                cf(CfOp::Jump { address: 2, cond: JumpCond::Predicate { condition: false } }),
                cf(CfOp::Exec(exec)),
                cf(CfOp::Exec(Exec { end: true, ..exec })),
            ],
            instrs: vec![Some(alu)],
        };
        let t = translate_parts(ShaderKind::Pixel, &p, &ctab(), &[], &[]).unwrap();
        assert!(t.glsl.contains("if (jmp == 0 && !p0) jmp = 2;"), "{}", t.glsl);
        assert!(t.glsl.contains("if (jmp == 2) jmp = 0;"), "{}", t.glsl);
        assert!(t.glsl.contains("if (jmp == 0) {"), "{}", t.glsl);
        p.cf[0] = cf(CfOp::Jump { address: 0, cond: JumpCond::Always });
        assert!(translate_parts(ShaderKind::Pixel, &p, &ctab(), &[], &[]).is_err());
    }

    fn tfetch(dimension: Dimension) -> Program {
        let t = TextureFetch {
            op: TexOp::Fetch,
            predicated: false,
            pred_condition: false,
            fetch_constant: 2,
            dest: 1,
            dest_rel: false,
            dest_swizzle: [FetchDest::Comp(Sw::X), FetchDest::Comp(Sw::Y), FetchDest::Comp(Sw::Z), FetchDest::Comp(Sw::W)],
            src: 0,
            src_rel: false,
            src_swizzle: [Sw::X, Sw::Y, Sw::Z],
            dimension,
            fetch_valid_only: false,
            unnormalized: false,
            mag: Filter::UseFetchConst,
            min: Filter::UseFetchConst,
            mip: Filter::UseFetchConst,
            aniso: Aniso::Disabled,
            vol_mag: Filter::UseFetchConst,
            vol_min: Filter::UseFetchConst,
            use_computed_lod: true,
            use_register_lod: false,
            use_register_gradients: false,
            lod_bias: 0.0,
            offset: [0.0; 3],
        };
        let exec = Exec { cond: ExecCond::Always, address: 0, count: 1, sequence: 0, end: true, predicate_clean: true, yield_: false };
        Program { kind: ShaderKind::Pixel, cf: vec![Cf { op: CfOp::Exec(exec), abs_addressing: false }], instrs: vec![Some(Instr::TextureFetch(t))] }
    }

    #[test]
    fn samplers_are_declared_with_the_dimension_of_the_fetch() {
        for (dim, image, call, comps) in [
            (Dimension::D2, "texture2D", "sampler2D(tex2, smp2)", "vec2(r0.x, r0.y)"),
            (Dimension::D3, "texture3D", "sampler3D(tex2, smp2)", "vec3(r0.x, r0.y, r0.z)"),
        ] {
            let t = translate_parts(ShaderKind::Pixel, &tfetch(dim), &ctab(), &[], &[]).unwrap();
            assert!(t.glsl.contains(&format!("uniform {image} tex2;")), "{}", t.glsl);
            assert!(t.glsl.contains("uniform sampler smp2;"), "{}", t.glsl);
            assert!(t.glsl.contains(&format!("texture({call}, {comps})")), "{}", t.glsl);
            assert!(t.meta.contains(&format!("fetch_constant=2 dimension={dim:?}")), "{}", t.meta);
        }
    }

    #[test]
    fn param_gen_register_holds_the_pixel_position() {
        // info[2] bit 18 = SQ_PROGRAM_CNTL.param_gen, info[3] bits 8..16 = param_gen_pos (r4); interpolators r0..r1.
        let info = [0, 0, 0x1004_0400, 0x40a, 0, 0, 0x0003_0003];
        let t = translate_parts(ShaderKind::Pixel, &tfetch(Dimension::D2), &ctab(), &[], &info).unwrap();
        assert!(t.glsl.contains("vec4 r4 = vec4(floor(gl_FragCoord.xy), 0.0, 0.0);"), "{}", t.glsl);
        let plain = translate_parts(ShaderKind::Pixel, &tfetch(Dimension::D2), &ctab(), &[], &[0, 0, 0x1000_0400, 0x4, 0, 0, 0x0003_0003]).unwrap();
        assert!(!plain.glsl.contains("gl_FragCoord.xy"), "{}", plain.glsl);
    }

    #[test]
    fn cube_fetch_samples_a_cube_with_the_decoded_direction() {
        let t = translate_parts(ShaderKind::Pixel, &tfetch(Dimension::Cube), &ctab(), &[], &[]).unwrap();
        assert!(t.glsl.contains("uniform textureCube tex2;"), "{}", t.glsl);
        assert!(t.glsl.contains("vec3 cubedir(vec3 c)"), "{}", t.glsl);
        assert!(t.glsl.contains("texture(samplerCube(tex2, smp2), cubedir(vec3(r0.x, r0.y, r0.z)))"), "{}", t.glsl);
        assert!(t.meta.contains("fetch_constant=2 dimension=Cube"), "{}", t.meta);
    }

    #[test]
    fn cube_vector_op_uses_the_face_helper() {
        let w = alu_words(18, NOP_SCALAR, false, 1, 0b1111, 0, 0, [&src(true, 0), &src(true, 1), &src(true, 0)]);
        let t = translate_alus(ShaderKind::Pixel, &[w], &[]).unwrap();
        assert!(t.glsl.contains("vec4 cubev(vec4 a, vec4 b)"), "{}", t.glsl);
        assert!(t.glsl.contains("vec4 vr = cubev("), "{}", t.glsl);
    }

    #[test]
    fn explicit_lod_and_gradients_use_the_register_state() {
        let mut prog = tfetch(Dimension::D2);
        let Some(Instr::TextureFetch(f)) = prog.instrs[0] else { panic!() };
        let base = prog.clone();
        let mk = |f: &TextureFetch| Program { instrs: vec![Some(Instr::TextureFetch(*f))], ..base.clone() };
        // Explicit LOD without computation: the bias is the level.
        let mut g = f;
        g.use_computed_lod = false;
        g.lod_bias = 1.5;
        let t = translate_parts(ShaderKind::Pixel, &mk(&g), &ctab(), &[], &[]).unwrap();
        assert!(t.glsl.contains("textureLod(sampler2D(tex2, smp2), vec2(r0.x, r0.y), 1.5)"), "{}", t.glsl);
        // LOD from the register set by SetLod.
        let mut set = f;
        set.op = TexOp::SetLod;
        let mut g = f;
        g.use_register_lod = true;
        prog.instrs = vec![Some(Instr::TextureFetch(set)), Some(Instr::TextureFetch(g))];
        prog.cf = vec![Cf { op: CfOp::Exec(Exec { cond: ExecCond::Always, address: 0, count: 2, sequence: 0, end: true, predicate_clean: true, yield_: false }), abs_addressing: false }];
        let t = translate_parts(ShaderKind::Pixel, &prog, &ctab(), &[], &[]).unwrap();
        assert!(t.glsl.contains("float tex_lod = 0.0;"), "{}", t.glsl);
        assert!(t.glsl.contains("tex_lod = r0.x;"), "{}", t.glsl);
        assert!(t.glsl.contains("textureLod(sampler2D(tex2, smp2), vec2(r0.x, r0.y), tex_lod + 0.0)"), "{}", t.glsl);
        // Gradients.
        let mut h = f;
        h.op = TexOp::SetGradientsH;
        let mut v = f;
        v.op = TexOp::SetGradientsV;
        let mut g = f;
        g.use_register_gradients = true;
        prog.instrs = vec![Some(Instr::TextureFetch(h)), Some(Instr::TextureFetch(v)), Some(Instr::TextureFetch(g))];
        if let CfOp::Exec(e) = &mut prog.cf[0].op {
            e.count = 3;
        }
        let t = translate_parts(ShaderKind::Pixel, &prog, &ctab(), &[], &[]).unwrap();
        assert!(t.glsl.contains("tex_gh = vec3(r0.x, r0.y, r0.z);"), "{}", t.glsl);
        assert!(t.glsl.contains("textureGrad(sampler2D(tex2, smp2), vec2(r0.x, r0.y), tex_gh.xy, tex_gv.xy)"), "{}", t.glsl);
    }

    /// Words of a `vfetch` of `dest` (all components) from `src.comp`, fetch constant 95, format `fmt`.
    fn vfetch_words(dest: u32, src: u32, comp: u32, mini: bool, fmt: u32, stride: u32) -> [u32; 3] {
        [src << 5 | dest << 12 | 31 << 20 | comp << 30, (1 << 3 | 2 << 6 | 3 << 9) | fmt << 16 | (mini as u32) << 30, stride]
    }

    /// One exec clause of instructions, each an ALU instruction or a fetch (`true`).
    fn mixed_program(kind: ShaderKind, ins: &[(bool, [u32; 3])]) -> Program {
        let seq: u32 = ins.iter().enumerate().map(|(i, (f, _))| (*f as u32) << (2 * i)).sum();
        let mut words = vec![1 | (ins.len() as u32) << 12 | seq << 16, 0x2000, 0];
        for (_, w) in ins {
            words.extend_from_slice(w);
        }
        Program::decode(&words, kind).unwrap()
    }

    fn translate_vs(ins: &[(bool, [u32; 3])]) -> Translation {
        // The position export a vertex shader needs to validate.
        let mut ins = ins.to_vec();
        ins.push((false, alu_words(ADD, NOP_SCALAR, true, 62, 0xF, 0, 0, [&src(true, 1), &src(true, 1), &src(true, 1)])));
        let t = translate_parts(ShaderKind::Vertex, &mixed_program(ShaderKind::Vertex, &ins), &ctab(), &[], &[]).unwrap();
        crate::spirv::glsl_to_spirv(&t.glsl, ShaderKind::Vertex).unwrap_or_else(|e| panic!("{e:?}\n{}", t.glsl));
        t
    }

    #[test]
    fn a_fetch_at_the_vertex_number_stays_an_attribute() {
        let t = translate_vs(&[(true, vfetch_words(1, 0, 0, false, 38, 4))]);
        assert!(t.glsl.contains("layout(location = 0) in vec4 vin_0;") && t.glsl.contains("r1.x = vin_0.x;"), "{}", t.glsl);
        assert!(!t.glsl.contains("wnfetch(") && !t.glsl.contains("VertexData"), "{}", t.glsl);
        assert!(!t.meta.contains("indexed="), "{}", t.meta);
    }

    #[test]
    fn a_fetch_indexed_by_a_computed_register_reads_the_vertex_data_buffer() {
        // Far Cry 3 instancing: the second fetch takes its index (r4.w) from the first vertex's data; its mini fetch follows it.
        let t = translate_vs(&[
            (true, vfetch_words(4, 0, 0, false, 26, 3)),
            (true, vfetch_words(2, 4, 3, false, 57, 2)),
            (true, vfetch_words(3, 0, 0, true, 38, 2)),
        ]);
        assert!(t.glsl.contains("layout(location = 0) in vec4 vin_0;") && !t.glsl.contains("vin_1"), "{}", t.glsl);
        assert!(t.glsl.contains("vix0 = fi > 0.0") && t.glsl.contains("floor(r4.w)"), "{}", t.glsl);
        assert!(t.glsl.contains("vec4 vf0 = wnfetch(vix0, bl[15]);") && t.glsl.contains("vec4 vf1 = wnfetch(vix0, bl[16]);"), "{}", t.glsl);
        assert!(t.glsl.contains("readonly buffer VertexData") && t.glsl.contains("uvec4 bl[18]"), "{}", t.glsl);
        assert!(t.glsl.contains("r0.x = float(gl_VertexIndex) + float(bl[17].x);"), "{}", t.glsl);
        assert!(t.meta.contains("location=1 instr=2") && t.meta.contains("indexed=0") && t.meta.contains("indexed=1"), "{}", t.meta);
        assert_eq!(t.meta.matches("indexed=").count(), 2, "{}", t.meta);
    }

    #[test]
    fn the_index_rounding_bit_picks_floor_of_x_plus_half() {
        let mut w = vfetch_words(2, 4, 3, false, 38, 2);
        w[1] |= 1 << 15;
        let t = translate_vs(&[(true, w)]);
        assert!(t.glsl.contains("floor(r4.w + 0.5)"), "{}", t.glsl);
    }

    #[test]
    fn a_rewritten_vertex_number_makes_the_fetch_indexed() {
        // r0.x = r0.x + r0.x, then a fetch at r0.x: the index is no longer the vertex number.
        let add = alu_words(ADD, NOP_SCALAR, false, 0, 0b0001, 0, 0, [&src(true, 0), &src(true, 0), &src(true, 0)]);
        let t = translate_vs(&[(false, add), (true, vfetch_words(1, 0, 0, false, 37, 4))]);
        assert!(t.glsl.contains("vec4 vf0 = wnfetch(vix0, bl[15]);") && t.glsl.contains("floor(r0.x)"), "{}", t.glsl);
        assert!(!t.glsl.contains("in vec4 vin_"), "{}", t.glsl);
        // A write to another register or component leaves it alone.
        let add = alu_words(ADD, NOP_SCALAR, false, 0, 0b0010, 0, 0, [&src(true, 0), &src(true, 0), &src(true, 0)]);
        let t = translate_vs(&[(false, add), (true, vfetch_words(1, 0, 0, false, 37, 4))]);
        assert!(t.glsl.contains("in vec4 vin_0;") && !t.glsl.contains("wnfetch("), "{}", t.glsl);
        // A fetch writing r0.x counts for the fetches after it only.
        let t = translate_vs(&[(true, vfetch_words(0, 0, 0, false, 37, 4)), (true, vfetch_words(1, 0, 0, false, 37, 4))]);
        assert!(t.glsl.contains("in vec4 vin_0;") && !t.glsl.contains("vin_1") && t.meta.matches("indexed=").count() == 1, "{}", t.glsl);
    }
}
