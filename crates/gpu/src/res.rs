//! Textures and surfaces as Vulkan images, created on first use from their guest header (size and
//! format; tiled or linear is recorded for the upload of batch 3). Images are keyed by the guest address
//! of the object and recreated when the header no longer matches (an address reused by a new object).
//! One mip level. Surfaces keep their header's sample count (4x here); a `Resolve` turns them into
//! single-sample textures with `vkCmdResolveImage` (`WN_NO_MSAA=1` renders everything at 1x).

use crate::decode::{self, SurfaceHeader, TextureFetch};
use crate::vk::Gpu;
use ash::vk;

/// What an image stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A texture: `tiled` is the Xenos layout of its guest data, `format` the `TextureFormat` code.
    /// `volume` is a 3D texture (its image is `TYPE_3D`, `depth` slices deep).
    /// `cube` is a cube map (6 layers, `CUBE_COMPATIBLE`, sampled through a cube view).
    Texture { tiled: bool, format: u32, volume: bool, cube: bool },
    Colour { samples: u32 },
    Depth { samples: u32 },
}

/// Most images parked for reuse.
const POOL_MAX: usize = 16;
/// Device memory the images may take before the least recently used are freed.
const IMAGE_BUDGET: u64 = 3 << 30;

pub struct GpuImage {
    pub image: vk::Image,
    /// Attachment view (identity swizzle).
    pub view: vk::ImageView,
    /// Sampled views by fetch-constant swizzle.
    pub(crate) views: crate::geom::FxMap<[u8; 4], vk::ImageView>,
    pub layout: vk::ImageLayout,
    /// Written by a `Resolve`: holds true RGBA, not the memory order of a CPU-filled texture.
    pub resolved: bool,
    /// Exponent bias of the `Resolve` that wrote it (`D3DRESOLVE_EXPONENTBIAS`). The pixels are held unscaled: the
    /// bias is added to the fetch constant's exponent adjust when the image is sampled.
    pub resolve_exp: i32,
    /// Resolved through a 2_10_10_10 view of 7e3 content: the guest's texels are the bits of the floats held here,
    /// encoded when the image is sampled.
    pub float_bits: bool,
    pub memory: vk::DeviceMemory,
    pub width: u32,
    pub height: u32,
    /// Mip levels the image holds (1 for surfaces, resolve targets, volumes and cubes).
    pub levels: u32,
    /// Slices of a volume texture, 1 otherwise.
    pub depth: u32,
    pub format: vk::Format,
    pub kind: Kind,
    /// Samples per pixel actually used (the header's count, or 1 when the device lacks it or `WN_NO_MSAA` is set).
    pub samples: u32,
    /// Device memory taken, in bytes.
    pub bytes: u64,
    /// `Gpu::tick` at the last `ensure_image` that returned it (eviction order).
    pub used: u64,
}

