//! Decoders of the Xenos words D3D keeps in the device structure: texture fetch constants, surface
//! headers, render-state and viewport/scissor shadows, vertex declaration elements. Pure functions on
//! words (already in host order), so they are unit-tested on hand-written values; the `read_*`
//! helpers fetch the words from guest memory with the offsets of the current `layout`.
//! Bit layouts follow Xenia's `xenos.h` / `register_table.inc` (read only references).

use crate::d3d17559 as t;
use crate::layout::{self, SurfaceSize};
use runtime::mem;

/// Texture address mode (`ClampMode` of the fetch constant).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Address {
    Repeat,
    MirroredRepeat,
    ClampToEdge,
    MirrorClampToEdge,
    ClampToHalfway,
    MirrorClampToHalfway,
    ClampToBorder,
    MirrorClampToBorder,
}

impl Address {
    pub fn from_bits(v: u32) -> Address {
        match v & 7 {
            0 => Address::Repeat,
            1 => Address::MirroredRepeat,
            2 => Address::ClampToEdge,
            3 => Address::MirrorClampToEdge,
            4 => Address::ClampToHalfway,
            5 => Address::MirrorClampToHalfway,
            6 => Address::ClampToBorder,
            _ => Address::MirrorClampToBorder,
        }
    }
}

/// Texture filter (`TextureFilter`); `BaseMap` only exists for the mip filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Point,
    Linear,
    BaseMap,
    UseFetchConst,
}

impl Filter {
    pub fn from_bits(v: u32) -> Filter {
        match v & 3 {
            0 => Filter::Point,
            1 => Filter::Linear,
            2 => Filter::BaseMap,
            _ => Filter::UseFetchConst,
        }
    }
}

/// The 6-dword Xenos texture fetch constant (`xe_gpu_texture_fetch_t`).
#[derive(Clone, Debug, PartialEq)]
pub struct TextureFetch {
    /// Fetch constant type (2 = texture, 3 = vertex, 0 = invalid).
    pub kind: u32,
    pub clamp: [Address; 3],
    /// Row pitch in texels (dword 0 field is pitch / 32).
    pub pitch: u32,
    pub tiled: bool,
    /// `TextureFormat` code (dword 1 bits 0-5): 6 = 8_8_8_8, 18 = DXT1, 36 = 32_FLOAT...
    pub format: u32,
    pub endian: u32,
    /// Guest physical base address of the first level (dword 1 bits 12-31, times 4096).
    pub base: u32,
    pub width: u32,
    pub height: u32,
    /// Slices of a 3D texture (dword 2 bits 22-31 + 1), faces of a cube (6), else 1.
    pub depth: u32,
    /// Swizzle of dword 3 (xyzw, 3 bits each: 0..3 = x y z w, 4 = 0, 5 = 1, 7 = keep).
    pub swizzle: [u8; 4],
    pub mag: Filter,
    pub min: Filter,
    pub mip: Filter,
    pub aniso: u32,
    pub mip_min: u32,
    pub mip_max: u32,
    /// Signedness of the x, y, z, w components (dword 0 bits 2-9: 0 unsigned, 1 signed, 2 biased, 3 gamma).
    pub sign: [u8; 4],
    /// Exponent adjust of the sampled value (dword 3 bits 13-18, signed: the result is scaled by 2^n).
    pub exp_adjust: i32,
    /// Data dimension (dword 5 bits 9-10): 0 = 1D, 1 = 2D, 2 = 3D, 3 = cube.
    pub dimension: u32,
    pub packed_mips: bool,
    /// Guest physical address of the mip chain (dword 5 bits 12-31, times 4096).
    pub mip_base: u32,
}