impl GpuImage {
    /// Destroys the Vulkan objects; the caller guarantees no pending work uses them.
    pub fn destroy(self, device: &ash::Device) {
        // SAFETY: see above.
        unsafe {
            for v in self.views.into_values() {
                device.destroy_image_view(v, None);
            }
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }

    /// `levels` 0 accepts any level count.
    fn matches(&self, (w, h, d): (u32, u32, u32), f: vk::Format, k: Kind, levels: u32) -> bool {
        (self.width, self.height, self.depth, self.format, self.kind) == (w, h, d, f, k) && (levels == 0 || self.levels == levels)
    }

    pub fn is_volume(&self) -> bool {
        matches!(self.kind, Kind::Texture { volume: true, .. })
    }

    pub fn is_cube(&self) -> bool {
        matches!(self.kind, Kind::Texture { cube: true, .. })
    }
}

/// Vulkan format of a Xenos `TextureFormat` code (`None` when not handled).
pub fn texture_format(code: u32) -> Option<vk::Format> {
    use vk::Format as F;
    Some(match code {
        2 | 8 | 9 => F::R8_UNORM,
        3 => F::A1R5G5B5_UNORM_PACK16,
        4 => F::R5G6B5_UNORM_PACK16,
        6 | 14 => F::R8G8B8A8_UNORM,
        7 => F::A2B10G10R10_UNORM_PACK32,
        10 => F::R8G8_UNORM,
        15 => F::R4G4B4A4_UNORM_PACK16,
        18 => F::BC1_RGBA_UNORM_BLOCK,
        19 => F::BC2_UNORM_BLOCK,
        20 => F::BC3_UNORM_BLOCK,
        // 22/23: depth-stencil resolve targets (24_8, 24_8_FLOAT), read back as one float per texel.
        22 | 23 => F::R32_SFLOAT,
        24 => F::R16_UNORM,
        25 => F::R16G16_UNORM,
        26 => F::R16G16B16A16_UNORM,
        // 27..29: the "EXPAND" 16-bit formats, which the resolve of a floating-point target writes; held as floats.
        27 => F::R16_SFLOAT,
        28 => F::R16G16_SFLOAT,
        29 => F::R16G16B16A16_SFLOAT,
        30 => F::R16_SFLOAT,
        31 => F::R16G16_SFLOAT,
        32 => F::R16G16B16A16_SFLOAT,
        36 => F::R32_SFLOAT,
        37 => F::R32G32_SFLOAT,
        38 => F::R32G32B32A32_SFLOAT,
        // EDRAM resolve targets: 8_8_8_8_GAMMA (53), 2_10_10_10_FLOAT (54, held in 16-bit floats).
        53 => F::R8G8B8A8_UNORM,
        54 => F::R16G16B16A16_SFLOAT,
        _ => return None,
    })
}

/// The floating-point format of the 16-bit fixed-point texture formats 24 (16), 25 (16_16) and 26 (16_16_16_16), held when a
/// Resolve writes a floating-point target into them: the console's fixed-point values span -32..32, which UNORM would clip
/// at 1. A texture the CPU filled keeps the UNORM format of [`texture_format`].
pub fn float_texture_format(code: u32) -> Option<vk::Format> {
    match code {
        24 => Some(vk::Format::R16_SFLOAT),
        25 => Some(vk::Format::R16G16_SFLOAT),
        26 => Some(vk::Format::R16G16B16A16_SFLOAT),
        _ => None,
    }
}

/// Vulkan format of a colour render target from its `RB_COLOR_INFO` format (bits 16-19, `ColorRenderTargetFormat`):
/// 0 8_8_8_8, 1 8_8_8_8_GAMMA, 2 2_10_10_10, 3 2_10_10_10_FLOAT, 4 16_16, 5 16_16_16_16, 6 16_16_FLOAT,
/// 7 16_16_16_16_FLOAT, 10 2_10_10_10_AS_10_10_10_10, 12 2_10_10_10_FLOAT_AS_16_16_16_16, 14 32_FLOAT,
/// 15 32_32_FLOAT (numbers of Xenia's `xenos.h`; FC3's half-resolution depth is 14 = `color_info` 0xe0000). The fixed-point 16-bit formats
/// span -32..32 on the console (not 0..1): held as 16-bit floats so values above 1 survive, 2_10_10_10_FLOAT as 16-bit floats (no
/// Vulkan equivalent, and Resolve to texture 54 uses the same format). Unknown codes fall back to 8_8_8_8.
pub fn colour_format(code: u32) -> vk::Format {
    use vk::Format as F;
    match code {
        2 | 8 | 10 => F::A2B10G10R10_UNORM_PACK32,
        3 | 12 => F::R16G16B16A16_SFLOAT,
        4 => F::R16G16_SFLOAT,
        5 => F::R16G16B16A16_SFLOAT,
        6 => F::R16G16_SFLOAT,
        7 => F::R16G16B16A16_SFLOAT,
        14 => F::R32_SFLOAT,
        15 => F::R32G32_SFLOAT,
        _ => F::R8G8B8A8_UNORM,
    }
}

/// Vulkan format of a vertex declaration element (`VertexFormat` code).
pub fn vertex_format(code: u32) -> Option<vk::Format> {
    use vk::Format as F;
    Some(match code {
        6 => F::R8G8B8A8_UNORM,
        25 => F::R16G16_SNORM,
        26 => F::R16G16B16A16_SNORM,
        31 => F::R16G16_SFLOAT,
        32 => F::R16G16B16A16_SFLOAT,
        33 => F::R32_UINT,
        34 => F::R32G32_UINT,
        35 => F::R32G32B32A32_UINT,
        36 => F::R32_SFLOAT,
        37 => F::R32G32_SFLOAT,
        38 => F::R32G32B32A32_SFLOAT,
        57 => F::R32G32B32_SFLOAT,
        _ => return None,
    })
}

/// Vulkan format of a vertex declaration element from its whole `ty` word: bit 8 (0x100) marks a signed
/// component and bit 9 (0x200) an integer one (SHORT4 = 0x1A235A, SHORT4N = 0x1A215A, UBYTE4 = 0x1A2286,
/// UBYTE4N = 0x1A2086). The shader's `NumFormat=integer` fetches expect the raw integer value (a position
/// whose `w` is 1, a bone index), not the normalised one.
pub fn vertex_format_ty(ty: u32) -> Option<vk::Format> {
    use vk::Format as F;
    let (signed, integer) = (ty & 0x100 != 0, ty & 0x200 != 0);
    let pick = |un, sn, us, ss| match (signed, integer) {
        (false, false) => un,
        (true, false) => sn,
        (false, true) => us,
        (true, true) => ss,
    };
    Some(match ty & 0x3F {
        6 => pick(F::R8G8B8A8_UNORM, F::R8G8B8A8_SNORM, F::R8G8B8A8_USCALED, F::R8G8B8A8_SSCALED),
        25 => pick(F::R16G16_UNORM, F::R16G16_SNORM, F::R16G16_USCALED, F::R16G16_SSCALED),
        26 => pick(F::R16G16B16A16_UNORM, F::R16G16B16A16_SNORM, F::R16G16B16A16_USCALED, F::R16G16B16A16_SSCALED),
        code => return vertex_format(code),
    })
}

/// Size in bytes of one texel or vertex element of `f` (the vertex formats of `vertex_format`).
pub fn format_bytes(f: vk::Format) -> usize {
    use vk::Format as F;
    match f {
        F::R32G32B32_SFLOAT => 12,
        F::R32G32B32A32_SFLOAT | F::R32G32B32A32_UINT => 16,
        F::R32G32_SFLOAT
        | F::R32G32_UINT
        | F::R16G16B16A16_SFLOAT
        | F::R16G16B16A16_SNORM
        | F::R16G16B16A16_UNORM
        | F::R16G16B16A16_SSCALED
        | F::R16G16B16A16_USCALED => 8,
        _ => 4,
    }
}

/// The SNORM format sharing the layout of the UNORM texture format `f` (a view of two's complement data).
pub fn snorm_twin(f: vk::Format) -> Option<vk::Format> {
    use vk::Format as F;
    Some(match f {
        F::R8_UNORM => F::R8_SNORM,
        F::R8G8_UNORM => F::R8G8_SNORM,
        F::R8G8B8A8_UNORM => F::R8G8B8A8_SNORM,
        F::R16_UNORM => F::R16_SNORM,
        F::R16G16_UNORM => F::R16G16_SNORM,
        F::R16G16B16A16_UNORM => F::R16G16B16A16_SNORM,
        _ => return None,
    })
}

fn is_compressed(f: vk::Format) -> bool {
    matches!(f, vk::Format::BC1_RGBA_UNORM_BLOCK | vk::Format::BC2_UNORM_BLOCK | vk::Format::BC3_UNORM_BLOCK)
}

impl Gpu {
    /// The image of the texture object at `obj` (header fetch constant `+28..+48`), created on first use.
    pub fn texture_image(&mut self, obj: u32) -> Result<&GpuImage, String> {
        let f: TextureFetch = decode::read_texture_header(obj);
        self.texture_image_from(obj, &f)
    }