impl TextureFetch {
    pub fn decode(w: [u32; 6]) -> TextureFetch {
        let sw = (w[3] >> 1) & 0xFFF;
        let dimension = (w[5] >> 9) & 3;
        // A 3D texture packs 11 + 11 + 10 bits of size in dword 2, the others 13 + 13 (+ stack depth).
        let (width, height, depth) = if dimension == 2 {
            ((w[2] & 0x7FF) + 1, ((w[2] >> 11) & 0x7FF) + 1, (w[2] >> 22) + 1)
        } else {
            ((w[2] & 0x1FFF) + 1, ((w[2] >> 13) & 0x1FFF) + 1, if dimension == 3 { 6 } else { 1 })
        };
        TextureFetch {
            kind: w[0] & 3,
            clamp: [Address::from_bits(w[0] >> 10), Address::from_bits(w[0] >> 13), Address::from_bits(w[0] >> 16)],
            pitch: ((w[0] >> 22) & 0x1FF) * 32,
            tiled: w[0] >> 31 != 0,
            format: w[1] & 0x3F,
            endian: (w[1] >> 6) & 3,
            base: (w[1] >> 12) << 12,
            width,
            height,
            depth,
            swizzle: [(sw & 7) as u8, ((sw >> 3) & 7) as u8, ((sw >> 6) & 7) as u8, ((sw >> 9) & 7) as u8],
            mag: Filter::from_bits(w[3] >> 19),
            min: Filter::from_bits(w[3] >> 21),
            mip: Filter::from_bits(w[3] >> 23),
            aniso: (w[3] >> 25) & 7,
            mip_min: (w[4] >> 2) & 0xF,
            mip_max: (w[4] >> 6) & 0xF,
            sign: [((w[0] >> 2) & 3) as u8, ((w[0] >> 4) & 3) as u8, ((w[0] >> 6) & 3) as u8, ((w[0] >> 8) & 3) as u8],
            exp_adjust: (((w[3] >> 13) & 0x3F) as i32) << 26 >> 26,
            dimension,
            packed_mips: (w[5] >> 11) & 1 != 0,
            mip_base: (w[5] >> 12) << 12,
        }
    }
}

/// Bytes per texel (or per 4x4 block for DXT) of a texture format code, `None` when unknown here.
pub fn texel_bytes(format: u32) -> Option<u32> {
    Some(match format {
        2 | 8 | 9 => 1,
        3 | 4 | 5 | 10 | 15 | 24 | 27 | 30 => 2,
        6 | 7 | 14 | 16 | 17 | 22 | 23 | 25 | 28 | 31 | 33 | 36 => 4,
        26 | 29 | 32 | 34 | 37 => 8,
        35 | 38 => 16,
        18 => 8,
        19 | 20 => 16,
        _ => return None,
    })
}

/// Surface header (`CreateRenderTarget` objects): `RB_SURFACE_INFO`, `RB_COLOR_INFO` (or `RB_DEPTH_INFO`), a
/// depth-only word, the packed size and the D3D format, at the offsets of the build's layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceHeader {
    pub surface_info: u32,
    pub color_info: u32,
    pub extra: u32,
    pub width: u32,
    pub height: u32,
    pub d3d_format: u32,
}

impl SurfaceHeader {
    pub fn decode(packing: SurfaceSize, surface_info: u32, color_info: u32, extra: u32, size: u32, d3d_format: u32) -> SurfaceHeader {
        let (width, height) = match packing {
            SurfaceSize::Packed => ((size >> 18) + 1, ((size >> 3) & 0x7FFF) + 1),
            SurfaceSize::Fetch => ((size & 0x1FFF) + 1, ((size >> 13) & 0x1FFF) + 1),
        };
        SurfaceHeader { surface_info, color_info, extra, width, height, d3d_format }
    }
    /// Samples per pixel (`RB_SURFACE_INFO` bits 16-17: 0 = 1x, 1 = 2x, 2 = 4x).
    pub fn samples(&self) -> u32 {
        1 << ((self.surface_info >> 16) & 3)
    }
    /// `RB_COLOR_INFO` colour format (bits 16-19), see `res::colour_format`.
    pub fn colour_format(&self) -> u32 {
        (self.color_info >> 16) & 0xF
    }
    /// EDRAM pitch in pixels (`RB_SURFACE_INFO` bits 0-13).
    pub fn pitch(&self) -> u32 {
        self.surface_info & 0x3FFF
    }
}

/// Vertex buffer header words: a Xenos vertex fetch constant (type 3). Address bits 2-31 of
/// dword 0 (a view of physical memory, `0xE0xxxxxx`), size in dwords bits 2-25 of dword 1, endianness
/// bits 0-1 of dword 1 (2 = swap 32-bit words).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexBufferFetch {
    pub address: u32,
    pub size: u32,
    pub endian: u32,
}

impl VertexBufferFetch {
    pub fn decode(w0: u32, w1: u32) -> VertexBufferFetch {
        VertexBufferFetch { address: w0 & !3, size: ((w1 >> 2) & 0xFF_FFFF) * 4, endian: w1 & 3 }
    }
}

pub fn read_vertex_buffer(obj: u32) -> VertexBufferFetch {
    let l = layout::current();
    VertexBufferFetch::decode(mem::r32(obj + l.vb_address), mem::r32(obj + l.vb_size))
}

/// Reads the six words of a texture header's fetch constant.
pub fn read_texture_header(obj: u32) -> TextureFetch {
    TextureFetch::decode(texture_header_words(obj))
}

pub fn texture_header_words(obj: u32) -> [u32; 6] {
    let a = obj + layout::current().tex_fetch;
    std::array::from_fn(|i| mem::r32(a + 4 * i as u32))
}

pub fn read_surface_header(obj: u32) -> SurfaceHeader {
    let l = layout::current();
    let optional = |o: Option<u32>| o.map_or(0, |o| mem::r32(obj + o));
    SurfaceHeader::decode(
        l.surf_size_packing,
        mem::r32(obj + l.surf_surface_info),
        mem::r32(obj + l.surf_color_info),
        optional(l.surf_extra),
        mem::r32(obj + l.surf_size),
        optional(l.surf_format),
    )
}

/// The fetch constant of sampler slot `slot` in the device structure.
pub fn read_fetch_constant(dev: u32, slot: u32) -> TextureFetch {
    TextureFetch::decode(fetch_constant_words(dev, slot))
}

pub fn fetch_constant_words(dev: u32, slot: u32) -> [u32; 6] {
    let a = dev + layout::current().fetch_constants + t::FETCH_CONSTANT_SIZE * slot;
    std::array::from_fn(|i| mem::r32(a + 4 * i as u32))
}

/// 256 float4 constants starting at `base` (guest big-endian floats).
pub fn read_float_constants(base: u32) -> Vec<[f32; 4]> {
    (0..256u32)
        .map(|i| std::array::from_fn(|k| f32::from_bits(mem::r32(base + 16 * i + 4 * k as u32))))
        .collect()
}

pub fn read_vs_constants(dev: u32) -> Vec<[f32; 4]> {
    read_float_constants(dev + layout::current().vs_constants)
}

pub fn read_ps_constants(dev: u32) -> Vec<[f32; 4]> {
    read_float_constants(dev + layout::current().ps_constants)
}

/// Comparison function (3 bits: never, less, equal, lequal, greater, notequal, gequal, always).
pub fn compare_name(v: u32) -> &'static str {
    ["never", "less", "equal", "lequal", "greater", "notequal", "gequal", "always"][(v & 7) as usize]
}

/// Raw render-state shadows (Xenos register values) read from the device structure.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Shadows {
    pub surface_info: u32,
    pub color_info: u32,
    pub depth_info: u32,
    pub depth_control: u32,
    pub stencil_ref_mask: u32,
    pub stencil_ref_mask_bf: u32,
    pub blend_control0: u32,
    pub color_control: u32,
    pub su_sc_mode: u32,
    pub vte_cntl: u32,
    /// Front scale, front offset, back scale, back offset (zero when the layout does not have them).
    pub poly_offset: [f32; 4],
    pub color_mask: u32,
    /// `XSCALE, XOFFSET, YSCALE, YOFFSET, ZSCALE, ZOFFSET` as floats.
    pub vport: [f32; 6],
    pub scissor_tl: u32,
    pub scissor_br: u32,
    /// The viewport as `SetViewport` stored it (x, y, w, h, minz, maxz).
    pub viewport_args: [f32; 6],
    /// The scissor/viewport rectangle as ints.
    pub rect: [i32; 4],
}