    /// Like [`Gpu::texture_image`], from fetch constant words `f` (image key `obj`). An existing image keeps its mip
    /// levels, a new one has one.
    pub fn texture_image_from(&mut self, obj: u32, f: &TextureFetch) -> Result<&GpuImage, String> {
        self.texture_image_levels(obj, f, 0)
    }

    /// Like [`Gpu::texture_image_from`] with `levels` mip levels (0: whatever the image has, else 1): a different
    /// count recreates the image.
    pub fn texture_image_levels(&mut self, obj: u32, f: &TextureFetch, levels: u32) -> Result<&GpuImage, String> {
        let mut fmt = texture_format(f.format).ok_or_else(|| format!("texture {obj:#x}: unhandled format {}", f.format))?;
        if f.dimension < 2 && self.r.float_dest.contains(&obj) {
            fmt = float_texture_format(f.format).unwrap_or(fmt);
        }
        match f.dimension {
            2 => self.ensure_image_levels(obj, (f.width, f.height, f.depth), fmt, Kind::Texture { tiled: f.tiled, format: f.format, volume: true, cube: false }, 1),
            3 => self.ensure_image_levels(obj, (f.width, f.height, 6), fmt, Kind::Texture { tiled: f.tiled, format: f.format, volume: false, cube: true }, 1),
            _ => self.ensure_image_levels(obj, (f.width, f.height, 1), fmt, Kind::Texture { tiled: f.tiled, format: f.format, volume: false, cube: false }, levels),
        }
    }