impl Shadows {
    pub fn read(dev: u32) -> Shadows {
        let l = layout::current();
        let r = |o: u32| mem::r32(dev + o);
        let f = |o: u32| f32::from_bits(mem::r32(dev + o));
        Shadows {
            surface_info: r(l.rb_surface_info),
            color_info: r(l.rb_color_info),
            depth_info: r(l.rb_depth_info),
            depth_control: r(l.rb_depthcontrol),
            stencil_ref_mask: r(l.rb_stencilrefmask),
            stencil_ref_mask_bf: r(l.rb_stencilrefmask_bf),
            blend_control0: r(l.rb_blendcontrol0),
            color_control: r(l.rb_colorcontrol),
            su_sc_mode: r(l.pa_su_sc_mode_cntl),
            vte_cntl: r(l.pa_cl_vte_cntl),
            poly_offset: l.pa_su_poly_offset.map_or([0.0; 4], |o| std::array::from_fn(|i| f(o + 4 * i as u32))),
            color_mask: r(l.rb_color_mask),
            vport: std::array::from_fn(|i| f(l.vport + 4 * i as u32)),
            scissor_tl: r(l.window_scissor_tl),
            scissor_br: r(l.window_scissor_br),
            viewport_args: std::array::from_fn(|i| {
                let o = l.viewport_args + 4 * i as u32;
                if l.viewport_args_int && i < 4 { r(o) as i32 as f32 } else { f(o) }
            }),
            rect: std::array::from_fn(|i| r(l.viewport_rect + 4 * i as u32) as i32),
        }
    }

    /// `PA_CL_VPORT_*` as a pixel rectangle `(x, y, w, h)` (Y scale is negative: Y grows downwards).
    pub fn viewport_rect(&self) -> (f32, f32, f32, f32) {
        let [xs, xo, ys, yo, _, _] = self.vport;
        (xo - xs, yo + ys, 2.0 * xs, -2.0 * ys)
    }

    /// Depth range `(min, max)`: `ZOFFSET` and `ZOFFSET + ZSCALE`.
    pub fn depth_range(&self) -> (f32, f32) {
        (self.vport[5], self.vport[5] + self.vport[4])
    }

    /// `PA_SC_WINDOW_SCISSOR_TL/BR` as `(left, top, right, bottom)`, 15-bit fields (bit 31 of TL is
    /// the window-offset disable flag).
    pub fn scissor(&self) -> (u32, u32, u32, u32) {
        (self.scissor_tl & 0x7FFF, (self.scissor_tl >> 16) & 0x7FFF, self.scissor_br & 0x7FFF, (self.scissor_br >> 16) & 0x7FFF)
    }

    pub fn z_enable(&self) -> bool {
        self.depth_control & 2 != 0
    }
    pub fn z_write(&self) -> bool {
        self.depth_control & 4 != 0
    }
    pub fn z_func(&self) -> u32 {
        (self.depth_control >> 4) & 7
    }
    /// Stencil state of `RB_DEPTHCONTROL`: `None` when the test is off. Faces are `(func, fail, zpass, zfail)` in
    /// Xenos codes (functions as for depth; ops 0 keep, 1 zero, 2 replace, 3 incr clamp, 4 decr clamp, 5 invert,
    /// 6 incr wrap, 7 decr wrap); the back face repeats the front one unless `BACKFACE_ENABLE` (bit 7).
    pub fn stencil(&self) -> Option<[(u32, u32, u32, u32); 2]> {
        let d = self.depth_control;
        if d & 1 == 0 {
            return None;
        }
        let f = (d >> 8 & 7, d >> 11 & 7, d >> 14 & 7, d >> 17 & 7);
        let b = (d >> 20 & 7, d >> 23 & 7, d >> 26 & 7, d >> 29 & 7);
        Some([f, if d & 0x80 != 0 { b } else { f }])
    }
    /// `(reference, compare mask, write mask)` of the front and back faces.
    pub fn stencil_masks(&self) -> [(u32, u32, u32); 2] {
        let m = |v: u32| (v & 0xFF, v >> 8 & 0xFF, v >> 16 & 0xFF);
        let f = m(self.stencil_ref_mask);
        [f, if self.depth_control & 0x80 != 0 { m(self.stencil_ref_mask_bf) } else { f }]
    }
    pub fn alpha_test(&self) -> bool {
        self.color_control & 8 != 0
    }
    pub fn alpha_func(&self) -> u32 {
        self.color_control & 7
    }
    /// Cull flags `(front, back)` and winding (`true` = clockwise front faces).
    pub fn cull(&self) -> (bool, bool, bool) {
        (self.su_sc_mode & 1 != 0, self.su_sc_mode & 2 != 0, self.su_sc_mode & 4 != 0)
    }
    /// Polygon offset as `(constant, slope)`: an absolute window depth, and a factor of the depth slope per guest
    /// pixel (the register counts in 1/16 pixel, D3D writes 16 times its `SLOPESCALEDEPTHBIAS`). `None` when
    /// disabled or zero. Vulkan has one bias for both faces: the front one, unless it is culled or disabled.
    pub fn depth_bias(&self) -> Option<(f32, f32)> {
        let front = self.su_sc_mode & (1 << 11) != 0 && self.su_sc_mode & 1 == 0;
        let back = self.su_sc_mode & (1 << 12) != 0 && self.su_sc_mode & 2 == 0;
        let [front_scale, front_offset, back_scale, back_offset] = self.poly_offset;
        let (scale, offset) = match (front, back) {
            (true, _) => (front_scale, front_offset),
            (false, true) => (back_scale, back_offset),
            _ => return None,
        };
        (scale != 0.0 || offset != 0.0).then_some((offset, scale / 16.0))
    }
    /// Blend factors and ops of `RB_BLENDCONTROL0`: `(src, op, dst, src_a, op_a, dst_a)` (hardware
    /// codes: factor 0 zero, 1 one, 4 src colour, 5 inv src colour, 6 src alpha, 7 inv src alpha...).
    pub fn blend(&self) -> (u32, u32, u32, u32, u32, u32) {
        let b = self.blend_control0;
        (b & 0x1F, (b >> 5) & 7, (b >> 8) & 0x1F, (b >> 16) & 0x1F, (b >> 21) & 7, (b >> 24) & 0x1F)
    }
    /// True when the blend is anything but `src * 1 + dst * 0` (colour and alpha).
    pub fn blend_enabled(&self) -> bool {
        let (s, o, d, sa, oa, da) = self.blend();
        !(s == 1 && d == 0 && o == 0 && sa == 1 && da == 0 && oa == 0)
    }
    /// Colour write mask of render target 0 (bit 0 R .. bit 3 A).
    pub fn color_mask(&self) -> u32 {
        self.color_mask
    }
    /// Colour write mask of render target 0.
    pub fn color_mask0(&self) -> u32 {
        self.color_mask & 0xF
    }
    /// `PA_CL_VTE_CNTL`: bits 0-5 enable the viewport scale and offset of X, Y, Z.
    pub fn vte_scale_offset(&self) -> u32 {
        self.vte_cntl & 0x3F
    }
    /// The viewport transform of X and Y is off while the register holds its vertex format bits: positions are pixels.
    pub fn screen_space(&self) -> bool {
        self.vte_scale_offset() & 0xF == 0 && self.vte_cntl & 0x700 != 0
    }
}

/// One element of a vertex declaration (12 bytes in guest memory, see `docs/bootanim.md` 4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexElement {
    pub stream: u16,
    pub offset: u16,
    /// The Xenos vertex format word of the element (low 6 bits: `VertexFormat`).
    pub ty: u32,
    pub method: u8,
    /// `D3DDECLUSAGE`: 0 position, 3 normal, 5 texcoord, 10 colour...
    pub usage: u8,
    pub usage_index: u8,
}

impl VertexElement {
    /// Decodes the three big-endian words of an element.
    pub fn decode(w0: u32, w1: u32, w2: u32) -> VertexElement {
        VertexElement {
            stream: (w0 >> 16) as u16,
            offset: w0 as u16,
            ty: w1,
            method: (w2 >> 24) as u8,
            usage: (w2 >> 16) as u8,
            usage_index: (w2 >> 8) as u8,
        }
    }
    /// `VertexFormat` code: 6 = 8_8_8_8, 25 = 16_16, 37 = 32_32_FLOAT, 38 = 32_32_32_32_FLOAT, 57 = 32_32_32_FLOAT.
    pub fn format(&self) -> u32 {
        self.ty & 0x3F
    }
    /// End marker of a declaration (`D3DDECL_END`: stream 0xFF).
    pub fn is_end(&self) -> bool {
        self.stream == 0xFF
    }
}