    /// The image of the surface object at `obj` (`CreateRenderTarget`), colour or depth-stencil.
    pub fn surface_image(&mut self, obj: u32, depth: bool) -> Result<&GpuImage, String> {
        let h: SurfaceHeader = decode::read_surface_header(obj);
        if depth {
            let fmt = self.depth_format();
            self.ensure_image(obj, h.width, h.height, fmt, Kind::Depth { samples: h.samples() })
        } else {
            self.ensure_image(obj, h.width, h.height, colour_format(h.colour_format()), Kind::Colour { samples: h.samples() })
        }
    }

    /// `want` samples (1, 2 or 4) when the device renders colour and depth with them, else 1.
    pub(crate) fn supported_samples(&self, want: u32) -> u32 {
        if want <= 1 || std::env::var_os("WN_NO_MSAA").is_some() {
            return 1;
        }
        // SAFETY: valid instance and physical device.
        let l = unsafe { self.instance.get_physical_device_properties(self.phys) }.limits;
        let ok = l.framebuffer_color_sample_counts & l.framebuffer_depth_sample_counts & l.framebuffer_stencil_sample_counts;
        if ok.as_raw() & want != 0 && want.is_power_of_two() {
            want
        } else {
            1
        }
    }

    pub(crate) fn depth_format(&self) -> vk::Format {
        for f in [vk::Format::D32_SFLOAT_S8_UINT, vk::Format::D24_UNORM_S8_UINT] {
            // SAFETY: valid instance and physical device.
            let p = unsafe { self.instance.get_physical_device_format_properties(self.phys, f) };
            if p.optimal_tiling_features.contains(vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT) {
                return f;
            }
        }
        vk::Format::D32_SFLOAT_S8_UINT
    }

    pub(crate) fn ensure_image(&mut self, obj: u32, w: u32, h: u32, format: vk::Format, kind: Kind) -> Result<&GpuImage, String> {
        self.ensure_image_3d(obj, (w, h, 1), format, kind)
    }

    pub(crate) fn ensure_image_3d(&mut self, obj: u32, size: (u32, u32, u32), format: vk::Format, kind: Kind) -> Result<&GpuImage, String> {
        self.ensure_image_levels(obj, size, format, kind, 1)
    }

    /// `levels` mip levels (0: any count of an existing image, one for a new image).
    pub(crate) fn ensure_image_levels(&mut self, obj: u32, size: (u32, u32, u32), format: vk::Format, kind: Kind, levels: u32) -> Result<&GpuImage, String> {
        let (w, h, d) = size;
        self.tick += 1;
        let tick = self.tick;
        if self.images.get(&obj).is_some_and(|i| i.matches(size, format, kind, levels)) {
            let i = self.images.get_mut(&obj).unwrap();
            i.used = tick;
            return Ok(&*i);
        }
        self.r.tex.changed();
        if let Some(old) = self.images.remove(&obj) {
            if std::env::var_os("WN_GPU_IMGLOG").is_some() { eprintln!("[gpu] image {obj:#x} recreated: old {}x{} {:?} {:?} -> {w}x{h} {format:?} {kind:?}", old.width, old.height, old.format, old.kind); }
            // Kept for reuse by another object of the same shape (a surface address flips between
            // formats and sizes within a frame); the oldest entries beyond the cap are freed after the
            // frame's fence, as recorded work may still reference them.
            self.pool.push(old);
            while self.pool.len() > POOL_MAX {
                let g = self.pool.remove(0);
                self.garbage.push(g);
            }
            // Its contents are gone: the next upload must not be skipped as unchanged.
            self.r.tex.cpu.remove(&obj);
        }
        if let Some(i) = self.pool.iter().position(|i| i.matches(size, format, kind, levels)) {
            let mut img = self.pool.swap_remove(i);
            img.resolved = false;
            img.used = tick;
            self.images.insert(obj, img);
            return Ok(&self.images[&obj]);
        }
        let depth = matches!(kind, Kind::Depth { .. });
        let volume = matches!(kind, Kind::Texture { volume: true, .. });
        let cube = matches!(kind, Kind::Texture { cube: true, .. });
        let layers = if cube { 6 } else { 1 };
        let samples = match kind {
            Kind::Colour { samples } | Kind::Depth { samples } => self.supported_samples(samples),
            Kind::Texture { .. } => 1,
        };
        let mut usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST;
        if depth {
            usage |= vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT;
        } else if !is_compressed(format) && !volume {
            usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
        }
        let aspect = if depth { vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL } else { vk::ImageAspectFlags::COLOR };
        let err = |e: vk::Result| format!("image {obj:#x} {w}x{h} {format:?}: {e:?}");
        // SAFETY: valid device; every created object is stored or destroyed on failure paths below.
        let img = unsafe {
            let image = self
                .device
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .flags(
                            (if cube { vk::ImageCreateFlags::CUBE_COMPATIBLE } else { vk::ImageCreateFlags::empty() })
                                | (if matches!(kind, Kind::Texture { .. }) && snorm_twin(format).is_some() { vk::ImageCreateFlags::MUTABLE_FORMAT } else { vk::ImageCreateFlags::empty() }),
                        )
                        .image_type(if volume { vk::ImageType::TYPE_3D } else { vk::ImageType::TYPE_2D })
                        .format(format)
                        .extent(vk::Extent3D { width: w, height: h, depth: if cube { 1 } else { d } })
                        .mip_levels(levels.max(1))
                        .array_layers(layers)
                        .samples(vk::SampleCountFlags::from_raw(samples))
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(usage)
                        .initial_layout(vk::ImageLayout::UNDEFINED),
                    None,
                )
                .map_err(err)?;
            let req = self.device.get_image_memory_requirements(image);
            let mt = crate::vk::find_memory(&self.instance, self.phys, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .ok_or("no device-local memory")?;
            let memory = self.device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt), None).map_err(err)?;
            self.device.bind_image_memory(image, memory, 0).map_err(err)?;
            let view = self
                .device
                .create_image_view(
                    &vk::ImageViewCreateInfo::default().image(image).view_type(if volume { vk::ImageViewType::TYPE_3D } else if cube { vk::ImageViewType::CUBE } else { vk::ImageViewType::TYPE_2D }).format(format).subresource_range(
                        vk::ImageSubresourceRange { aspect_mask: aspect, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: layers },
                    ),
                    None,
                )
                .map_err(err)?;
            GpuImage { image, view, views: Default::default(), layout: vk::ImageLayout::UNDEFINED, resolved: false, resolve_exp: 0, float_bits: false, memory, width: w, height: h, levels: levels.max(1), depth: d, format, kind, samples, bytes: req.size, used: 0 }
        };
        let mut img = img;
        img.used = tick;
        self.images.insert(obj, img);
        Ok(&self.images[&obj])
    }

    /// Frees the least recently used images while over `IMAGE_BUDGET`, sparing those used during the last
    /// two frames and the fixed internal ones. The guest never tells us an object is gone, so this is what
    /// bounds the memory. Called once the frame's fence has signalled.
    pub(crate) fn evict_images(&mut self) {
        let keep_from = self.frame_ticks[0];
        self.frame_ticks = [self.frame_ticks[1], self.tick];
        let total: u64 = self.images.values().map(|i| i.bytes).sum();
        if total <= IMAGE_BUDGET {
            return;
        }
        let mut old: Vec<(u64, u32)> = self.images.iter().filter(|(k, i)| **k < 0xFFFF_0000 && i.used < keep_from).map(|(k, i)| (i.used, *k)).collect();
        old.sort_unstable();
        let mut total = total;
        let mut n = 0;
        for (_, k) in old {
            if total <= IMAGE_BUDGET * 3 / 4 {
                break;
            }
            let i = self.images.remove(&k).unwrap();
            total -= i.bytes;
            n += 1;
            self.r.tex.cpu.remove(&k);
            self.r.tex.changed();
            self.r.resolved_base.retain(|_, d| *d != k);
            self.r.edram_writer.retain(|_, d| *d != k);
            self.r.edram.forget(k);
            self.r.drawn.remove(&k);
            i.destroy(&self.device);
            // Its stencil image would outlive it, out of the eviction order (internal keys are spared).
            if let Some((a, _)) = self.r.depth_resolved.remove(&k) {
                if let Some(g) = self.images.remove(&a) {
                    total -= g.bytes.min(total);
                    g.destroy(&self.device);
                }
            }
        }
        if std::env::var_os("WN_GPU_IMGLOG").is_some() {
            eprintln!("[gpu] evicted {n} images, {} MiB left", total >> 20);
        }
    }

    /// The loaded shader whose container sits at guest address `addr`.
    pub fn shader(&self, addr: u32) -> Option<&crate::shaders::Shader> {
        self.shaders.get(&addr)
    }

    pub fn shader_count(&self) -> usize {
        self.shaders.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(texture_format(6), Some(vk::Format::R8G8B8A8_UNORM));
        assert_eq!(texture_format(18), Some(vk::Format::BC1_RGBA_UNORM_BLOCK));
        assert_eq!(texture_format(63), None);
        assert_eq!(vertex_format(57), Some(vk::Format::R32G32B32_SFLOAT));
        assert_eq!(vertex_format(37), Some(vk::Format::R32G32_SFLOAT));
        assert_eq!(vertex_format(1), None);
        use vk::Format as F;
        assert_eq!(vertex_format_ty(0x1A235A), Some(F::R16G16B16A16_SSCALED));
        assert_eq!(vertex_format_ty(0x1A215A), Some(F::R16G16B16A16_SNORM));
        assert_eq!(vertex_format_ty(0x2C2359), Some(F::R16G16_SSCALED));
        assert_eq!(vertex_format_ty(0x2C2159), Some(F::R16G16_SNORM));
        assert_eq!(vertex_format_ty(0x1A2286), Some(F::R8G8B8A8_USCALED));
        assert_eq!(vertex_format_ty(0x1A2086), Some(F::R8G8B8A8_UNORM));
        assert_eq!(vertex_format_ty(0x182886), Some(F::R8G8B8A8_UNORM));
        assert_eq!(vertex_format_ty(0x1A2325), Some(vk::Format::R32G32_SFLOAT));
        assert_eq!(format_bytes(F::R16G16B16A16_SSCALED), 8);
        // EDRAM resolve targets and depth read-backs.
        assert_eq!(texture_format(54), Some(vk::Format::R16G16B16A16_SFLOAT));
        assert_eq!(texture_format(23), Some(vk::Format::R32_SFLOAT));
        assert_eq!(texture_format(53), Some(vk::Format::R8G8B8A8_UNORM));
    }

    #[test]
    fn float_resolve_targets() {
        use vk::Format as F;
        assert_eq!(texture_format(26), Some(F::R16G16B16A16_UNORM));
        assert_eq!(float_texture_format(26), Some(F::R16G16B16A16_SFLOAT));
        assert_eq!(float_texture_format(25), Some(F::R16G16_SFLOAT));
        assert_eq!(float_texture_format(24), Some(F::R16_SFLOAT));
        assert_eq!(float_texture_format(6), None);
        // The float twin has the layout of the format the colour target of the same width uses.
        assert_eq!(float_texture_format(26), Some(colour_format(7)));
    }

    #[test]
    fn colour_formats() {
        use vk::Format as F;
        let t = [(0, F::R8G8B8A8_UNORM), (1, F::R8G8B8A8_UNORM), (2, F::A2B10G10R10_UNORM_PACK32), (3, F::R16G16B16A16_SFLOAT),
                 (4, F::R16G16_SFLOAT), (5, F::R16G16B16A16_SFLOAT), (6, F::R16G16_SFLOAT), (7, F::R16G16B16A16_SFLOAT),
                 (14, F::R32_SFLOAT), (15, F::R32G32_SFLOAT), (9, F::R8G8B8A8_UNORM)];
        for (c, f) in t {
            assert_eq!(colour_format(c), f, "code {c}");
        }
        // The format of a Resolve to a float texture matches the surface's, so no conversion is needed.
        assert_eq!(colour_format(6), texture_format(31).unwrap());
        assert_eq!(colour_format(14), texture_format(36).unwrap());
    }
}