/// Reads the elements of a declaration up to the end marker (at most 32).
pub fn read_vertex_elements(p: u32) -> Vec<VertexElement> {
    let mut v = Vec::new();
    for i in 0..32 {
        let a = p + 12 * i;
        let e = VertexElement::decode(mem::r32(a), mem::r32(a + 4), mem::r32(a + 8));
        if e.is_end() {
            break;
        }
        v.push(e);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_fetch_signs_and_exponent() {
        let w0 = 0x8000_0000 | (3 << 2) | (3 << 4) | (3 << 6) | (1 << 8) | 2;
        let f = TextureFetch::decode([w0, 6, (7 << 13) | 7, (0x3F << 13) | (1 << 19), 0, 1 << 9]);
        assert_eq!(f.sign, [3, 3, 3, 1]);
        assert_eq!(f.exp_adjust, -1);
        let g = TextureFetch::decode([2, 6, 0, 3 << 13, 0, 1 << 9]);
        assert_eq!((g.sign, g.exp_adjust), ([0; 4], 3));
    }

    #[test]
    fn texture_fetch_constant() {
        // Tiled 1280x720 8_8_8_8 texture at 0x1E00000 (as the front buffers), linear filters, clamp.
        let w0 = 0x8000_0000 | (40 << 22) | (2 << 10) | (2 << 13) | 2;
        let w1 = 0x01E0_0000 | 6;
        let w2 = (719 << 13) | 1279;
        let w3 = (1 << 19) | (1 << 21) | (2 << 23) | (0b100_011_010_001 << 1);
        let f = TextureFetch::decode([w0, w1, w2, w3, 0x3C0, (1 << 9) | (3 << 12)]);
        assert_eq!(f.kind, 2);
        assert!(f.tiled);
        assert_eq!(f.pitch, 1280);
        assert_eq!(f.format, 6);
        assert_eq!(f.base, 0x01E0_0000);
        assert_eq!((f.width, f.height), (1280, 720));
        assert_eq!(f.clamp, [Address::ClampToEdge, Address::ClampToEdge, Address::Repeat]);
        assert_eq!((f.mag, f.min, f.mip), (Filter::Linear, Filter::Linear, Filter::BaseMap));
        assert_eq!(f.swizzle, [1, 2, 3, 4]);
        assert_eq!(f.mip_max, 15);
        assert_eq!(f.dimension, 1);
        assert_eq!(f.mip_base, 0x3000);
        assert_eq!(texel_bytes(f.format), Some(4));
    }

    #[test]
    fn volume_texture_header_packs_three_sizes() {
        // A linear 96x16x96 8_8_8_8 volume as FC3's colour grading creates it: 11 + 11 + 10 bits of size.
        let f = TextureFetch::decode([0x0100_0002, 0xe625_f086, 0x17c0_785f, 0x0000_0c14, 0, 0x400]);
        assert_eq!((f.dimension, f.width, f.height, f.depth), (2, 96, 16, 96));
        assert!(!f.tiled);
        assert_eq!((f.format, f.pitch), (6, 128));
        // A 2D texture keeps its 13 + 13 bit sizes and one slice; a cube has six faces.
        let f = TextureFetch::decode([2, 6, 127 | (63 << 13), 0, 0, 1 << 9]);
        assert_eq!((f.dimension, f.width, f.height, f.depth), (1, 128, 64, 1));
        assert_eq!(TextureFetch::decode([2, 6, 31 | (31 << 13), 0, 0, 3 << 9]).depth, 6);
    }

    #[test]
    fn linear_texture_small() {
        let f = TextureFetch::decode([2, 6 | (0x100 << 12), 127 | (127 << 13), 0, 0, 0]);
        assert!(!f.tiled);
        assert_eq!((f.width, f.height, f.base), (128, 128, 0x100000));
    }

    #[test]
    fn surface_header_of_the_trace() {
        // 1280x256 2x MSAA colour surface, as dumped from CreateRenderTarget.
        let s = SurfaceHeader::decode(SurfaceSize::Packed, 0x1402_0500, 0, 0, 0x13FC_07F8, 0x2828_0186);
        assert_eq!((s.width, s.height), (1280, 256));
        assert_eq!(s.pitch(), 1280);
        assert_eq!(s.samples(), 4);
        // 1280x720 depth surface.
        let d = SurfaceHeader::decode(SurfaceSize::Packed, 0x1400_0500, 0x2D0, 1, 0x13FC_1678, 0x2D20_0196);
        assert_eq!((d.width, d.height, d.samples()), (1280, 720, 1));
        // The same size as `CreateRenderTarget` of XDK 2135 packs it.
        let e = SurfaceHeader::decode(SurfaceSize::Fetch, 0x0001_0500, 0, 0, 1279 | 719 << 13, 0);
        assert_eq!((e.width, e.height, e.samples(), e.pitch()), (1280, 720, 2, 1280));
    }

    #[test]
    fn polygon_offset_follows_the_enabled_and_drawn_face() {
        // As Far Cry 3 sets it: slope scale 2 stored as 32, constant offset as is, both faces enabled.
        let s = Shadows { su_sc_mode: 3 << 11, poly_offset: [32.0, 0.001, 16.0, 0.002], ..Shadows::default() };
        assert_eq!(s.depth_bias(), Some((0.001, 2.0)));
        let front_culled = Shadows { su_sc_mode: 3 << 11 | 1, ..s.clone() };
        assert_eq!(front_culled.depth_bias(), Some((0.002, 1.0)));
        assert_eq!(Shadows { su_sc_mode: 0, ..s.clone() }.depth_bias(), None);
        assert_eq!(Shadows { poly_offset: [0.0; 4], ..s }.depth_bias(), None);
    }

    #[test]
    fn shadows_decode() {
        let s = Shadows {
            depth_control: 0x0000_0036, // z enable, z write, func lequal(3)
            color_control: 0x0000_000B,
            su_sc_mode: 0x0000_0002,
            blend_control0: (6) | (7 << 8) | (6 << 16) | (7 << 24),
            vport: [640.0, 640.0, -360.0, 360.0, 1.0, 0.0],
            scissor_tl: 0x8000_0000,
            scissor_br: (720 << 16) | 1280,
            color_mask: 0xF,
            vte_cntl: 0x3F | (1 << 8),
            ..Shadows::default()
        };
        assert!(s.z_enable() && s.z_write());
        assert_eq!(s.z_func(), 3);
        assert!(s.alpha_test());
        assert_eq!(s.alpha_func(), 3);
        assert_eq!(s.cull(), (false, true, false));
        assert_eq!(s.blend(), (6, 0, 7, 6, 0, 7));
        assert!(s.blend_enabled());
        assert_eq!(s.viewport_rect(), (0.0, 0.0, 1280.0, 720.0));
        assert_eq!(s.depth_range(), (0.0, 1.0));
        assert_eq!(s.scissor(), (0, 0, 1280, 720));
        assert_eq!(s.color_mask0(), 15);
        assert_eq!(s.vte_scale_offset(), 0x3F);
        let off = Shadows { blend_control0: 0x0001_0001, ..Shadows::default() };
        assert!(!off.blend_enabled());
    }

    #[test]
    fn vertex_buffer_header() {
        // The 0x5550-byte dynamic buffer of the trace.
        let v = VertexBufferFetch::decode(0xE0AB_3003, 0x1000_5552);
        assert_eq!((v.address, v.size, v.endian), (0xE0AB_3000, 0x5550, 2));
    }

    #[test]
    fn vertex_elements() {
        // The three elements of the mesh declaration of the trace, then the end marker.
        let p = VertexElement::decode(0, 0x002A_23B9, 0x0000_00E0);
        assert_eq!((p.stream, p.offset, p.format(), p.usage, p.usage_index), (0, 0, 57, 0, 0));
        let n = VertexElement::decode(0x0000_000C, 0x002A_23B9, 0x0003_0018);
        assert_eq!((n.offset, n.usage), (12, 3));
        let t = VertexElement::decode(0x0000_0018, 0x002C_23A5, 0x0005_00B0);
        assert_eq!((t.offset, t.format(), t.usage), (24, 37, 5));
        assert!(VertexElement::decode(0x00FF_0000, 0xFFFF_FFFF, 0x60).is_end());
    }
}
